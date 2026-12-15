//! Bundled commands: utilities that ship inside the brush binary.
//!
//! Utilities are shipped busybox-style (one binary, many names) but execute
//! as a subprocess of brush so that shell redirections, pipes, and
//! process-group state are honored by code that reads/writes the host
//! process's standard fds (e.g., uutils crates).
//!
//! ## Protocol
//!
//! The brush binary recognizes a hidden first-position argument
//! [`DISPATCH_FLAG`] followed by `<NAME> [ARGS...]`. When present, brush
//! dispatches early in `main()` to the registered function for `NAME`, before
//! any shell state is built, and exits with the function's return code. The
//! dispatched function has the same signature as `uutils`' `uumain`:
//! `fn(Vec<OsString>) -> i32`, with the bundled name as `argv[0]`.
//!
//! ## Shell integration
//!
//! For every entry in the registry, [`register_shims`] installs a brush
//! builtin (using `builtins::Registry::register_if_absent`, so brush's own
//! builtins always win on conflict). The builtin's execution path uses brush-core's existing
//! external-command machinery to spawn `current_exe() <DISPATCH_FLAG> <name>
//! <args...>`, inheriting the shell's redirection state for free.
//!
//! The mechanism is generic — the registry is just `name → fn pointer`. The
//! `experimental-bundled-coreutils` feature populates it with uutils, but
//! anything matching the signature can be registered.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

use brush_core::ExecutionExitCode;
use brush_core::builtins::{
    Builtin, ContentOptions, ContentType, Invocation, ParseArgs, Registration, UsageError,
};
use brush_core::commands::{self, CommandArg, ExecutionContext};
use brush_core::extensions::ShellExtensions;

/// The leading flag that signals a bundled-command dispatch.
///
/// Deliberately obscure so that it's unlikely to collide with future
/// first-class shell flags or with scripts that happen to contain the
/// literal token.
pub const DISPATCH_FLAG: &str = "--invoke-bundled";

/// shill: `<exe> NAME --invoke-bundled --shill-args-file FILE`: the arguments, NUL-separated,
/// are in FILE. A Windows command line holds at most 32,767 characters, so `ls data/*` or
/// `rm -f build/*.o` over a few thousand files failed ("filename or extension too long")
/// where Linux's limit is about 2 MB. The callee is shill itself, so it can take them this way.
const ARGS_FILE_FLAG: &str = "--shill-args-file";

/// Command-line length above which the shim passes arguments in a file.
const ARGS_FILE_THRESHOLD: usize = 30_000;

/// Signature of a bundled command's entry point — matches `uu_*::uumain`.
pub type BundledFn = fn(args: Vec<OsString>) -> i32;

/// Process-wide registry. Set once at startup, read on each shim invocation
/// (and during bundled-dispatch fast path).
static REGISTRY: OnceLock<HashMap<String, BundledFn>> = OnceLock::new();

/// Cached path to the running brush executable. Populated lazily on first
/// shim invocation; left as `Err`-equivalent if `current_exe()` fails.
static SELF_EXE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Installs the bundled-command registry. Idempotent: only the first call
/// takes effect.
#[allow(
    clippy::implicit_hasher,
    reason = "registry uses the default hasher; callers build with HashMap::new()"
)]
pub fn install(commands: HashMap<String, BundledFn>) {
    let _ = REGISTRY.set(commands);
}

/// Installs the registry from all compiled-in providers.
///
/// Providers are controlled by Cargo features. Binaries should call this
/// once, before [`maybe_dispatch`], so both the dispatch fast path and the
/// shell's shim builtins see a populated registry.
pub fn install_default_providers() {
    #[allow(unused_mut)]
    let mut commands: HashMap<String, BundledFn> = HashMap::new();

    #[cfg(feature = "experimental-bundled-coreutils")]
    commands.extend(brush_coreutils_builtins::bundled_commands());
    // sill: uutils' `more` pages even into a pipe, and runs as sill itself, where the check
    // for pagers with no terminal (brush-core `execute_external_command`) can't see it.
    // Windows' own `more` is what's left, and that check makes it `cat` into a pipe.
    #[cfg(windows)]
    commands.remove("more");

    install(commands);
}

/// Returns the registered bundled commands, if [`install`] was called.
#[must_use]
pub fn registry() -> Option<&'static HashMap<String, BundledFn>> {
    REGISTRY.get()
}

/// Runs the bundled-command fast path if the process was invoked for it.
///
/// If the process was invoked as `brush <DISPATCH_FLAG> <NAME> [ARGS...]`
/// (with `<DISPATCH_FLAG>` as the very first argument after `argv[0]`), runs
/// the registered function and returns its exit code as `Some(code)`. The
/// caller is responsible for exiting the process with that code —
/// centralizing the exit call in the binary's `main()` keeps destructors /
/// panic hooks / tracing guards in the loop.
///
/// Returns `None` when the process was not invoked as a bundled dispatch, so
/// normal shell startup can proceed.
///
/// The dispatch flag is only recognized in the leading position so that
/// ordinary scripts and command lines containing the literal token elsewhere
/// are not affected.
#[must_use]
pub fn maybe_dispatch() -> Option<i32> {
    let mut raw = std::env::args_os();
    let _argv0 = raw.next();
    let first = raw.next()?;
    let rest: Vec<OsString> = if first == DISPATCH_FLAG {
        // Everything after `DISPATCH_FLAG` belongs to the bundled command. The
        // first such argument is the command name; subsequent arguments form its
        // argv (with the name itself supplied as argv[0] to match the convention
        // `uutils` and most CLI tools expect).
        raw.collect()
    } else if cfg!(windows) {
        // sill: the Windows form, `<exe> <NAME> <DISPATCH_FLAG> [ARGS...]` (see the shim).
        let second = raw.next()?;
        if second != DISPATCH_FLAG {
            return None;
        }
        std::iter::once(first).chain(raw).collect()
    } else {
        return None;
    };
    let Some((name, args)) = rest.split_first() else {
        eprintln!("brush: {DISPATCH_FLAG} requires a command name");
        return Some(exit_code(ExecutionExitCode::InvalidUsage));
    };
    // sill: arguments too many for a Windows command line come in a file (see the shim).
    let from_file;
    let args: &[OsString] = match args {
        [flag, path] if flag == ARGS_FILE_FLAG => {
            let data = std::fs::read(path).unwrap_or_default();
            let _ = std::fs::remove_file(path);
            // shill: each argument is NUL-terminated when written (empty file => 0 args),
            // preserving legitimate empty-string `""` arguments.
            from_file = if data.is_empty() {
                Vec::new()
            } else {
                let text = String::from_utf8_lossy(&data);
                let trimmed = text.strip_suffix('\0').unwrap_or(&text);
                trimmed.split('\0').map(OsString::from).collect()
            };
            &from_file
        }
        _ => args,
    };

    // The registry is keyed by UTF-8 `String`, so a non-UTF-8 name can never
    // match. Reject up front rather than allocating a lossy-substituted
    // lookup key that could accidentally collide with a real registration.
    let Some(name_str) = name.to_str() else {
        eprintln!("brush: unknown bundled command: {}", name.to_string_lossy());
        return Some(exit_code(ExecutionExitCode::NotFound));
    };

    // shill: zero-allocation static lookup when REGISTRY hasn't been installed yet
    // (early `--invoke-bundled` fast path in `shill::run()`).
    let func = REGISTRY
        .get()
        .and_then(|r| r.get(name_str).copied())
        .or_else(|| {
            #[cfg(feature = "experimental-bundled-coreutils")]
            {
                brush_coreutils_builtins::lookup_bundled_command(name_str)
            }
            #[cfg(not(feature = "experimental-bundled-coreutils"))]
            {
                None
            }
        });
    let Some(func) = func else {
        eprintln!("brush: unknown bundled command: {name_str}");
        return Some(exit_code(ExecutionExitCode::NotFound));
    };

    let mut argv: Vec<OsString> = Vec::with_capacity(2 + args.len());
    argv.push(name.clone());
    if cfg!(windows) && matches!(name_str, "ls" | "dir" | "vdir") {
        // sill: uutils ls on Windows treats only files with the hidden attribute as
        // hidden, so it listed .git, .env and the like. GNU ls hides dotfiles, and
        // `--hide` has exactly that meaning: implied entries only, overridden by -a/-A.
        argv.push(OsString::from("--hide=.*"));
    }
    argv.extend(args.iter().map(map_bundled_arg));

    Some(func(argv))
}

/// sill: on Windows, a bundled utility's argument in the MSYS drive form (`/c/...`,
/// which Claude Code tells models to use) becomes the Windows path, when that path or
/// its parent directory exists. (`/tmp/...` needs nothing: Windows resolves it to
/// `\tmp` on the current drive, as the shell does.) The bundled utilities run inside the
/// shell, so they take the shell's path dialect, as builtins do. Arguments to other
/// programs are never rewritten. The existence check keeps a non-path such as
/// `tr /a/ /b/` as written.
fn map_bundled_arg(arg: &OsString) -> OsString {
    let path = std::path::Path::new(arg);
    match brush_core::sys::fs::map_shell_path(path) {
        Some(mapped) if mapped.exists() || mapped.parent().is_some_and(std::path::Path::exists) => {
            mapped.into_os_string()
        }
        _ => arg.clone(),
    }
}

fn exit_code(code: ExecutionExitCode) -> i32 {
    u8::from(code).into()
}

/// Returns the path to the running brush executable (cached).
fn self_exe() -> Option<&'static PathBuf> {
    SELF_EXE
        .get_or_init(|| std::env::current_exe().ok())
        .as_ref()
}

/// The builtin shared by all bundled commands. It parses nothing: its
/// arguments are passed to the bundled utility as they are.
struct BundledCommand {
    args: Vec<CommandArg>,
}

impl ParseArgs for BundledCommand {
    /// Help/usage content for the shim builtin. brush calls this for
    /// `help <name>`, `type <name>`, etc.
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        match content_type {
            ContentType::ShortDescription => Ok(format!("{name} - bundled command")),
            ContentType::DetailedHelp => Ok(format!(
                "{name} - bundled command (executes via `brush {DISPATCH_FLAG} {name}`)\n"
            )),
            // A bundled command never contributes its own short-usage or man page
            // through this path; detailed help comes from the bundled utility
            // itself (`brush <DISPATCH_FLAG> <name> --help` or equivalent).
            ContentType::ShortUsage | ContentType::ManPage => Ok(String::new()),
        }
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self {
            args: invocation.into_args(),
        })
    }
}

impl<SE: ShellExtensions> Builtin<SE> for BundledCommand {
    type Error = brush_core::Error;

    /// Runs a bundled command: looks up the invoked name from
    /// `context.command_name` and re-executes the running brush binary as
    /// `brush <DISPATCH_FLAG> <name> <args>`.
    ///
    /// Reuses the same entry point the `command` builtin uses (see
    /// `brush-builtins/src/command.rs`): constructs a [`commands::SimpleCommand`]
    /// whose `command_name` is the absolute brush exe path. Because that contains
    /// a path separator, `SimpleCommand::execute` routes directly to the
    /// external-execution path, bypassing the builtin/function lookup that would
    /// otherwise re-enter this very shim.
    ///
    /// `use_functions = false` is defensive: even though the path-separator
    /// branch already skips function dispatch, we don't want a hypothetical
    /// refactor of `SimpleCommand` to silently break us.
    //
    // TODO(bundled): Process-group propagation.
    // The shim leaves `SimpleCommand::process_group_id` as `None`, so when a
    // bundled command appears in a pipeline it doesn't join the pipeline's
    // pgid — job control and pipeline-wide signal delivery misbehave.
    // `ExecutionContext` doesn't currently carry the dispatcher's pgid, so
    // fixing this requires plumbing the pgid through the builtin dispatch
    // boundary (likely as a field on `ExecutionParameters` or a new
    // `ExecutionContext` accessor).
    //
    // TODO(bundled): Pipeline serialization.
    // The builtin contract returns an `ExecutionResult` (a completed command),
    // not an `ExecutionSpawnResult` (a spawn handle), so this function has to
    // `.await` the child to completion before returning. That's fine for a
    // standalone bundled command or for the tail of a pipeline, but for a
    // bundled stage in the middle of `a | b | c` it means stage N only
    // "starts" (from brush's perspective) after its child has fully exited —
    // downstream stages get no parallelism with it. Fixing this means
    // bypassing the builtin API for bundled dispatch: either detect the shim
    // inside `SimpleCommand::execute`'s dispatch table and return an
    // `ExecutionSpawnResult::StartedProcess` directly (same shape as external
    // dispatch), or generalize the builtin API so a builtin can return a
    // spawn handle instead of a finished result.
    async fn execute(
        self,
        context: ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        // shill: in-process fast path for hot trivial coreutils (`seq`, `wc`, `cat`, `head`,
        // `tail`, `basename`, `dirname`) on common flag/operand shapes, avoiding a ~25 ms
        // Windows `CreateProcessW` re-exec on pipelines and command substitutions.
        if let Some(code) = try_run_in_process(&context, &self.args) {
            return Ok(ExecutionExitCode::from(code).into());
        }

        let exe_path = if let Some(p) = self_exe() {
            p.to_string_lossy().into_owned()
        } else {
            let _ = writeln!(
                context.stderr(),
                "brush: cannot determine path to running executable"
            );
            return Ok(ExecutionExitCode::CannotExecute.into());
        };

        // Build the argv for the spawned brush. `SimpleCommand::args[0]` is
        // dropped by the external-execution path (argv[0] of the spawned
        // process comes from `cmd.argv0` below), so a placeholder suffices.
        // The builtin's arguments follow `DISPATCH_FLAG` and an explicit
        // `<name>`, so the child's dispatcher sees the name in a fixed slot.
        let bundled_name = context.command_name.clone();
        let mut child_args: Vec<CommandArg> = Vec::with_capacity(self.args.len() + 2);
        child_args.push(CommandArg::String(String::new())); // args[0], dropped
        if cfg!(windows) {
            // sill: Windows can't set a process's argv[0] (the `cmd.argv0` below is
            // ignored there), and uutils name themselves and pick their messages from it,
            // so errors read `bash.exe: ls-error-cannot-access-...`. Put the name first
            // instead; the child tells uutils it's the second argument.
            child_args.push(CommandArg::String(bundled_name.clone()));
            child_args.push(CommandArg::String(DISPATCH_FLAG.into()));
        } else {
            child_args.push(CommandArg::String(DISPATCH_FLAG.into()));
            child_args.push(CommandArg::String(bundled_name.clone()));
        }
        // sill: past Windows' command-line limit, the arguments go in a file.
        let total: usize = self
            .args
            .iter()
            .map(|a| if let CommandArg::String(s) = a { s.len() + 3 } else { 0 })
            .sum();
        let mut args_file = None;
        if cfg!(windows) && total > ARGS_FILE_THRESHOLD {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "shill-args-{}-{}.txt",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let mut payload = String::new();
            for a in &self.args {
                if let CommandArg::String(s) = a {
                    payload.push_str(s);
                    payload.push('\0');
                }
            }
            if std::fs::write(&path, payload).is_ok() {
                child_args.push(CommandArg::String(ARGS_FILE_FLAG.into()));
                child_args.push(CommandArg::String(path.to_string_lossy().into_owned()));
                args_file = Some(path);
            }
        }
        if args_file.is_none() {
            child_args.extend(self.args);
        }

        let mut cmd = commands::SimpleCommand::new(
            commands::ShellForCommand::ParentShell(context.shell),
            context.params,
            exe_path,
            child_args,
        );
        cmd.use_functions = false;
        // Override the spawned process's argv[0] so tools that report errors
        // via their own argv[0] (uutils' `uucore::util_name()` reads
        // `std::env::args_os()[0]` into a LazyLock at first use) render as
        // `<name>:` rather than `brush:`. Without this the child sees the
        // brush exe path as argv[0] and misattributes errors.
        cmd.argv0 = Some(bundled_name);

        let spawn_result = cmd.execute().await;
        let result = match spawn_result {
            Ok(spawned) => spawned.wait().await.map(Into::into),
            Err(e) => Err(e),
        };
        // The child deletes it after reading; this covers a child that never started.
        if let Some(path) = args_file {
            let _ = std::fs::remove_file(path);
        }
        Ok(result?)
    }
}

/// Registers a shim builtin for every name in the installed bundled-command
/// registry.
///
/// Uses `builtins::Registry::register_if_absent` so brush's own builtins (echo, printf,
/// true, false, etc.) win on conflict.
pub fn register_shims<SE: ShellExtensions>(shell: &mut brush_core::Shell<SE>) {
    let Some(registry) = REGISTRY.get() else {
        return;
    };
    for name in registry.keys() {
        shell
            .builtins_mut()
            .register_if_absent(name.clone(), Registration::of::<BundledCommand>());
    }
}

/// shill: in-process fast paths for ultra-hot trivial coreutils (`seq`, `wc`, `cat`, `head`,
/// `tail`, `basename`, `dirname`). Returns `None` for any flag, option, or error case that
/// should fall back to the full bundled uutils subprocess.
fn try_run_in_process<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    raw_args: &[CommandArg],
) -> Option<u8> {
    let mut args: Vec<&str> = Vec::with_capacity(raw_args.len());
    for a in raw_args {
        match a {
            CommandArg::String(s) => args.push(s.as_str()),
            CommandArg::Assignment(_) => return None,
        }
    }
    // Never intercept `--help` or `--version`; let uutils render exact help/version text.
    if args.iter().any(|&a| a == "--help" || a == "--version") {
        return None;
    }

    match context.command_name.as_str() {
        "seq" => fast_seq(context, &args),
        "wc" => fast_wc(context, &args),
        "cat" => fast_cat(context, &args),
        "head" => fast_head(context, &args),
        "tail" => fast_tail(context, &args),
        "basename" => fast_basename(context, &args),
        "dirname" => fast_dirname(context, &args),
        #[cfg(windows)]
        "cp" => fast_cp_pipe(context, &args),
        #[cfg(windows)]
        "tee" => fast_tee_pipe(context, &args),
        #[cfg(windows)]
        "ln" => fast_ln_symlink(context, &args),
        _ => None,
    }
}

enum WriteOutcome {
    Ok,
    BrokenPipe,
    Err,
}

fn write_chunk(w: &mut impl Write, data: &[u8]) -> WriteOutcome {
    match w.write_all(data) {
        Ok(()) => WriteOutcome::Ok,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => WriteOutcome::BrokenPipe,
        Err(_) => WriteOutcome::Err,
    }
}

fn resolve_fast_path<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    raw: &str,
) -> Option<std::path::PathBuf> {
    // Let uutils handle `/dev/null` or special paths consistently.
    if raw == "/dev/null" {
        return None;
    }
    let p = std::path::Path::new(raw);
    let mapped = brush_core::sys::fs::map_shell_path(p).unwrap_or_else(|| p.to_path_buf());
    Some(if mapped.is_absolute() {
        mapped
    } else {
        context.shell.working_dir().join(mapped)
    })
}

fn fast_seq<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    // Preserve GNU `seq -0 1` -> `-0` formatting by delegating `-0` arguments to uutils.
    if args.iter().any(|&a| a == "-0" || a.starts_with("-0.")) {
        return None;
    }
    let (first, step, last): (i128, i128, i128) = match args {
        [last] => (1, 1, last.parse().ok()?),
        [first, last] => (first.parse().ok()?, 1, last.parse().ok()?),
        [first, step, last] => (first.parse().ok()?, step.parse().ok()?, last.parse().ok()?),
        _ => return None,
    };
    if step == 0 {
        return None;
    }
    // Check overflow bounds up front so we never fall back after emitting partial output.
    if (step > 0 && last.checked_add(step).is_none())
        || (step < 0 && last.checked_add(step).is_none())
    {
        return None;
    }
    let mut out = context.stdout();
    let mut buf = String::with_capacity(4096);
    let mut cur = first;
    while (step > 0 && cur <= last) || (step < 0 && cur >= last) {
        use std::fmt::Write as _;
        let _ = writeln!(buf, "{cur}");
        if buf.len() >= 16 * 1024 {
            match write_chunk(&mut out, buf.as_bytes()) {
                WriteOutcome::Ok => buf.clear(),
                WriteOutcome::BrokenPipe => return Some(0),
                WriteOutcome::Err => return Some(1),
            }
        }
        cur += step;
    }
    if !buf.is_empty() {
        return match write_chunk(&mut out, buf.as_bytes()) {
            WriteOutcome::Ok | WriteOutcome::BrokenPipe => Some(0),
            WriteOutcome::Err => Some(1),
        };
    }
    Some(0)
}

fn fast_wc<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    // Only fast-path `-l` and `-c` (single flag, single file or stdin); delegate `-w`/`-m`/`-L`
    // to uutils for exact Unicode and vertical-tab whitespace semantics.
    let mut lines = false;
    let mut bytes = false;
    let mut files: Vec<&str> = Vec::new();
    let mut end_opts = false;

    for &a in args {
        if !end_opts && a == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && a.starts_with('-') && a.len() > 1 {
            if a.starts_with("--") {
                match a {
                    "--lines" => lines = true,
                    "--bytes" => bytes = true,
                    _ => return None,
                }
            } else {
                for ch in a[1..].chars() {
                    match ch {
                        'l' => lines = true,
                        'c' => bytes = true,
                        _ => return None,
                    }
                }
            }
        } else {
            files.push(a);
        }
    }
    if files.len() > 1 || (u8::from(lines) + u8::from(bytes)) != 1 {
        return None;
    }

    // Validate & prepare source BEFORE reading any non-replayable stdin.
    let count: u64 = if let Some(&f) = files.first() {
        if f == "-" {
            let mut stdin = context.stdin();
            let mut buf = [0u8; 32 * 1024];
            let mut total = 0u64;
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        total += if lines {
                            buf[..n].iter().filter(|&&b| b == b'\n').count() as u64
                        } else {
                            n as u64
                        };
                    }
                    Err(_) => return Some(1),
                }
            }
            total
        } else {
            // If MSYS path mapping rewrites the operand, defer to uutils so printed name matches.
            if brush_core::sys::fs::map_shell_path(std::path::Path::new(f)).is_some() {
                return None;
            }
            let path = resolve_fast_path(context, f)?;
            let mut file = std::fs::File::open(&path).ok()?;
            let meta = file.metadata().ok()?;
            if meta.is_dir() {
                return None;
            }
            if bytes && meta.is_file() {
                meta.len()
            } else {
                let mut buf = [0u8; 32 * 1024];
                let mut total = 0u64;
                loop {
                    match file.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            total += if lines {
                                buf[..n].iter().filter(|&&b| b == b'\n').count() as u64
                            } else {
                                n as u64
                            };
                        }
                        Err(_) => return Some(1),
                    }
                }
                total
            }
        }
    } else {
        let mut stdin = context.stdin();
        let mut buf = [0u8; 32 * 1024];
        let mut total = 0u64;
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total += if lines {
                        buf[..n].iter().filter(|&&b| b == b'\n').count() as u64
                    } else {
                        n as u64
                    };
                }
                Err(_) => return Some(1),
            }
        }
        total
    };

    let line = match files.first() {
        Some(&f) => format!("{count} {f}\n"),
        None => format!("{count}\n"),
    };
    match write_chunk(&mut context.stdout(), line.as_bytes()) {
        WriteOutcome::Ok | WriteOutcome::BrokenPipe => Some(0),
        WriteOutcome::Err => Some(1),
    }
}

fn fast_cat<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    if args.len() > 1 || args.iter().any(|&a| a.starts_with('-') && a != "-") {
        return None;
    }
    let mut out = context.stdout();
    // Guard against `cat f >> f` infinite self-append: when reading a named file, only use
    // the fast path if stdout is a pipe (never a regular file that could alias the input).
    let Some(&operand) = args.first() else {
        let mut stdin = context.stdin();
        return match std::io::copy(&mut stdin, &mut out) {
            Ok(_) => Some(0),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Some(0),
            Err(_) => Some(1),
        };
    };
    if operand == "-" {
        let mut stdin = context.stdin();
        return match std::io::copy(&mut stdin, &mut out) {
            Ok(_) => Some(0),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Some(0),
            Err(_) => Some(1),
        };
    }
    if !matches!(
        context
            .params
            .try_fd(context.shell, brush_core::openfiles::OpenFiles::STDOUT_FD),
        Some(brush_core::openfiles::OpenFile::PipeWriter(_))
    ) {
        return None;
    }
    let path = resolve_fast_path(context, operand)?;
    let mut file = std::fs::File::open(&path).ok()?;
    if file.metadata().ok()?.is_dir() {
        return None;
    }
    match std::io::copy(&mut file, &mut out) {
        Ok(_) => Some(0),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Some(0),
        Err(_) => Some(1),
    }
}

fn parse_head_tail_args<'a>(args: &[&'a str]) -> Option<(usize, Option<&'a str>)> {
    let mut n: usize = 10;
    let mut file: Option<&'a str> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if a == "-n" {
            let val = *args.get(i + 1)?;
            if val.starts_with(['+', '-']) {
                return None;
            }
            n = val.parse().ok()?;
            i += 2;
        } else if let Some(rest) = a.strip_prefix("-n") {
            if rest.starts_with(['+', '-']) {
                return None;
            }
            n = rest.parse().ok()?;
            i += 1;
        } else if let Some(rest) = a.strip_prefix('-') {
            if rest.is_empty() {
                if file.is_some() {
                    return None;
                }
                file = Some("-");
                i += 1;
            } else if rest.bytes().all(|b| b.is_ascii_digit()) {
                n = rest.parse().ok()?;
                i += 1;
            } else {
                return None;
            }
        } else {
            if file.is_some() {
                return None;
            }
            file = Some(a);
            i += 1;
        }
    }
    Some((n, file))
}

fn fast_head<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    let (n, file) = parse_head_tail_args(args)?;
    let mut out = context.stdout();

    // Stream bounded 8 KiB chunks without allocating an entire newline-free binary file.
    let mut copy_n_lines = |reader: &mut dyn Read| -> u8 {
        if n == 0 {
            return 0;
        }
        let mut buf = [0u8; 8192];
        let mut remaining = n;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => return 0,
                Ok(got) => {
                    let chunk = &buf[..got];
                    let mut end = got;
                    for (idx, &b) in chunk.iter().enumerate() {
                        if b == b'\n' {
                            remaining -= 1;
                            if remaining == 0 {
                                end = idx + 1;
                                break;
                            }
                        }
                    }
                    match write_chunk(&mut out, &chunk[..end]) {
                        WriteOutcome::Ok => {}
                        WriteOutcome::BrokenPipe => return 0,
                        WriteOutcome::Err => return 1,
                    }
                    if remaining == 0 {
                        return 0;
                    }
                }
                Err(_) => return 1,
            }
        }
    };

    match file {
        None | Some("-") => {
            // Never read ahead from a seekable shared stdin file (e.g. `{ head -1; head -1; } < f`).
            if !matches!(
                context
                    .params
                    .try_fd(context.shell, brush_core::openfiles::OpenFiles::STDIN_FD),
                Some(brush_core::openfiles::OpenFile::PipeReader(_))
            ) {
                return None;
            }
            let mut stdin = context.stdin();
            Some(copy_n_lines(&mut stdin))
        }
        Some(f) => {
            // Open and validate file even when `n == 0` so `head -n 0 missing` still errors.
            let path = resolve_fast_path(context, f)?;
            let mut file = std::fs::File::open(&path).ok()?;
            if file.metadata().ok()?.is_dir() {
                return None;
            }
            Some(copy_n_lines(&mut file))
        }
    }
}

fn fast_tail<SE: ShellExtensions>(context: &ExecutionContext<'_, SE>, args: &[&str]) -> Option<u8> {
    use std::collections::VecDeque;

    const MAX_FAST_TAIL_FILE_BYTES: u64 = 256 * 1024;
    const MAX_FAST_TAIL_LINE_BYTES: usize = 64 * 1024;

    let (n, file) = parse_head_tail_args(args)?;
    let mut out = context.stdout();

    let mut tail_reader = |reader: &mut dyn BufRead| -> u8 {
        if n == 0 {
            return 0;
        }
        let mut ring: VecDeque<Vec<u8>> = VecDeque::with_capacity(n.min(1024));
        loop {
            let mut line = Vec::new();
            let got = match reader.read_until(b'\n', &mut line) {
                Ok(g) => g,
                Err(_) => return 1,
            };
            if got == 0 {
                break;
            }
            if line.len() > MAX_FAST_TAIL_LINE_BYTES && ring.len() >= n {
                ring.pop_front();
            } else if ring.len() == n {
                ring.pop_front();
            }
            ring.push_back(line);
        }
        for line in ring {
            match write_chunk(&mut out, &line) {
                WriteOutcome::Ok => {}
                WriteOutcome::BrokenPipe => return 0,
                WriteOutcome::Err => return 1,
            }
        }
        0
    };

    match file {
        None | Some("-") => {
            if !matches!(
                context
                    .params
                    .try_fd(context.shell, brush_core::openfiles::OpenFiles::STDIN_FD),
                Some(brush_core::openfiles::OpenFile::PipeReader(_))
            ) {
                return None;
            }
            let mut r = std::io::BufReader::new(context.stdin());
            Some(tail_reader(&mut r))
        }
        Some(f) => {
            // Defer large files (> 256 KiB) to uutils' reverse-seek implementation, and validate
            // the file exists even when `n == 0`.
            let path = resolve_fast_path(context, f)?;
            let file = std::fs::File::open(&path).ok()?;
            let meta = file.metadata().ok()?;
            if meta.is_dir() || meta.len() > MAX_FAST_TAIL_FILE_BYTES {
                return None;
            }
            let mut r = std::io::BufReader::new(file);
            Some(tail_reader(&mut r))
        }
    }
}

fn fast_basename<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
) -> Option<u8> {
    let (raw, suffix) = match args {
        [a] if !a.starts_with('-') => (*a, None),
        [a, s] if !a.starts_with('-') => (*a, Some(*s)),
        _ => return None,
    };
    // Let uutils handle Windows drive prefixes (`C:/`, `C:foo`) and UNC roots (`//srv/share`).
    if raw.contains(':') || raw.starts_with("//") || raw.starts_with("\\\\") {
        return None;
    }
    if raw.is_empty() {
        return match write_chunk(&mut context.stdout(), b"\n") {
            WriteOutcome::Ok | WriteOutcome::BrokenPipe => Some(0),
            WriteOutcome::Err => Some(1),
        };
    }
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let trimmed = raw.trim_end_matches(seps);
    let base = if trimmed.is_empty() {
        "/"
    } else {
        trimmed.rsplit(seps).next().unwrap_or(trimmed)
    };
    let final_base = match suffix {
        Some(s) if !s.is_empty() && base.len() > s.len() => base.strip_suffix(s).unwrap_or(base),
        _ => base,
    };
    let mut out = String::with_capacity(final_base.len() + 1);
    out.push_str(final_base);
    out.push('\n');
    match write_chunk(&mut context.stdout(), out.as_bytes()) {
        WriteOutcome::Ok | WriteOutcome::BrokenPipe => Some(0),
        WriteOutcome::Err => Some(1),
    }
}

fn fast_dirname<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
) -> Option<u8> {
    let [raw] = args else {
        return None;
    };
    if raw.starts_with('-') {
        return None;
    }
    // Let uutils handle Windows drive prefixes (`C:/Windows`, `C:/`, `E:/OSS`) and UNC roots.
    if raw.contains(':') || raw.starts_with("//") || raw.starts_with("\\\\") {
        return None;
    }
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let trimmed = raw.trim_end_matches(seps);
    let dir = if trimmed.is_empty() {
        if raw.is_empty() { "." } else { "/" }
    } else if let Some(idx) = trimmed.rfind(seps) {
        let prefix = trimmed[..idx].trim_end_matches(seps);
        if prefix.is_empty() { "/" } else { prefix }
    } else {
        "."
    };
    let mut out = String::with_capacity(dir.len() + 1);
    out.push_str(dir);
    out.push('\n');
    match write_chunk(&mut context.stdout(), out.as_bytes()) {
        WriteOutcome::Ok | WriteOutcome::BrokenPipe => Some(0),
        WriteOutcome::Err => Some(1),
    }
}

#[cfg(windows)]
fn is_windows_named_pipe(raw: &str) -> bool {
    raw.starts_with(r"\\.\pipe\") || raw.starts_with("//./pipe/")
}

/// shill: uutils `cp` calls Win32 `CopyFileExW` which fails with EBUSY/EINVAL on Windows
/// named pipes used by process substitution (`cp <(a) >(b)`, `cp <(a) file`, `cp file >(b)`).
/// Stream directly when either operand is a named pipe.
#[cfg(windows)]
fn fast_cp_pipe<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
) -> Option<u8> {
    let [src_raw, dst_raw] = args else {
        return None;
    };
    if src_raw.starts_with('-') || dst_raw.starts_with('-') {
        return None;
    }
    let src_is_pipe = is_windows_named_pipe(src_raw);
    let dst_is_pipe = is_windows_named_pipe(dst_raw);
    if !src_is_pipe && !dst_is_pipe {
        return None;
    }
    let src_path = if src_is_pipe {
        std::path::PathBuf::from(src_raw)
    } else {
        resolve_fast_path(context, src_raw)?
    };
    let dst_path = if dst_is_pipe {
        std::path::PathBuf::from(dst_raw)
    } else {
        resolve_fast_path(context, dst_raw)?
    };
    if !dst_is_pipe && dst_path.is_dir() {
        return None;
    }
    let mut reader = match std::fs::File::open(&src_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(context.stderr(), "cp: '{src_raw}': {e}");
            return Some(1);
        }
    };
    let mut writer = if dst_is_pipe {
        std::fs::OpenOptions::new().write(true).open(&dst_path)
    } else {
        std::fs::File::create(&dst_path)
    };
    let writer = match writer {
        Ok(ref mut f) => f,
        Err(e) => {
            let _ = writeln!(context.stderr(), "cp: '{dst_raw}': {e}");
            return Some(1);
        }
    };
    if let Err(e) = std::io::copy(&mut reader, writer).and_then(|_| writer.flush()) {
        let _ = writeln!(context.stderr(), "cp: '{src_raw}' -> '{dst_raw}': {e}");
        return Some(1);
    }
    if dst_is_pipe {
        // shill: FlushFileBuffers blocks until the psub server has read all written bytes.
        let _ = writer.sync_all();
    }
    Some(0)
}

/// shill: uutils `tee` opens outputs with `CREATE_ALWAYS`, which Win32 rejects with
/// `ERROR_INVALID_PARAMETER` on named pipes (`echo hi | tee >(cat)`). Stream in-process
/// when any output operand is a Windows named pipe.
#[cfg(windows)]
fn fast_tee_pipe<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
) -> Option<u8> {
    let mut append = false;
    let mut end_opts = false;
    let mut targets: Vec<&str> = Vec::with_capacity(args.len());
    for &a in args {
        if !end_opts && a == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && a.starts_with('-') && a.len() > 1 {
            if a == "-a" || a == "--append" {
                append = true;
            } else {
                return None;
            }
        } else {
            targets.push(a);
        }
    }
    if !targets.iter().any(|t| is_windows_named_pipe(t)) {
        return None;
    }
    let mut exit_code: u8 = 0;
    let mut writers: Vec<(&str, std::fs::File)> = Vec::with_capacity(targets.len());
    for target in targets {
        let opened = if is_windows_named_pipe(target) {
            std::fs::OpenOptions::new().write(true).open(target)
        } else {
            let Some(path) = resolve_fast_path(context, target) else {
                return None;
            };
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(!append)
                .append(append)
                .open(path)
        };
        match opened {
            Ok(f) => writers.push((target, f)),
            Err(e) => {
                let _ = writeln!(context.stderr(), "tee: {target}: {e}");
                exit_code = 1;
            }
        }
    }
    let mut stdin = context.stdin();
    let mut stdout = context.stdout();
    let mut stdout_open = true;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = writeln!(context.stderr(), "tee: {e}");
                return Some(1);
            }
        };
        let chunk = &buf[..n];
        if stdout_open {
            match write_chunk(&mut stdout, chunk) {
                WriteOutcome::Ok => {}
                WriteOutcome::BrokenPipe => stdout_open = false,
                WriteOutcome::Err => {
                    stdout_open = false;
                    exit_code = 1;
                }
            }
        }
        let mut i = 0;
        while i < writers.len() {
            match write_chunk(&mut writers[i].1, chunk) {
                WriteOutcome::Ok => i += 1,
                WriteOutcome::BrokenPipe => {
                    writers.remove(i);
                }
                WriteOutcome::Err => {
                    let _ = writeln!(context.stderr(), "tee: {}: write error", writers[i].0);
                    writers.remove(i);
                    exit_code = 1;
                }
            }
        }
    }
    for (target, w) in &mut writers {
        let _ = w.flush();
        if is_windows_named_pipe(target) {
            let _ = w.sync_all();
        }
    }
    Some(exit_code)
}

/// shill: uutils `ln -s` on Windows passes POSIX `/` separators verbatim into Win32
/// `CreateSymbolicLinkW` (which NTFS reparse points do not normalize, breaking `cd ./symlink`)
/// and can misclassify relative directory targets as file symlinks. Handle standard `ln -s`
/// in-process using backslashes and `symlink_dir` when the resolved target is a directory.
///
/// Safety guarantees under `-f`:
/// - Never removes a real (non-symlink) directory.
/// - Refuses same-file self-overwrite (`ln -sf a a`).
/// - Renames an existing destination to a sibling backup before symlink creation and restores
///   it if `CreateSymbolicLinkW` fails (e.g. without Developer Mode / privilege 1314).
/// - Never returns `None` (fallback) after mutating the filesystem.
#[cfg(windows)]
fn fast_ln_symlink<SE: ShellExtensions>(
    context: &ExecutionContext<'_, SE>,
    args: &[&str],
) -> Option<u8> {
    use brush_core::sys::fs::PathExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

    let mut symbolic = false;
    let mut force = false;
    let mut no_deref = false;
    let mut no_target_dir = false;
    let mut end_opts = false;
    let mut operands: Vec<&str> = Vec::with_capacity(args.len());

    for &a in args {
        if !end_opts && a == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && a.starts_with('-') && a.len() > 1 {
            if let Some(long) = a.strip_prefix("--") {
                match long {
                    "symbolic" => symbolic = true,
                    "force" => force = true,
                    "no-dereference" => no_deref = true,
                    "no-target-directory" => no_target_dir = true,
                    _ => return None,
                }
            } else {
                for ch in a[1..].chars() {
                    match ch {
                        's' => symbolic = true,
                        'f' => force = true,
                        'n' => no_deref = true,
                        'T' => no_target_dir = true,
                        _ => return None,
                    }
                }
            }
        } else {
            operands.push(a);
        }
    }

    if !symbolic || operands.is_empty() || operands.len() > 2 {
        return None;
    }

    let target_raw = operands[0];
    let (dst_path, dst_display) = if operands.len() == 2 {
        let link_raw = operands[1];
        let link_path = resolve_fast_path(context, link_raw)?;
        let link_is_existing_dir = if no_target_dir {
            false
        } else if no_deref {
            link_path
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_dir())
        } else {
            link_path.is_dir()
        };
        if link_is_existing_dir {
            let base = std::path::Path::new(target_raw.trim_end_matches(['/', '\\']))
                .file_name()?;
            let joined = link_path.join(base);
            let disp = format!(
                "{}/{}",
                link_raw.trim_end_matches(['/', '\\']),
                base.to_string_lossy()
            );
            (joined, disp)
        } else {
            (link_path, link_raw.to_owned())
        }
    } else {
        let base =
            std::path::Path::new(target_raw.trim_end_matches(['/', '\\'])).file_name()?;
        let disp = base.to_string_lossy().into_owned();
        (context.shell.working_dir().join(base), disp)
    };

    // Convert `/` -> `\` so Windows kernel reparse-point resolution can traverse the link.
    // Only map POSIX `/c/...` drive syntax when the mapped native path actually exists,
    // preserving arbitrary literal targets otherwise.
    let mapped_target = brush_core::sys::fs::map_shell_path(std::path::Path::new(target_raw))
        .filter(|p| p.exists())
        .map_or_else(
            || target_raw.replace('/', "\\"),
            |p| p.to_string_lossy().replace('/', "\\"),
        );

    let probe = {
        let t = std::path::Path::new(&mapped_target);
        if t.is_absolute()
            || t.has_root()
            || matches!(t.components().next(), Some(std::path::Component::Prefix(_)))
        {
            t.to_path_buf()
        } else {
            dst_path
                .parent()
                .unwrap_or_else(|| context.shell.working_dir())
                .join(t)
        }
    };

    let backup_path = if let Ok(dst_meta) = dst_path.symlink_metadata() {
        if !force {
            return None;
        }
        // Real (non-symlink) directories must never be removed by `ln -sf` / `ln -sfT`.
        if dst_meta.file_type().is_dir() {
            let _ = writeln!(
                context.stderr(),
                "ln: cannot overwrite directory '{dst_display}'"
            );
            return Some(1);
        }
        // Refuse same-file self-overwrite (`ln -sf a a`) before touching the file.
        if !dst_meta.file_type().is_symlink()
            && probe
                .symlink_metadata()
                .is_ok_and(|m| !m.file_type().is_symlink())
            && let (Ok(src_id), Ok(dst_id)) =
                (probe.get_device_and_inode(), dst_path.get_device_and_inode())
            && src_id == dst_id
        {
            let _ = writeln!(
                context.stderr(),
                "ln: '{target_raw}' and '{dst_display}' are the same file"
            );
            return Some(1);
        }
        let parent = dst_path
            .parent()
            .unwrap_or_else(|| context.shell.working_dir());
        let fname = dst_path
            .file_name()
            .map_or_else(|| "link".to_owned(), |n| n.to_string_lossy().into_owned());
        let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let bak = parent.join(format!(
            ".{fname}.shill-ln-bak-{}-{seq}",
            std::process::id()
        ));
        if let Err(e) = std::fs::rename(&dst_path, &bak) {
            let _ = writeln!(
                context.stderr(),
                "ln: cannot remove '{dst_display}': {e}"
            );
            return Some(1);
        }
        Some(bak)
    } else {
        None
    };

    let created = if probe.is_dir() {
        std::os::windows::fs::symlink_dir(&mapped_target, &dst_path)
    } else {
        std::os::windows::fs::symlink_file(&mapped_target, &dst_path)
    };

    match created {
        Ok(()) => {
            if let Some(bak) = backup_path {
                let _ = if is_windows_dir_symlink(&bak) {
                    std::fs::remove_dir(&bak)
                } else {
                    std::fs::remove_file(&bak)
                };
            }
            Some(0)
        }
        Err(e) => {
            if let Some(bak) = backup_path {
                let _ = std::fs::rename(&bak, &dst_path);
            }
            let _ = writeln!(
                context.stderr(),
                "ln: failed to create symbolic link '{dst_display}': {e}"
            );
            Some(1)
        }
    }
}

#[cfg(windows)]
fn is_windows_dir_symlink(path: &std::path::Path) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    path.symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink() && (m.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0)
}
