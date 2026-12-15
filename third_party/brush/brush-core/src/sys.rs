//! Platform abstraction facilities

#![allow(unused)]

#[cfg(unix)]
pub(crate) mod unix;
#[cfg(unix)]
pub(crate) use unix as platform;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows as platform;

#[cfg(target_family = "wasm")]
pub(crate) mod wasm;
#[cfg(target_family = "wasm")]
pub(crate) use wasm as platform;

#[cfg(not(unix))]
pub(crate) mod stubs;

#[cfg(any(unix, windows))]
pub(crate) mod hostname;
#[cfg(any(unix, windows))]
pub(crate) mod os_pipes;
#[cfg(any(unix, windows))]
pub mod tokio_process;
#[cfg(any(unix, windows))]
pub(crate) mod tokio_tasks;

pub mod fs;
/// sill: process lifetimes through Job Objects on Windows.
pub mod job;
/// sill: package.json scripts run in sill unless a script shell is configured.
pub(crate) mod script_shell;
/// sill: `#!` scripts on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod shebang;

pub use platform::async_pipe;
#[cfg(any(unix, windows))]
pub(crate) use platform::commands;
pub(crate) use platform::env;
pub use platform::fd;
pub use platform::input;
pub(crate) use platform::network;
pub(crate) use platform::pipes;
#[cfg(windows)]
pub(crate) use platform::psub;
pub use platform::poll;
pub use platform::process;
pub use platform::resource;
pub use platform::signal;
pub(crate) use platform::tasks;
pub use platform::terminal;
pub(crate) use platform::users;

pub use platform::PlatformError;

/// shill: cancels any process-substitution listeners that were never opened by a command
/// (prevents thread/handle leaks across commands in persistent MCP workers).
pub fn cancel_unconnected_psubs() {
    #[cfg(windows)]
    psub::cancel_unconnected_pipes();
}

/// shill: tracks in-process `>(cmd)` output process-substitution tasks so top-level shell
/// exit and MCP worker command completion do not terminate `>(cat)` before it flushes stdout.
static WRITE_PSUBS: std::sync::LazyLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
    std::sync::LazyLock::new(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()));

pub(crate) struct WritePsubGuard;

impl Drop for WritePsubGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*WRITE_PSUBS;
        let mut count = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_sub(1);
        if *count == 0 {
            cv.notify_all();
        }
    }
}

pub(crate) fn enter_write_psub() -> WritePsubGuard {
    let (lock, _) = &*WRITE_PSUBS;
    let mut count = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *count += 1;
    WritePsubGuard
}

/// shill: waits up to `timeout` for in-process `>(cmd)` output process-substitution tasks
/// to finish flushing output before the shell exits or closes command redirections.
pub fn wait_for_write_psubs(timeout: std::time::Duration) {
    let (lock, cv) = &*WRITE_PSUBS;
    let deadline = std::time::Instant::now() + timeout;
    let mut count = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while *count > 0 {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let (guard, res) = cv
            .wait_timeout(count, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        count = guard;
        if res.timed_out() {
            break;
        }
    }
}

/// shill: normalizes an exported environment list into the shell's internal form
/// (e.g., POSIX-style `PATH`, slashed `HOME`/`TMPDIR` on Windows).
pub fn normalize_exported_env(vars: Vec<(String, String)>) -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        windows::env::collect_host_env_vars(vars).collect()
    }
    #[cfg(not(windows))]
    {
        vars
    }
}
