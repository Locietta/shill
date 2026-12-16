//! `shill`: the brush-based Bash interpreter with native Windows adapter and enhanced MCP server.

/// Runs the shell with the process's command line. Never returns normally.
pub fn run() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let rest_args = args.get(1..).unwrap_or(&[]);

    if rest_args.first().is_some_and(|a| a == hooks::HOOK_ARG) {
        let rest: Vec<String> = rest_args[1..]
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        hooks::run_cli(&rest);
    }
    if rest_args.first().is_some_and(|a| a == NO_EDITOR_ARG) {
        eprintln!(
            "shill: git asked for an editor, and no one is at a terminal to use one: give the \
             message with -m (or --no-edit to keep the one it has)"
        );
        std::process::exit(0);
    }
    #[cfg(windows)]
    if rest_args.first().is_some_and(|a| a == console::HELPER_ARG) {
        console::run_helper();
    }
    // shill: fast-path bundled coreutils dispatch BEFORE console/PATH/env_defaults/gitconfig
    // initialization and BEFORE building the ~85-entry HashMap registry.
    if rest_args
        .first()
        .is_some_and(|a| a == brush_shell::bundled::DISPATCH_FLAG)
        || (cfg!(windows)
            && rest_args
                .get(1)
                .is_some_and(|a| a == brush_shell::bundled::DISPATCH_FLAG))
    {
        #[cfg(windows)]
        if !util::env_flag("NO_ENV_DEFAULTS") {
            env_defaults::english_messages();
        }
        if let Some(code) = brush_shell::bundled::maybe_dispatch() {
            std::process::exit(code);
        }
    }
    // shill: persistent warm MCP worker (inherits console, PATH, and env defaults from the
    // MCP server parent process, so skips redundant Windows startup work).
    if rest_args.len() == 1 && rest_args[0] == mcp::WORKER_ARG {
        #[cfg(windows)]
        {
            console::own_std_handles();
            if !util::env_flag("NO_ENV_DEFAULTS") {
                env_defaults::english_messages();
            }
        }
        mcp::run_worker();
    }
    // A command of shill's MCP server: save the session's state as the shell ends. The
    // variable is the server's to this process only, so it isn't passed on.
    if let Some(base) = util::env_var_os("MCP_STATE") {
        // SAFETY: the process is single-threaded here (before the shell's runtime starts).
        unsafe {
            std::env::remove_var(mcp::STATE_VAR);
        }
        brush_shell::session_state::save_on_exit(base.into());
    }
    trace_invocation(&args);
    let is_help = rest_args.len() == 1 && rest_args[0] == "--help";
    let is_doctor = rest_args.len() == 1 && rest_args[0] == doctor::ARG;
    if is_help {
        // What shill is, before brush's option list: `--help` is where an agent that meets an
        // unknown shell looks first.
        print!("{}", help_header());
    }
    if rest_args.len() == 1 && rest_args[0] == "--version" {
        println!(
            "shill {} (brush {}, {})",
            env!("CARGO_PKG_VERSION"),
            brush_shell::productinfo::PRODUCT_VERSION,
            brush_shell::productinfo::PRODUCT_GIT_VERSION
        );
        std::process::exit(0);
    }
    #[cfg(windows)]
    {
        console::own_std_handles();
        if !is_help {
            console::ensure_invisible();
        }
        tools::put_tools_dir_on_path();
        if !is_help && !is_doctor {
            tools::ensure_drive_tmp();
        }
        env_defaults::apply();
        // shill: only allocate String argv for script_hint when running under an npm lifecycle.
        if std::env::var_os("npm_lifecycle_event").is_some() {
            let rest_str: Vec<String> = rest_args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            if let Some(note) = script_hint::hint(&rest_str, |name| std::env::var(name).ok()) {
                eprintln!("{note}");
            }
        }
    }
    if rest_args.len() == 1 && rest_args[0] == mcp::ARG {
        mcp::serve();
    }
    if is_doctor {
        doctor::run();
    }

    brush_shell::entry::run();
}

/// The start of `--help`: shill, its MCP server and its settings.
fn help_header() -> String {
    format!(
        "\
shill {}: native Bash for Windows, for coding agents (https://github.com/Locietta/shill)

  bash.exe -c 'COMMAND'    run a command          bash.exe SCRIPT [ARGS]   run a script
  bash.exe --mcp           an MCP server on stdin/stdout (tools: bash, bash_wait, bash_snapshot, bash_output, bash_kill)
  bash.exe --hook <event>  Antigravity lifecycle hook handler (pre-invocation, stop)
  bash.exe --doctor        check bundled tools, PATH, toolchains, and agent harness configs

Settings (environment): SHILL_CONSOLE_CP (code page, default 65001), SHILL_MCP_ROOT (where
MCP commands start), SHILL_EVENTS_DIR (background job spool dir), SHILL_NO_ENV_DEFAULTS=1,
SHILL_TRACE=FILE. Bundled tools are in SHILL_TOOLS_DIR.

Shell options (shill is a fork of sill/brush):

",
        env!("CARGO_PKG_VERSION")
    )
}

/// The argument that makes shill the editor git gets when no one is at a terminal (see
/// `env_defaults::no_editor_for_git`).
const NO_EDITOR_ARG: &str = "--shill-no-editor";

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used on Windows; tested everywhere")
)]
mod script_hint;

mod doctor;
mod hooks;
mod mcp;
mod util;

fn format_trace_line(pid: u32, cwd: &str, argv: &[String]) -> String {
    let mut line = serde_json::json!({
        "pid": pid,
        "cwd": cwd,
        "argv": argv,
    })
    .to_string();
    line.push('\n');
    line
}

/// `SHILL_TRACE=<file>` appends each invocation's arguments and working
/// directory to the file, one JSON line each.
fn trace_invocation(args: &[std::ffi::OsString]) {
    use std::io::Write as _;

    let Some(path) = util::env_var_os("TRACE") else {
        return;
    };
    let argv: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let line = format_trace_line(std::process::id(), &cwd, &argv);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Started without a console (Claude Code starts the shell detached), shill would give every
/// console program it runs a new console of its own, each with a window: one flashing up
/// per command on the user's screen, and no console state shared between them (a `chcp`
/// didn't carry from one program to the next). Git Bash (Cygwin) creates an
/// invisible console for its programs in that case, and so does shill. Windows 11 24H2 and
/// later have `AllocConsoleWithOptions` for it; on older versions shill attaches to the
/// windowless console of a short-lived helper process (`attach_helper_console`). If both
/// fail, the launcher starts each program with `CREATE_NO_WINDOW` (brush-core
/// `compose_std_command`).
///
/// That console's code pages are UTF-8 (65001). The harness reads output as UTF-8, and
/// console programs (cmd, PowerShell 5.1, MSVC, ipconfig, ...) write in the console's code
/// page: with the OEM default, their text in any non-ASCII language reached the model as
/// mojibake, and characters outside the code page were lost as `?`. Under 65001 Windows'
/// own messages also come out in English. Only a console shill created, or a windowless one
/// it was started with alone (`CREATE_NO_WINDOW`), is changed, never a terminal. Batch files are then read as UTF-8 too: ones saved in the old local
/// code page with non-ASCII text misread, so `SHILL_CONSOLE_CP=<code page>` (e.g. 936)
/// sets another one.
#[cfg(windows)]
mod console {
    use windows_sys::Win32::Foundation::{HANDLE, S_OK};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetConsoleCP, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleOutputCP, SetStdHandle,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    /// The argument that makes shill a console helper (see `attach_helper_console`).
    pub(crate) const HELPER_ARG: &str = "--shill-console-helper";

    /// `ALLOC_CONSOLE_OPTIONS`, declared here: the function is looked up at run time, so
    /// shill still starts on Windows versions without it.
    #[repr(C)]
    struct AllocConsoleOptions {
        mode: i32,
        use_show_window: i32,
        show_window: u16,
    }
    const ALLOC_CONSOLE_MODE_NO_WINDOW: i32 = 2;
    type AllocConsoleWithOptions =
        unsafe extern "system" fn(*const AllocConsoleOptions, *mut i32) -> i32;

    /// Makes shill's own standard handles non-inheritable. Windows gives a child every
    /// inheritable handle of its parent, so a background job (`server > log 2>&1 &`) kept a
    /// copy of the harness's stdout pipe and the harness never saw it close: opencode (and
    /// any `communicate()`-style runner) waited until its timeout. Children still get their
    /// standard streams: the launcher passes them as duplicates made for each child.
    pub(crate) fn own_std_handles() {
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls; a failure (no handle, a console) is harmless.
            unsafe {
                let h = GetStdHandle(id);
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }

    /// Creates an invisible console if shill has none. Returns whether it did.
    pub(crate) fn ensure_invisible() -> bool {
        // SAFETY: plain Win32 call; GetConsoleCP returns 0 when there's no console.
        if unsafe { GetConsoleCP() } != 0 {
            if own_hidden_console() {
                set_code_page();
            }
            return false;
        }
        // A new or attached console becomes the standard handles that weren't redirected;
        // shill's own (the harness's pipes) must stay as they are.
        let ids: [STD_HANDLE; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        // SAFETY: plain Win32 calls.
        let saved: Vec<HANDLE> = ids.iter().map(|&id| unsafe { GetStdHandle(id) }).collect();
        let forced_fallback = super::util::env_flag("CONSOLE_FALLBACK");
        let ok = match alloc_console_with_options() {
            Some(alloc) if !forced_fallback => alloc(),
            _ => attach_helper_console(),
        };
        for (&id, &handle) in ids.iter().zip(&saved) {
            // SAFETY: restoring the handles read above.
            unsafe { SetStdHandle(id, handle) };
        }
        if ok {
            set_code_page();
        }
        ok
    }

    /// Whether shill was started with a console of its own that has no window: what a
    /// harness's `CREATE_NO_WINDOW` gives it (Node's `windowsHide`, Python's
    /// `CREATE_NO_WINDOW`). That console is as much shill's as one it creates; it got the
    /// system's OEM code page (936 on a Chinese system), so console programs' text reached
    /// the harness in GBK. A console with a window, or a pseudoconsole (Windows Terminal,
    /// VS Code), or one shared with the process that started shill, is someone's terminal.
    fn own_hidden_console() -> bool {
        use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
        // SAFETY: plain Win32 calls; the list holds as many entries as it's given room for.
        unsafe {
            if !GetConsoleWindow().is_null() {
                return false;
            }
            let mut pids = [0u32; 4];
            GetConsoleProcessList(pids.as_mut_ptr(), 4) == 1 && pids[0] == std::process::id()
        }
    }

    /// Sets the console's code pages: UTF-8, or `SHILL_CONSOLE_CP`.
    fn set_code_page() {
        let cp = super::util::env_var("CONSOLE_CP")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(65001);
        // SAFETY: plain Win32 calls on shill's own console.
        unsafe {
            SetConsoleOutputCP(cp);
            SetConsoleCP(cp);
        }
    }

    /// Windows 11 24H2 and later: `AllocConsoleWithOptions(NO_WINDOW)`.
    fn alloc_console_with_options() -> Option<impl Fn() -> bool> {
        // SAFETY: plain Win32 calls; the function pointer is checked for presence.
        unsafe {
            let kernel32: Vec<u16> = "kernel32.dll".encode_utf16().chain(Some(0)).collect();
            let module = GetModuleHandleW(kernel32.as_ptr());
            if module.is_null() {
                return None;
            }
            let proc = GetProcAddress(module, c"AllocConsoleWithOptions".as_ptr().cast())?;
            // SAFETY: the documented signature of AllocConsoleWithOptions.
            let alloc: AllocConsoleWithOptions = std::mem::transmute(proc);
            Some(move || {
                let options = AllocConsoleOptions {
                    mode: ALLOC_CONSOLE_MODE_NO_WINDOW,
                    use_show_window: 0,
                    show_window: 0,
                };
                let mut result = 0;
                alloc(&raw const options, &raw mut result) == S_OK
            })
        }
    }

    /// Earlier Windows (Cygwin's workaround, in short): start a helper (shill itself) with
    /// `CREATE_NO_WINDOW`, which gives it a console with no window, attach to that console,
    /// and let the helper go. The console lives on while shill is attached.
    fn attach_helper_console() -> bool {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(mut helper) = std::process::Command::new(exe)
            .arg(HELPER_ARG)
            .env_remove("SHILL_TRACE")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return false;
        };
        // shill: wait for the helper's 1-byte readiness signal instead of blind 2 ms sleep polling.
        if let Some(mut out) = helper.stdout.take() {
            use std::io::Read as _;
            let mut ready = [0u8; 1];
            let _ = out.read(&mut ready);
        }
        let mut attached = false;
        for _ in 0..10 {
            // SAFETY: plain Win32 call with the helper's process id.
            if unsafe { AttachConsole(helper.id()) } != 0 {
                attached = true;
                break;
            }
            std::thread::yield_now();
        }
        // Closing its stdin ends the helper.
        drop(helper.stdin.take());
        let _ = helper.wait();
        attached
    }

    /// The helper: signals readiness on stdout, waits for its stdin to close, then exits.
    pub(crate) fn run_helper() -> ! {
        use std::io::Write as _;
        let _ = std::io::stdout().write_all(b"1");
        let _ = std::io::stdout().flush();
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(0)
    }
}

/// Bundled native tools that aren't coreutils (grep, sed, awk, find, xargs, diff, ...)
/// live in `tools\` beside the executable. The coreutils are built in.
#[cfg(windows)]
mod tools {
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};

    /// Puts shill's directory and `<exe dir>\tools` first on `PATH`, so `bash script.sh`,
    /// `#!/bin/bash`, and the bundled tools are deterministic whatever else is installed
    /// (e.g. Git's MSYS tools, or WSL's launcher). Under Scoop, prefers the unversioned
    /// `..\current` directory over the resolved `<version>` directory so tools like Bazel
    /// see a stable `PATH` across upgrades and agree with `BAZEL_SH` / system `PATH`.
    /// `SHILL_NO_TOOLS=1` turns off adding `tools\` and setting `SHILL_TOOLS_DIR`.
    pub(crate) fn put_tools_dir_on_path() {
        let Some((install_dir, real_dir)) = resolve_install_dirs() else {
            return;
        };

        let mut dirs = vec![install_dir.clone()];
        let mut stale = Vec::new();
        if normalized_key(&install_dir) != normalized_key(&real_dir) {
            stale.push(real_dir.clone());
        }

        let no_tools = super::util::env_flag("NO_TOOLS");
        if !no_tools && let Some(dir) = tools_dir(&install_dir) {
            // SAFETY: called first thing in `main`, before the shell starts any threads.
            unsafe {
                std::env::set_var("SHILL_TOOLS_DIR", &dir);
            }
            dirs.push(dir);
            if !stale.is_empty() {
                stale.push(real_dir.join("tools"));
            }
        }

        let current = std::env::var_os("PATH").unwrap_or_default();
        if let Some(updated) = build_updated_path(&current, &dirs, &stale, dir_has_bash) {
            // SAFETY: called first thing in `main`, before the shell starts any threads.
            unsafe { std::env::set_var("PATH", updated) };
        }
    }

    fn dir_has_bash(dir: &Path) -> bool {
        !dir.as_os_str().is_empty() && dir.join("bash.exe").is_file()
    }

    fn normalized_key(path: &Path) -> String {
        super::util::normalize_path_str(&path.to_string_lossy())
    }

    /// Computes the updated `PATH` value, or `None` if `current` already satisfies `dirs`
    /// without redundant versioned aliases.
    fn build_updated_path(
        current: &OsStr,
        dirs: &[PathBuf],
        stale: &[PathBuf],
        has_bash: impl Fn(&Path) -> bool,
    ) -> Option<OsString> {
        let present: Vec<PathBuf> = if current.is_empty() {
            Vec::new()
        } else {
            std::env::split_paths(current).collect()
        };
        let present_keys: Vec<String> = present.iter().map(|p| normalized_key(p)).collect();
        let stale_keys: Vec<String> = stale.iter().map(|p| normalized_key(p)).collect();

        // If shill's own directory is already on PATH, only hoist it to the front when an
        // earlier entry provides a competing bash.exe (e.g. WSL in System32 or Git Bash).
        let hoist_exe = dirs.first().is_some_and(|dir| {
            let key = normalized_key(dir);
            present_keys
                .iter()
                .position(|p| p == &key)
                .is_some_and(|idx| present[..idx].iter().any(|p| has_bash(p)))
        });

        let mut to_prepend = Vec::new();
        let mut drop_keys = stale_keys;
        for (i, dir) in dirs.iter().enumerate() {
            let key = normalized_key(dir);
            let already_present = present_keys.iter().any(|p| p == &key);
            if i == 0 && hoist_exe {
                to_prepend.push(dir.clone());
                drop_keys.push(key);
            } else if !already_present {
                to_prepend.push(dir.clone());
            }
        }

        let has_dropped = present_keys
            .iter()
            .any(|p| drop_keys.iter().any(|d| d == p));
        if to_prepend.is_empty() && !has_dropped {
            return None;
        }

        if !has_dropped {
            let mut out = OsString::new();
            for (idx, dir) in to_prepend.iter().enumerate() {
                if idx > 0 {
                    out.push(";");
                }
                out.push(dir.as_os_str());
            }
            if !current.is_empty() {
                out.push(";");
                out.push(current);
            }
            return Some(out);
        }

        let mut rebuilt: Vec<PathBuf> = to_prepend;
        for (entry, key) in present.into_iter().zip(present_keys) {
            if drop_keys.iter().any(|d| d == &key) {
                continue;
            }
            rebuilt.push(entry);
        }
        std::env::join_paths(&rebuilt).ok().or_else(|| {
            let mut out = OsString::new();
            for (idx, p) in rebuilt.iter().enumerate() {
                if idx > 0 {
                    out.push(";");
                }
                out.push(p.as_os_str());
            }
            Some(out)
        })
    }

    /// `/tmp` in shill is what Windows makes of it: `\tmp` on the current drive, the same
    /// directory every program given a `/tmp/...` path opens (and Claude Code's file tools
    /// use). Create it if it's missing so `> /tmp/x` works; failures are ignored.
    pub(crate) fn ensure_drive_tmp() {
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        let Some(std::path::Component::Prefix(prefix)) = cwd.components().next() else {
            return;
        };
        let mut tmp = OsString::from(prefix.as_os_str());
        tmp.push("\\tmp");
        let tmp = PathBuf::from(tmp);
        if !tmp.is_dir() {
            let _ = std::fs::create_dir(&tmp);
        }
    }

    /// The executable's real path (cached once per process). Started through a link
    /// (winget puts one for a portable package in its Links folder), `current_exe` is the
    /// link's path, whose directory has no `tools`.
    fn real_exe() -> Option<PathBuf> {
        static REAL_EXE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        REAL_EXE
            .get_or_init(|| {
                let exe = std::env::current_exe().ok()?;
                Some(resolve_real_exe(&exe))
            })
            .clone()
    }

    fn resolve_real_exe(exe: &Path) -> PathBuf {
        let Ok(real) = std::fs::canonicalize(exe) else {
            return exe.to_path_buf();
        };
        let real = real.to_string_lossy();
        PathBuf::from(super::util::strip_verbatim_prefix(&real).into_owned())
    }

    /// Returns `(preferred_install_dir, canonical_real_dir)` for the current executable.
    fn resolve_install_dirs() -> Option<(PathBuf, PathBuf)> {
        let real_dir = real_exe()?.parent()?.to_path_buf();
        let install_dir = prefer_scoop_current(&real_dir);
        Some((install_dir, real_dir))
    }

    /// Under Scoop (`<scoop>\apps\shill\current` -> `<scoop>\apps\shill\<version>`), prefer the
    /// unversioned `current` junction/symlink over the resolved versioned directory.
    fn prefer_scoop_current(real_dir: &Path) -> PathBuf {
        let Some(parent) = real_dir.parent() else {
            return real_dir.to_path_buf();
        };
        if real_dir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("current"))
        {
            return real_dir.to_path_buf();
        }
        let candidate = parent.join("current");
        // Scoop creates `current` as an NTFS junction (or directory symlink). On Windows,
        // `std::fs::read_link` succeeds for both junctions and symlinks (unlike
        // `FileType::is_symlink`, which is false for junctions).
        if std::fs::read_link(&candidate).is_ok()
            && candidate.is_dir()
            && super::util::normalize_path(&candidate) == super::util::normalize_path(real_dir)
        {
            return candidate;
        }
        real_dir.to_path_buf()
    }

    fn tools_dir(exe_dir: &Path) -> Option<PathBuf> {
        let dir = exe_dir.join("tools");
        dir.is_dir().then_some(dir)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(prefix: &str) -> Self {
                let n = SEQ.fetch_add(1, Ordering::Relaxed);
                let path = super::super::util::long_temp_dir()
                    .join(format!("shill-tools-{prefix}-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&path);
                std::fs::create_dir_all(&path).unwrap();
                let canon = resolve_real_exe(&path);
                Self(canon)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn create_junction(link: &Path, target: &Path) {
            let status = Command::new("cmd.exe")
                .args([
                    "/d",
                    "/c",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &target.to_string_lossy(),
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn cmd mklink /J");
            assert!(
                status.success(),
                "mklink /J failed for {link:?} -> {target:?}"
            );
        }

        #[test]
        fn prefer_scoop_current_uses_junction_pointing_to_version_dir() {
            let root = TempDir::new("scoop-junction");
            let versioned = root.0.join("0.8.2");
            let current = root.0.join("current");
            std::fs::create_dir_all(versioned.join("tools")).unwrap();
            std::fs::write(versioned.join("bash.exe"), b"").unwrap();
            create_junction(&current, &versioned);

            let real_dir = resolve_real_exe(&current.join("bash.exe"))
                .parent()
                .unwrap()
                .to_path_buf();
            let canon_versioned = resolve_real_exe(&versioned);
            assert_eq!(real_dir, canon_versioned);
            assert_eq!(prefer_scoop_current(&real_dir), current);
            assert_eq!(tools_dir(&current), Some(current.join("tools")));
        }

        #[test]
        fn prefer_scoop_current_ignores_plain_dir_or_different_target() {
            let root = TempDir::new("scoop-mismatch");
            let v1 = root.0.join("0.8.1");
            let v2 = root.0.join("0.8.2");
            let current = root.0.join("current");
            std::fs::create_dir_all(&v1).unwrap();
            std::fs::create_dir_all(&v2).unwrap();

            // Plain directory named `current` (not a junction/symlink) must not be used.
            std::fs::create_dir_all(&current).unwrap();
            assert_eq!(prefer_scoop_current(&v1), v1);
            std::fs::remove_dir(&current).unwrap();

            // Junction pointing to v2 must not rewrite an explicit v1 invocation.
            create_junction(&current, &v2);
            let canon_v1 = resolve_real_exe(&v1);
            let canon_v2 = resolve_real_exe(&v2);
            assert_eq!(prefer_scoop_current(&canon_v1), canon_v1);
            assert_eq!(prefer_scoop_current(&canon_v2), current);
        }

        #[test]
        fn build_updated_path_prepends_and_deduplicates_normalized_entries() {
            let current_dir = PathBuf::from(r"D:\Scoop\apps\shill\current");
            let current_tools = current_dir.join("tools");
            let stale_dir = PathBuf::from(r"D:\Scoop\apps\shill\0.8.2");
            let stale_tools = stale_dir.join("tools");
            let dirs = [current_dir.clone(), current_tools.clone()];
            let stale = [stale_dir.clone(), stale_tools.clone()];

            // 1. Neither present -> both prepended.
            let out = build_updated_path(
                OsStr::new(r"C:\Windows\System32;C:\Tools"),
                &dirs,
                &stale,
                |_| false,
            )
            .unwrap();
            assert_eq!(
                out,
                OsStr::new(
                    r"D:\Scoop\apps\shill\current;D:\Scoop\apps\shill\current\tools;C:\Windows\System32;C:\Tools"
                )
            );

            // 2. Already present (with trailing slash / forward slashes / different case) -> no-op.
            assert_eq!(
                build_updated_path(
                    OsStr::new(
                        r"d:/scoop/apps/shill/current/;D:\Scoop\apps\shill\current\tools\;C:\Windows\System32"
                    ),
                    &dirs,
                    &stale,
                    |_| false,
                ),
                None
            );

            // 3. `current` already present ahead of any bash.exe -> only `current\tools` prepended.
            let out = build_updated_path(
                OsStr::new(r"C:\CUDA\bin;D:\Scoop\apps\shill\current\;C:\Windows\System32"),
                &dirs,
                &stale,
                |p| {
                    p.to_string_lossy()
                        .eq_ignore_ascii_case(r"C:\Windows\System32")
                },
            )
            .unwrap();
            assert_eq!(
                out,
                OsStr::new(
                    r"D:\Scoop\apps\shill\current\tools;C:\CUDA\bin;D:\Scoop\apps\shill\current\;C:\Windows\System32"
                )
            );

            // 4. `current` present AFTER a competing bash.exe -> hoisted to front without duplicate.
            let out = build_updated_path(
                OsStr::new(r"C:\Windows\System32;D:\Scoop\apps\shill\current;C:\Tools"),
                &dirs,
                &stale,
                |p| {
                    p.to_string_lossy()
                        .eq_ignore_ascii_case(r"C:\Windows\System32")
                },
            )
            .unwrap();
            assert_eq!(
                out,
                OsStr::new(
                    r"D:\Scoop\apps\shill\current;D:\Scoop\apps\shill\current\tools;C:\Windows\System32;C:\Tools"
                )
            );

            // 5. Inherited versioned `0.8.2` entries are replaced by unversioned `current`.
            let out = build_updated_path(
                OsStr::new(
                    r"D:\Scoop\apps\shill\0.8.2;D:\Scoop\apps\shill\0.8.2\tools;C:\Windows\System32"
                ),
                &dirs,
                &stale,
                |_| false,
            )
            .unwrap();
            assert_eq!(
                out,
                OsStr::new(
                    r"D:\Scoop\apps\shill\current;D:\Scoop\apps\shill\current\tools;C:\Windows\System32"
                )
            );

            // 6. Empty PATH produces no trailing semicolon.
            let out = build_updated_path(OsStr::new(""), &dirs, &stale, |_| false).unwrap();
            assert_eq!(
                out,
                OsStr::new(r"D:\Scoop\apps\shill\current;D:\Scoop\apps\shill\current\tools")
            );
        }
    }
}

/// Agent-friendly defaults for the tools agents run (vetted against each
/// tool's docs): UTF-8 Python output through pipes, English and quiet .NET/MSBuild, no
/// prompts or pagers from git/npm/pip, telemetry off. Set only where the user hasn't set
/// the variable; `SHILL_NO_ENV_DEFAULTS=1` turns this off. All visible with `env`.
#[cfg(windows)]
mod env_defaults {
    const DEFAULTS: &[(&str, &str)] = &[
        // Python on Windows writes cp1252 to a pipe and fails on non-ASCII text.
        ("PYTHONUTF8", "1"),
        ("PYTHONIOENCODING", "utf-8"),
        ("PYTHONUNBUFFERED", "1"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("PIP_NO_INPUT", "1"),
        ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"),
        ("DOTNET_NOLOGO", "1"),
        ("DOTNET_CLI_UI_LANGUAGE", "en-US"),
        ("VSLANG", "1033"),
        // Lingering MSBuild nodes hold file locks.
        ("MSBUILDDISABLENODEREUSE", "1"),
        ("MSBUILDTERMINALLOGGER", "off"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GCM_INTERACTIVE", "never"),
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        ("NO_UPDATE_NOTIFIER", "1"),
        ("npm_config_update_notifier", "false"),
        ("npm_config_fund", "false"),
        ("POWERSHELL_TELEMETRY_OPTOUT", "1"),
        ("POWERSHELL_UPDATECHECK", "Off"),
    ];

    /// Forced color in captured output is noise; Python 3.13+ even reads FORCE_COLOR=0 as
    /// "on". (`CI` is deliberately never touched: it changes pnpm/yarn installs.)
    const REMOVE: &[&str] = &["FORCE_COLOR", "CLICOLOR_FORCE"];

    /// git prints non-ASCII paths as octal escapes (`"\344\270\255.txt"`) unless
    /// `core.quotepath` is off. Set through `GIT_CONFIG_COUNT` (which outranks config files),
    /// so only when the user passes no config that way and their global config doesn't
    /// mention quotepath.
    fn git_quotepath_off() {
        let set = |name: &str| std::env::var_os(name).is_some();
        if set("GIT_CONFIG_COUNT") || set("GIT_CONFIG_PARAMETERS") {
            return;
        }
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        let globals = [
            std::env::var_os("GIT_CONFIG_GLOBAL").map(std::path::PathBuf::from),
            home.as_ref()
                .map(|h| std::path::Path::new(h).join(".gitconfig")),
            std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    home.as_ref()
                        .map(|h| std::path::Path::new(h).join(".config"))
                })
                .map(|d| d.join("git").join("config")),
        ];
        let mentioned = globals.iter().flatten().any(|f| {
            std::fs::read_to_string(f).is_ok_and(|t| t.to_ascii_lowercase().contains("quotepath"))
        });
        if mentioned {
            return;
        }
        for (name, value) in [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.quotepath"),
            ("GIT_CONFIG_VALUE_0", "false"),
        ] {
            // SAFETY: called first thing in `main`, before the shell starts any threads.
            unsafe { std::env::set_var(name, value) };
        }
    }

    /// Windows' messages (behind every "No such file" or "Access denied" that shill and its
    /// built-in tools print) come in the user's UI language, while the programs agents run
    /// (git, the GNU tools, Python, .NET with the defaults above) speak English, and a mix
    /// of the two in one transcript is harder to read. So shill's own process prefers
    /// English, unless LC_ALL, LC_MESSAGES or LANG names another language. (Not inherited:
    /// programs shill starts keep the user's language.)
    pub(crate) fn english_messages() {
        let wanted = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
        if let Some(locale) = wanted
            && !(locale == "C"
                || locale == "POSIX"
                || locale.starts_with("C.")
                || locale.starts_with("en"))
        {
            return;
        }
        use windows_sys::Win32::Globalization::{
            MUI_LANGUAGE_NAME, SetProcessPreferredUILanguages, SetThreadUILanguage,
        };
        let languages: Vec<u16> = "en-US\0\0".encode_utf16().collect();
        let mut count = 0u32;
        // SAFETY: a double-NUL-terminated list of one language name.
        unsafe {
            SetProcessPreferredUILanguages(MUI_LANGUAGE_NAME, languages.as_ptr(), &raw mut count)
        };
        // SAFETY: plain Win32 call; 0x0409 is en-US.
        unsafe { SetThreadUILanguage(0x0409) };
    }

    /// git starts an editor when it wants a message (`git commit` without `-m`, `git merge`
    /// with a conflict resolved), and an editor with no one at a terminal waits until the
    /// harness's timeout. When shill has no terminal and nothing names an editor for git,
    /// git's editor is shill's [`NO_EDITOR_ARG`] helper: it says why and leaves the message
    /// as it is, so `git commit` stops with git's own "empty commit message" and
    /// `git commit --amend` or `git rebase --continue` keep theirs.
    fn no_editor_for_git() {
        use std::io::IsTerminal as _;
        if std::env::var_os("GIT_EDITOR").is_some() || std::io::stdin().is_terminal() {
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let exe = exe
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            // SAFETY: as in `apply`.
            unsafe { std::env::set_var("GIT_EDITOR", format!("'{exe}' {}", super::NO_EDITOR_ARG)) };
        }
    }

    pub(crate) fn apply() {
        if super::util::env_flag("NO_ENV_DEFAULTS") {
            return;
        }
        english_messages();
        for (name, value) in DEFAULTS {
            if std::env::var_os(name).is_none() {
                // SAFETY: called first thing in `main`, before the shell starts any threads.
                unsafe { std::env::set_var(name, value) };
            }
        }
        no_editor_for_git();
        for name in REMOVE {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
        }
        git_quotepath_off();
        // ripgrep's config shipped beside it (scripts/package-windows.ps1): `/` separators.
        if std::env::var_os("RIPGREP_CONFIG_PATH").is_none()
            && let Some(dir) = super::util::env_var_os("TOOLS_DIR")
        {
            let rc = std::path::Path::new(&dir).join("ripgreprc");
            if rc.is_file() {
                // SAFETY: called first thing in `main`, before the shell starts any threads.
                unsafe { std::env::set_var("RIPGREP_CONFIG_PATH", rc) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_line_is_valid_json() {
        let line = format_trace_line(
            42,
            r#"C:\work\dir "quoted""#,
            &["bash".into(), "-c".into(), "echo 'a\nb'\t".into()],
        );
        assert!(line.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["pid"], 42);
        assert_eq!(parsed["cwd"], r#"C:\work\dir "quoted""#);
        assert_eq!(parsed["argv"][2], "echo 'a\nb'\t");
    }
}
