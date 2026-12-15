//! sill: the state an MCP session carries from one command to the next.
//!
//! sill's MCP server runs each command in a fresh shell. When asked to ([`save_on_exit`]),
//! the shell records, as it ends, where it is and what the next command should start with:
//! `BASE.cwd` (the working directory), `BASE.env` (the exported environment,
//! `NAME=value` entries separated by NUL) and `BASE.state.sh` (functions, aliases and
//! options, as `declare -f`, `alias -p`, `shopt -p` and `set +o` print them). It runs
//! after the script and its EXIT trap, in the shell itself, so a script's own
//! `trap ... EXIT` can't replace it (as it did a trap the server set).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static BASE: OnceLock<PathBuf> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Asks the shell to save its state under `base` when it ends.
pub fn save_on_exit(base: PathBuf) {
    let _ = BASE.set(base);
}

fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

// shill: atomic temp-file write using PID + monotonic sequence counter.
fn atomic_write(path: &Path, data: &[u8]) {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = with_suffix(path, &format!(".{}.{seq}.tmp", std::process::id()));
    if std::fs::write(&tmp, data).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// shill: single-quote helper for shell state serialization.
fn single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// shill: serializes shell functions, aliases, and only non-default `shopt` / `set -o`
/// options directly from Rust state, avoiding the exit-time PEG parse + 4-builtin eval
/// and producing an empty string when nothing was customized.
pub fn serialize_state<SE: brush_core::ShellExtensions>(
    shell: &brush_core::Shell<SE>,
    baseline: &brush_core::options::RuntimeOptions,
) -> String {
    let mut out = String::new();

    for (name, reg) in shell.funcs().iter() {
        let _ = writeln!(out, "{}", reg.definition());
        if reg.is_exported() {
            let _ = writeln!(out, "export -f -- {}", single_quote(name));
        }
    }

    for (name, val) in shell.aliases() {
        let _ = writeln!(
            out,
            "alias -- {}={}",
            single_quote(name),
            single_quote(val)
        );
    }

    let opts = shell.options();
    for opt in brush_core::namedoptions::options(brush_core::namedoptions::ShellOptionKind::Shopt)
        .iter()
    {
        if opt.name == "expand_aliases" {
            continue;
        }
        let cur = opt.definition.get(opts);
        if cur != opt.definition.get(baseline) {
            let flag = if cur { "-s" } else { "-u" };
            let _ = writeln!(out, "shopt {flag} {}", opt.name);
        }
    }

    for opt in brush_core::namedoptions::options(brush_core::namedoptions::ShellOptionKind::SetO)
        .iter()
    {
        // `errexit` is intentionally reset before every MCP call; don't restore it.
        if opt.name == "errexit" {
            continue;
        }
        let cur = opt.definition.get(opts);
        if cur != opt.definition.get(baseline) {
            let flag = if cur { "-o" } else { "+o" };
            let _ = writeln!(out, "set {flag} {}", opt.name);
        }
    }

    out
}

/// Saves the state, if asked to. Failures are silent: the next command then starts where
/// this one did.
pub(crate) async fn save_if_asked(shell: &mut brush_core::Shell<impl brush_core::ShellExtensions>) {
    let Some(base) = BASE.get() else {
        return;
    };
    atomic_write(
        &with_suffix(base, ".cwd"),
        shell.working_dir().to_string_lossy().as_bytes(),
    );
    let mut env = Vec::new();
    for (name, value) in shell.exported_environment() {
        env.extend_from_slice(name.as_bytes());
        env.push(b'=');
        env.extend_from_slice(value.as_bytes());
        env.push(0);
    }
    atomic_write(&with_suffix(base, ".env"), &env);

    // shill: serialize functions, aliases, and changed options directly in Rust.
    // Match `Shell::new` initialized options (which enables `extended_globbing`).
    let mut baseline = brush_core::options::RuntimeOptions::defaults_from(
        &brush_core::CreateOptions::<brush_core::extensions::DefaultShellExtensions>::default(),
    );
    baseline.extended_globbing = true;
    let state = serialize_state(shell, &baseline);
    atomic_write(&with_suffix(base, ".state.sh"), state.as_bytes());
}
