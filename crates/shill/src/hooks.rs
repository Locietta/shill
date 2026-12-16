//! Event spool and native Antigravity (`hooks.json`) hook handlers for `shill`.
//!
//! Each `shill --mcp` instance maintains an atomic JSON snapshot under
//! `%TEMP%/shill-mcp/events/server-<pid>.json` (or `$SHILL_EVENTS_DIR`) with:
//! - currently running background jobs (`active`)
//! - completed jobs awaiting notification (`completed`)
//!
//! Native CLI subcommands (`shill --hook pre-invocation`, `shill --hook stop`)
//! run before console/shell initialization in < 2 ms and consume the spool so
//! Antigravity can inject completed background job notifications with zero
//! polling and zero KV-cache churn on idle turns.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::util::{display_path, env_var_os, lock_unpoisoned, long_temp_dir, normalize_path};

pub(crate) const HOOK_ARG: &str = "--hook";
const DEFAULT_STOP_WAIT_SECS: u64 = 240;
const MAX_COMPLETED_KEPT: usize = 64;
const MAX_CURSOR_IDS: usize = 256;
const CURSOR_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const UNREADABLE_PID_MAX_AGE_SECS: u64 = 24 * 60 * 60;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActiveJobRecord {
    #[serde(default)]
    pub session: Option<String>,
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub is_daemon: bool,
    pub started_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct CompletedJobInput {
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub is_daemon: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompletedJobRecord {
    #[serde(default)]
    pub session: Option<String>,
    pub event_id: String,
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub is_daemon: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_tail: String,
    pub finished_unix_ms: u64,
    pub acked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerSnapshot {
    #[serde(default)]
    owner: Option<String>,
    server_pid: u32,
    #[serde(default)]
    server_started_100ns: Option<u64>,
    cwd: String,
    active: Vec<ActiveJobRecord>,
    completed: Vec<CompletedJobRecord>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CursorFile {
    delivered: Vec<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookInput {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    root_conversation_id: String,
    #[serde(default)]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    termination_reason: String,
    #[serde(default)]
    fully_idle: Option<bool>,
    #[serde(default)]
    continuation_active: bool,
}

impl HookInput {
    fn is_subagent(&self) -> bool {
        !self.root_conversation_id.is_empty()
            && !self.conversation_id.is_empty()
            && self.root_conversation_id != self.conversation_id
    }
}

fn hook_owner() -> Option<String> {
    crate::util::env_var("SESSION_ID").or_else(|| {
        std::env::var("T3CODE_THREAD_ID")
            .ok()
            .filter(|id| !id.is_empty())
    })
}

pub(crate) fn events_dir() -> PathBuf {
    if let Some(dir) = env_var_os("EVENTS_DIR") {
        return PathBuf::from(dir);
    }
    long_temp_dir().join("shill-mcp").join("events")
}

pub(crate) fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn is_root_path(p: &str) -> bool {
    if p == "/" {
        return true;
    }
    let b = p.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn path_matches_cached(
    job_cwd: &str,
    normalized_targets: &[String],
    norm_cache: &mut HashMap<String, String>,
) -> bool {
    if normalized_targets.is_empty() {
        return true;
    }
    if job_cwd.trim().is_empty() {
        return true;
    }
    let jc = norm_cache
        .entry(job_cwd.to_owned())
        .or_insert_with(|| normalize_path(Path::new(job_cwd)));
    if jc.is_empty() {
        return true;
    }
    let jc = jc.as_str();
    normalized_targets.iter().any(|tc| {
        if tc.is_empty() {
            return false;
        }
        jc == *tc
            || (!is_root_path(tc) && jc.starts_with(&format!("{tc}/")))
            || (!is_root_path(jc) && tc.starts_with(&format!("{jc}/")))
    })
}

#[cfg(test)]
fn path_matches(job_cwd: &str, normalized_targets: &[String]) -> bool {
    let mut cache = HashMap::new();
    path_matches_cached(job_cwd, normalized_targets, &mut cache)
}

fn fnv1a_hex(s: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(windows)]
unsafe fn process_start_100ns(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: caller provides a valid process handle; output pointers are valid stack locals.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut created,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(windows)]
fn current_process_start_100ns() -> Option<u64> {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle that does not need to be closed.
    unsafe { process_start_100ns(GetCurrentProcess()) }
}

#[cfg(not(windows))]
const fn current_process_start_100ns() -> Option<u64> {
    None
}

#[cfg(windows)]
fn pid_alive_with_start(pid: u32, expected_start: Option<u64>, allow_access_denied: bool) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: plain Win32 query handle opened and closed immediately.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            // An elevated/protected process refuses OpenProcess with ERROR_ACCESS_DENIED;
            // treat as alive only while the spool file is still fresh to prevent permanent
            // zombie spools if a protected process later reuses an old PID.
            return allow_access_denied && GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code: u32 = 0;
        let alive = GetExitCodeProcess(h, &raw mut code) != 0 && code == STILL_ACTIVE;
        let start_matches = if alive {
            match expected_start {
                Some(expected) => process_start_100ns(h).is_none_or(|actual| actual == expected),
                None => true,
            }
        } else {
            false
        };
        CloseHandle(h);
        alive && start_matches
    }
}

#[cfg(windows)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    pid_alive_with_start(pid, None, true)
}

#[cfg(not(windows))]
fn pid_alive_with_start(
    pid: u32,
    _expected_start: Option<u64>,
    _allow_access_denied: bool,
) -> bool {
    pid_alive(pid)
}

#[cfg(not(windows))]
pub(crate) fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if Path::new("/proc").is_dir() {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    // Retry rename briefly if a concurrent hook reader holds a transient sharing lock on Windows;
    // never fall back to a non-atomic truncating write that exposes partial JSON.
    for attempt in 0..8 {
        if std::fs::rename(&tmp, path).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1 << attempt.min(3)));
    }
    let _ = std::fs::remove_file(&tmp);
}

struct SpoolState {
    dirty: bool,
    closed: bool,
    snapshot: ServerSnapshot,
    /// Job IDs already acknowledged or killed (prevents out-of-order `record_completed` from
    /// republishing an unacknowledged event after a concurrent `bash_wait`/`bash_output`/`bash_kill`).
    acked_ids: HashSet<u32>,
}

/// Per-server spool writer owned by `mcp::Server`.
pub(crate) struct Spool {
    path: PathBuf,
    state: Mutex<SpoolState>,
    writer: Mutex<()>,
}

impl Spool {
    pub(crate) fn new(dir: &Path, cwd: &Path) -> Self {
        let pid = std::process::id();
        let path = dir.join(format!("server-{pid}.json"));
        let snap = ServerSnapshot {
            owner: hook_owner(),
            server_pid: pid,
            server_started_100ns: current_process_start_100ns(),
            cwd: display_path(cwd),
            active: Vec::new(),
            completed: Vec::new(),
        };
        let spool = Self {
            path,
            writer: Mutex::new(()),
            state: Mutex::new(SpoolState {
                dirty: false,
                closed: false,
                snapshot: snap,
                acked_ids: HashSet::new(),
            }),
        };
        spool.flush();
        spool
    }

    pub(crate) fn set_cwd(&self, cwd: &Path) {
        let formatted = display_path(cwd);
        let mut guard = lock_unpoisoned(&self.state);
        if guard.snapshot.cwd == formatted {
            return;
        }
        guard.snapshot.cwd = formatted;
        self.publish(guard);
    }

    pub(crate) fn record_started(&self, record: ActiveJobRecord) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.acked_ids.remove(&record.id);
        guard.snapshot.active.retain(|j| j.id != record.id);
        guard.snapshot.active.push(record);
        self.publish(guard);
    }

    pub(crate) fn record_completed(&self, input: CompletedJobInput) {
        let mut guard = lock_unpoisoned(&self.state);
        let session = guard
            .snapshot
            .active
            .iter()
            .find(|job| job.id == input.id)
            .and_then(|job| job.session.clone());
        guard.snapshot.active.retain(|j| j.id != input.id);
        let finished_unix_ms = unix_ms_now();
        let event_id = format!(
            "{}-{}-{finished_unix_ms}",
            guard.snapshot.server_pid, input.id
        );
        let already_acked = guard.acked_ids.contains(&input.id);
        guard.snapshot.completed.push(CompletedJobRecord {
            session,
            event_id,
            id: input.id,
            command: input.command,
            cwd: input.cwd,
            is_daemon: input.is_daemon,
            exit_code: input.exit_code,
            duration_ms: input.duration_ms,
            output_tail: input.output_tail,
            finished_unix_ms,
            acked: already_acked,
        });
        if guard.snapshot.completed.len() > MAX_COMPLETED_KEPT {
            let drain = guard.snapshot.completed.len() - MAX_COMPLETED_KEPT;
            guard.snapshot.completed.drain(..drain);
        }
        if guard.acked_ids.len() > 512 {
            let keep: HashSet<u32> = guard
                .snapshot
                .active
                .iter()
                .map(|j| j.id)
                .chain(guard.snapshot.completed.iter().map(|c| c.id))
                .collect();
            guard.acked_ids.retain(|id| keep.contains(id));
        }
        self.publish(guard);
    }

    pub(crate) fn release_jobs(&self, ids: &HashSet<u32>) {
        if ids.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.state);
        guard.acked_ids.retain(|id| !ids.contains(id));
        guard.snapshot.active.retain(|j| !ids.contains(&j.id));
        guard.snapshot.completed.retain(|j| !ids.contains(&j.id));
        self.publish(guard);
    }

    pub(crate) fn record_killed(&self, id: u32) {
        let mut guard = lock_unpoisoned(&self.state);
        guard.acked_ids.insert(id);
        guard.snapshot.active.retain(|j| j.id != id);
        for item in &mut guard.snapshot.completed {
            if item.id == id {
                item.acked = true;
            }
        }
        self.publish(guard);
    }

    pub(crate) fn ack_job(&self, id: u32) {
        self.ack_jobs(&[id]);
    }

    pub(crate) fn ack_jobs(&self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = lock_unpoisoned(&self.state);
        for &id in ids {
            guard.acked_ids.insert(id);
        }
        let mut changed = false;
        for item in &mut guard.snapshot.completed {
            if ids.contains(&item.id) && !item.acked {
                item.acked = true;
                changed = true;
            }
        }
        if changed {
            self.publish(guard);
        }
    }

    pub(crate) fn cleanup(&self) {
        let _writer = lock_unpoisoned(&self.writer);
        lock_unpoisoned(&self.state).closed = true;
        let _ = std::fs::remove_file(&self.path);
    }

    fn flush(&self) {
        self.publish(lock_unpoisoned(&self.state));
    }

    // Keep publication ordered and visible before returning to the caller. A writer
    // waiting behind a slow rename picks up all updates accumulated in the meantime.
    fn publish(&self, mut guard: std::sync::MutexGuard<'_, SpoolState>) {
        guard.dirty = true;
        drop(guard);
        // The MCP server uses a multithread runtime. Hand off other runnable tasks
        // while doing synchronous file I/O. Hook tests also call this outside Tokio.
        tokio::task::block_in_place(|| {
            let _writer = lock_unpoisoned(&self.writer);
            let snapshot = {
                let mut guard = lock_unpoisoned(&self.state);
                if guard.closed || !guard.dirty {
                    return;
                }
                guard.dirty = false;
                guard.snapshot.clone()
            };
            atomic_write_json(&self.path, &snapshot);
        });
    }
}

fn load_cursor(dir: &Path, conv_id: &str) -> (PathBuf, CursorFile) {
    let key = if conv_id.is_empty() {
        "default"
    } else {
        conv_id
    };
    let path = dir.join(format!("cursor-{}.json", fnv1a_hex(key)));
    let cursor = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    (path, cursor)
}

fn save_cursor(path: &Path, cursor: &mut CursorFile) {
    if cursor.delivered.len() > MAX_CURSOR_IDS {
        let drain = cursor.delivered.len() - MAX_CURSOR_IDS;
        cursor.delivered.drain(..drain);
    }
    atomic_write_json(path, cursor);
}

fn prune_stale_cursor(path: &Path, now: SystemTime, ttl: Duration) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let Ok(modified) = meta.modified() else {
        return;
    };
    if now.duration_since(modified).is_ok_and(|age| age > ttl) {
        let _ = std::fs::remove_file(path);
    }
}

fn is_spool_file_fresh(path: &Path, now: SystemTime, max_age: Duration) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    !now.duration_since(modified).is_ok_and(|age| age > max_age)
}

fn session_matches(record_session: Option<&str>, conv_id: &str, is_subagent: bool) -> bool {
    match record_session {
        Some(name) => name == conv_id,
        // Subagents only observe jobs explicitly tagged with their own session so they
        // never stall on or consume the parent conversation's untracked (`session: None`) jobs.
        None => !is_subagent,
    }
}

fn collect_live_state(
    dir: &Path,
    conv_id: &str,
    is_subagent: bool,
    normalized_targets: &[String],
    delivered: &HashSet<String>,
    prune_cursors: bool,
    norm_cache: &mut HashMap<String, String>,
) -> (Vec<ActiveJobRecord>, Vec<CompletedJobRecord>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let owner = hook_owner();
    let now = SystemTime::now();
    let cursor_ttl = Duration::from_secs(CURSOR_TTL_SECS);
    let mut active = Vec::new();
    let mut completed = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("cursor-")
            && Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            if prune_cursors {
                prune_stale_cursor(&path, now, cursor_ttl);
            }
            continue;
        }
        if !name.starts_with("server-")
            || !Path::new(name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(snap) = serde_json::from_slice::<ServerSnapshot>(&bytes) else {
            continue;
        };
        let fresh_file =
            is_spool_file_fresh(&path, now, Duration::from_secs(UNREADABLE_PID_MAX_AGE_SECS));
        if !pid_alive_with_start(snap.server_pid, snap.server_started_100ns, fresh_file) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        // Legacy servers with no owner keep workspace matching. Never claim a
        // different thread's jobs merely because its workspace overlaps ours.
        if let Some(server_owner) = snap.owner.as_deref()
            && server_owner != owner.as_deref().unwrap_or(conv_id)
        {
            continue;
        }
        for job in snap.active {
            if !session_matches(job.session.as_deref(), conv_id, is_subagent) {
                continue;
            }
            let cwd = if job.cwd.is_empty() {
                &snap.cwd
            } else {
                &job.cwd
            };
            if !job.is_daemon && path_matches_cached(cwd, normalized_targets, norm_cache) {
                active.push(job);
            }
        }
        for ev in snap.completed {
            if !session_matches(ev.session.as_deref(), conv_id, is_subagent) {
                continue;
            }
            let cwd = if ev.cwd.is_empty() {
                &snap.cwd
            } else {
                &ev.cwd
            };
            if !ev.acked
                && !delivered.contains(&ev.event_id)
                && path_matches_cached(cwd, normalized_targets, norm_cache)
            {
                completed.push(ev);
            }
        }
    }
    completed.sort_by_key(|e| e.finished_unix_ms);
    (active, completed)
}

fn format_completed_notice(events: &[CompletedJobRecord]) -> String {
    let mut out = String::from("[shill] Background job(s) finished:\n");
    for ev in events {
        let cmd: String = ev.command.chars().take(100).collect();
        let exit_str = ev.exit_code.map_or_else(|| "?".into(), |c| c.to_string());
        let secs = ev.duration_ms as f64 / 1000.0;
        let _ = writeln!(
            out,
            "- job {} (exit {}, {secs:.1}s): `{cmd}`",
            ev.id, exit_str
        );
        if !ev.output_tail.trim().is_empty() {
            out.push_str("  output tail:\n");
            for line in ev.output_tail.lines().take(20) {
                out.push_str("    ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out.trim_end().to_owned()
}

fn normalized_target_paths(input: &HookInput) -> Vec<String> {
    let mut raw: Vec<&str> = input
        .workspace_paths
        .iter()
        .map(String::as_str)
        .filter(|p| !p.trim().is_empty())
        .collect();
    if raw.is_empty() && !input.cwd.trim().is_empty() {
        raw.push(input.cwd.as_str());
    }
    raw.into_iter()
        .map(|p| normalize_path(Path::new(p)))
        .filter(|p| !p.is_empty())
        .collect()
}

fn poll_and_deliver(
    dir: &Path,
    conv_id: &str,
    is_subagent: bool,
    normalized_targets: &[String],
    prune_cursors: bool,
    norm_cache: &mut HashMap<String, String>,
) -> (Vec<ActiveJobRecord>, Option<String>) {
    let (cursor_path, mut cursor) = load_cursor(dir, conv_id);
    let delivered: HashSet<String> = cursor.delivered.iter().cloned().collect();
    let (active, completed) = collect_live_state(
        dir,
        conv_id,
        is_subagent,
        normalized_targets,
        &delivered,
        prune_cursors,
        norm_cache,
    );
    if completed.is_empty() {
        return (active, None);
    }
    for ev in &completed {
        cursor.delivered.push(ev.event_id.clone());
    }
    save_cursor(&cursor_path, &mut cursor);
    (active, Some(format_completed_notice(&completed)))
}

fn handle_pre_invocation(dir: &Path, input: &HookInput) -> serde_json::Value {
    let targets = normalized_target_paths(input);
    let mut norm_cache = HashMap::new();
    let (_active, Some(msg)) = poll_and_deliver(
        dir,
        &input.conversation_id,
        input.is_subagent(),
        &targets,
        true,
        &mut norm_cache,
    ) else {
        return serde_json::json!({});
    };
    serde_json::json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

#[cfg(windows)]
struct DirChangeWatcher(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl DirChangeWatcher {
    fn open(dir: &Path) -> Option<Self> {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            FindFirstChangeNotificationW,
        };
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: valid NUL-terminated path; returned handle checked against INVALID_HANDLE_VALUE.
        let h = unsafe {
            FindFirstChangeNotificationW(
                wide.as_ptr(),
                0,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            None
        } else {
            Some(Self(h))
        }
    }

    fn wait(&self, max_wait: Duration) {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::Storage::FileSystem::FindNextChangeNotification;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let ms = u32::try_from(max_wait.as_millis().min(2000))
            .unwrap_or(2000)
            .max(1);
        // SAFETY: valid change-notification handle.
        let res = unsafe { WaitForSingleObject(self.0, ms) };
        if res == WAIT_OBJECT_0 {
            // SAFETY: valid change-notification handle.
            let rearmed = unsafe { FindNextChangeNotification(self.0) != 0 };
            if !rearmed {
                std::thread::sleep(Duration::from_millis(150).min(max_wait));
            }
        } else if res != WAIT_TIMEOUT {
            // Avoid tight-spinning if WaitForSingleObject fails.
            std::thread::sleep(Duration::from_millis(150).min(max_wait));
        }
    }
}

#[cfg(windows)]
impl Drop for DirChangeWatcher {
    fn drop(&mut self) {
        use windows_sys::Win32::Storage::FileSystem::FindCloseChangeNotification;
        // SAFETY: handle owned by this watcher.
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

fn handle_stop(dir: &Path, input: &HookInput, wait_secs: u64) -> serde_json::Value {
    if !input.termination_reason.is_empty() && input.termination_reason != "NO_TOOL_CALL" {
        return serde_json::json!({});
    }
    // When Antigravity still has native background tasks (e.g. `bash_wait` or subagents)
    // running, yield immediately rather than blocking synchronously and racing with them.
    if input.fully_idle == Some(false) {
        return serde_json::json!({});
    }
    // `continuation_active` does not need to suppress waiting when `fully_idle` is `None` or
    // `Some(true)`: `poll_and_deliver` only returns `continue` for genuinely new event IDs not
    // yet in the cursor, so an idle continuation turn returns `{}` immediately and cannot
    // infinite-loop on unchanged/empty state, while still catching remaining active jobs.
    let _ = input.continuation_active;
    let is_subagent = input.is_subagent();
    let targets = normalized_target_paths(input);
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let mut norm_cache = HashMap::new();
    let mut first = true;
    #[cfg(windows)]
    let watcher = DirChangeWatcher::open(dir);

    loop {
        let (active, notice) = poll_and_deliver(
            dir,
            &input.conversation_id,
            is_subagent,
            &targets,
            first,
            &mut norm_cache,
        );
        first = false;
        if let Some(reason) = notice {
            return serde_json::json!({
                "decision": "continue",
                "reason": reason
            });
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return serde_json::json!({});
        };
        if active.is_empty() {
            return serde_json::json!({});
        }
        #[cfg(windows)]
        if let Some(ref w) = watcher {
            w.wait(remaining);
            continue;
        }
        std::thread::sleep(Duration::from_millis(150).min(remaining));
    }
}

/// Entry point for `shill --hook <pre-invocation|stop> [--wait-secs N]`.
pub(crate) fn run_cli(args: &[String]) -> ! {
    let mut mode = String::new();
    let mut wait_secs = DEFAULT_STOP_WAIT_SECS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wait-secs" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<u64>() {
                    wait_secs = v;
                }
                i += 2;
            }
            arg if mode.is_empty() && !arg.starts_with('-') => {
                arg.clone_into(&mut mode);
                i += 1;
            }
            _ => i += 1,
        }
    }

    let mut stdin_buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    let input: HookInput = serde_json::from_str(&stdin_buf).unwrap_or_default();
    let dir = events_dir();
    let out = match mode.as_str() {
        "pre-invocation" => handle_pre_invocation(&dir, &input),
        "stop" => handle_stop(&dir, &input, wait_secs),
        _ => serde_json::json!({}),
    };
    println!("{out}");
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_events_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("shill-hooks-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pre_invocation_is_noop_when_idle_and_delivers_once() {
        let dir = temp_events_dir("pre");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let spool = Spool::new(&dir, &work);
        let input = HookInput {
            conversation_id: "conv-1".into(),
            workspace_paths: vec![display_path(&work)],
            cwd: display_path(&work),
            termination_reason: String::new(),
            ..Default::default()
        };

        // Idle: returns empty object (preserves KV cache).
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));

        spool.record_started(ActiveJobRecord {
            session: None,
            id: 1,
            command: "echo done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));

        spool.record_completed(CompletedJobInput {
            id: 1,
            command: "echo done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            exit_code: Some(0),
            duration_ms: 1200,
            output_tail: "done\n".into(),
        });
        let first = handle_pre_invocation(&dir, &input);
        let injected = first["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(injected.contains("job 1 (exit 0, 1.2s)"), "{injected}");
        assert!(injected.contains("done"), "{injected}");

        // Second invocation delivers nothing (deduped by cursor).
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));
        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_workspace_filters_other_sessions_and_threads() {
        let dir = temp_events_dir("owners");
        let spool = Spool::new(&dir, &dir);
        spool.record_started(ActiveJobRecord {
            session: Some("mine".into()),
            id: 1,
            command: "build".into(),
            cwd: display_path(&dir),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        let collect = |name| {
            collect_live_state(
                &dir,
                name,
                false,
                &[],
                &HashSet::new(),
                false,
                &mut HashMap::new(),
            )
        };
        assert_eq!(collect("mine").0.len(), 1);
        assert!(collect("other").0.is_empty());
        spool.record_completed(CompletedJobInput {
            id: 1,
            command: "build".into(),
            cwd: display_path(&dir),
            is_daemon: false,
            exit_code: Some(0),
            duration_ms: 1,
            output_tail: String::new(),
        });
        assert!(collect("other").1.is_empty());
        assert_eq!(collect("mine").1.len(), 1);
        lock_unpoisoned(&spool.state).snapshot.owner = Some("unrelated-thread".into());
        spool.flush();
        assert!(collect("mine").1.is_empty());
        spool.cleanup();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn acked_job_is_not_renotified() {
        let dir = temp_events_dir("acked");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let spool = Spool::new(&dir, &work);
        spool.record_completed(CompletedJobInput {
            id: 2,
            command: "ls".into(),
            cwd: display_path(&work),
            is_daemon: false,
            exit_code: Some(0),
            duration_ms: 100,
            output_tail: "ok".into(),
        });
        spool.ack_job(2);
        let input = HookInput {
            conversation_id: "conv-2".into(),
            workspace_paths: vec![display_path(&work)],
            ..Default::default()
        };
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));
        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_hook_respects_cancel_and_daemons_and_wakes_on_completion() {
        let dir = temp_events_dir("stop");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let spool = std::sync::Arc::new(Spool::new(&dir, &work));

        // Daemon job does not block stop.
        spool.record_started(ActiveJobRecord {
            session: None,
            id: 1,
            command: "dev-server".into(),
            cwd: display_path(&work),
            is_daemon: true,
            started_unix_ms: unix_ms_now(),
        });
        let input = HookInput {
            conversation_id: "conv-3".into(),
            workspace_paths: vec![display_path(&work)],
            termination_reason: "NO_TOOL_CALL".into(),
            ..Default::default()
        };
        assert_eq!(handle_stop(&dir, &input, 1), serde_json::json!({}));

        // Non-daemon job does not block USER_CANCELED.
        spool.record_started(ActiveJobRecord {
            session: None,
            id: 2,
            command: "build".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        let cancelled = HookInput {
            termination_reason: "USER_CANCELED".into(),
            ..input.clone()
        };
        assert_eq!(handle_stop(&dir, &cancelled, 5), serde_json::json!({}));

        // Completes asynchronously while stop hook waits -> returns continue.
        let spool_bg = std::sync::Arc::clone(&spool);
        let work_str = display_path(&work);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            spool_bg.record_completed(CompletedJobInput {
                id: 2,
                command: "build".into(),
                cwd: work_str,
                is_daemon: false,
                exit_code: Some(0),
                duration_ms: 200,
                output_tail: "built ok".into(),
            });
        });
        let res = handle_stop(&dir, &input, 5);
        handle.join().unwrap();
        assert_eq!(res["decision"], "continue", "{res}");
        assert!(
            res["reason"].as_str().unwrap().contains("built ok"),
            "{res}"
        );

        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_matches_does_not_treat_root_as_wildcard() {
        let targets = vec![normalize_path(Path::new("/fake/workspace/project"))];
        assert!(!path_matches("/", &targets));
        assert!(path_matches("/fake/workspace/project/sub", &targets));
        assert!(path_matches("/fake/workspace", &targets));
        assert!(!path_matches("/fake/workspace/project-other", &targets));

        // Windows drive roots (e.g. C:/ -> "c:") must not match every workspace on that drive.
        assert!(is_root_path("/"));
        assert!(is_root_path("c:"));
        assert!(!is_root_path("c:/work"));
        let win_targets = vec!["c:/work/repo".to_owned()];
        assert!(!path_matches("c:/", &win_targets));
    }

    #[test]
    fn concurrent_atomic_writes_leave_valid_json_and_no_temp_files() {
        let dir = temp_events_dir("concurrent");
        let target = dir.join("cursor-test.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let target = target.clone();
                s.spawn(move || {
                    for j in 0..20 {
                        let cursor = CursorFile {
                            delivered: vec![format!("ev-{i}-{j}")],
                        };
                        atomic_write_json(&target, &cursor);
                    }
                });
            }
        });
        let bytes = std::fs::read(&target).unwrap();
        let parsed: CursorFile = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.delivered.len(), 1);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_cursor_files_are_pruned_while_fresh_ones_stay() {
        let dir = temp_events_dir("prune");
        let stale = dir.join("cursor-old.json");
        std::fs::write(&stale, "{}").unwrap();
        let future = SystemTime::now() + Duration::from_secs(60);
        prune_stale_cursor(&stale, future, Duration::from_secs(10));
        assert!(!stale.exists(), "stale cursor should be removed");

        let fresh = dir.join("cursor-fresh.json");
        std::fs::write(&fresh, "{}").unwrap();
        prune_stale_cursor(&fresh, SystemTime::now(), Duration::from_secs(3600));
        assert!(fresh.exists(), "fresh cursor should stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_backwards_compat_and_pid_reuse_detection() {
        // Legacy snapshots without `server_started_100ns` must still deserialize cleanly.
        let legacy: ServerSnapshot = serde_json::from_str(
            r#"{"server_pid":1234,"cwd":"C:/work","active":[],"completed":[]}"#,
        )
        .unwrap();
        assert_eq!(legacy.server_pid, 1234);
        assert_eq!(legacy.server_started_100ns, None);

        #[cfg(windows)]
        {
            let dir = temp_events_dir("pid-reuse");
            let pid = std::process::id();
            let actual = current_process_start_100ns().expect("current process start time");
            assert!(actual > 0);
            assert!(pid_alive_with_start(pid, Some(actual), true));
            assert!(!pid_alive_with_start(
                pid,
                Some(actual.wrapping_sub(1)),
                true
            ));

            // A spool file claiming our PID with a mismatched creation time is treated as stale
            // and cleaned up during collection.
            let stale_spool = dir.join(format!("server-{pid}.json"));
            let snap = ServerSnapshot {
                owner: hook_owner(),
                server_pid: pid,
                server_started_100ns: Some(actual.wrapping_sub(1)),
                cwd: display_path(&dir),
                active: Vec::new(),
                completed: Vec::new(),
            };
            atomic_write_json(&stale_spool, &snap);
            assert!(stale_spool.exists());

            let mut cache = HashMap::new();
            let _ = collect_live_state(&dir, "", false, &[], &HashSet::new(), false, &mut cache);
            assert!(
                !stale_spool.exists(),
                "stale spool with mismatched process start time should be removed"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn hook_input_deserializes_antigravity_lifecycle_fields() {
        let parsed: HookInput = serde_json::from_str(
            r#"{
                "conversationId": "sub-1",
                "rootConversationId": "root-1",
                "workspacePaths": ["C:/work"],
                "cwd": "C:/work",
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": false,
                "continuationActive": true
            }"#,
        )
        .unwrap();
        assert_eq!(parsed.conversation_id, "sub-1");
        assert_eq!(parsed.root_conversation_id, "root-1");
        assert_eq!(parsed.fully_idle, Some(false));
        assert!(parsed.continuation_active);
        assert!(parsed.is_subagent());

        let legacy: HookInput = serde_json::from_str(r#"{"conversationId": "root-1"}"#).unwrap();
        assert_eq!(legacy.fully_idle, None);
        assert!(!legacy.continuation_active);
        assert!(legacy.root_conversation_id.is_empty());
        assert!(!legacy.is_subagent());
    }

    #[test]
    fn stop_hook_yields_when_not_fully_idle_and_waits_when_fully_idle() {
        let dir = temp_events_dir("fully-idle");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let spool = std::sync::Arc::new(Spool::new(&dir, &work));

        spool.record_started(ActiveJobRecord {
            session: None,
            id: 10,
            command: "cargo build".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });

        let base = HookInput {
            conversation_id: "conv-idle".into(),
            workspace_paths: vec![display_path(&work)],
            termination_reason: "NO_TOOL_CALL".into(),
            ..Default::default()
        };

        // `fullyIdle: false` returns `{}` immediately without waiting for active jobs.
        let not_idle = HookInput {
            fully_idle: Some(false),
            ..base.clone()
        };
        let started = Instant::now();
        assert_eq!(handle_stop(&dir, &not_idle, 10), serde_json::json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "fullyIdle=false should return immediately, took {:?}",
            started.elapsed()
        );

        // `fullyIdle: true` waits and returns `continue` when the active job finishes.
        let spool_bg = std::sync::Arc::clone(&spool);
        let work_str = display_path(&work);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            spool_bg.record_completed(CompletedJobInput {
                id: 10,
                command: "cargo build".into(),
                cwd: work_str,
                is_daemon: false,
                exit_code: Some(0),
                duration_ms: 150,
                output_tail: "finished ok".into(),
            });
        });
        let fully_idle = HookInput {
            fully_idle: Some(true),
            ..base.clone()
        };
        let res = handle_stop(&dir, &fully_idle, 5);
        handle.join().unwrap();
        assert_eq!(res["decision"], "continue", "{res}");
        assert!(
            res["reason"].as_str().unwrap().contains("finished ok"),
            "{res}"
        );

        // Subsequent continuation turn with no active or newly completed jobs returns `{}`.
        let continuation_idle = HookInput {
            fully_idle: Some(true),
            continuation_active: true,
            ..base
        };
        assert_eq!(
            handle_stop(&dir, &continuation_idle, 5),
            serde_json::json!({})
        );

        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subagent_ignores_untracked_jobs_while_top_level_sees_them() {
        let dir = temp_events_dir("subagent");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let spool = Spool::new(&dir, &work);

        // Parent's untracked (`session: None`) active and completed jobs.
        spool.record_started(ActiveJobRecord {
            session: None,
            id: 1,
            command: "parent-active".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        spool.record_started(ActiveJobRecord {
            session: None,
            id: 2,
            command: "parent-done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        spool.record_completed(CompletedJobInput {
            id: 2,
            command: "parent-done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            exit_code: Some(0),
            duration_ms: 50,
            output_tail: "from-parent".into(),
        });

        // Subagent's own session-scoped active and completed jobs.
        spool.record_started(ActiveJobRecord {
            session: Some("sub-1".into()),
            id: 3,
            command: "sub-active".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        spool.record_started(ActiveJobRecord {
            session: Some("sub-1".into()),
            id: 4,
            command: "sub-done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        spool.record_completed(CompletedJobInput {
            id: 4,
            command: "sub-done".into(),
            cwd: display_path(&work),
            is_daemon: false,
            exit_code: Some(0),
            duration_ms: 40,
            output_tail: "from-sub".into(),
        });

        let targets = vec![normalize_path(&work)];
        let sub_input = HookInput {
            conversation_id: "sub-1".into(),
            root_conversation_id: "root-1".into(),
            workspace_paths: vec![display_path(&work)],
            termination_reason: "NO_TOOL_CALL".into(),
            fully_idle: Some(true),
            ..Default::default()
        };
        let root_input = HookInput {
            conversation_id: "root-1".into(),
            root_conversation_id: "root-1".into(),
            workspace_paths: vec![display_path(&work)],
            termination_reason: "NO_TOOL_CALL".into(),
            fully_idle: Some(true),
            ..Default::default()
        };
        assert!(sub_input.is_subagent());
        assert!(!root_input.is_subagent());

        // Subagent sees only `session: Some("sub-1")` active/completed jobs.
        let (sub_active, sub_completed) = collect_live_state(
            &dir,
            &sub_input.conversation_id,
            sub_input.is_subagent(),
            &targets,
            &HashSet::new(),
            false,
            &mut HashMap::new(),
        );
        assert_eq!(sub_active.iter().map(|j| j.id).collect::<Vec<_>>(), vec![3]);
        assert_eq!(
            sub_completed.iter().map(|j| j.id).collect::<Vec<_>>(),
            vec![4]
        );

        // Top-level conversation (`rootConversationId == conversationId`) still sees `session: None` jobs.
        let (root_active, root_completed) = collect_live_state(
            &dir,
            &root_input.conversation_id,
            root_input.is_subagent(),
            &targets,
            &HashSet::new(),
            false,
            &mut HashMap::new(),
        );
        assert_eq!(
            root_active.iter().map(|j| j.id).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            root_completed.iter().map(|j| j.id).collect::<Vec<_>>(),
            vec![2]
        );

        // Subagent pre-invocation receives only its own completed job, not parent's.
        let sub_pre = handle_pre_invocation(&dir, &sub_input);
        let sub_msg = sub_pre["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(sub_msg.contains("from-sub"), "{sub_msg}");
        assert!(!sub_msg.contains("from-parent"), "{sub_msg}");

        // Once subagent's own active job is killed, subagent stop returns `{}` immediately
        // instead of stalling on parent's `session: None` active job.
        spool.record_killed(3);
        let started = Instant::now();
        assert_eq!(handle_stop(&dir, &sub_input, 10), serde_json::json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "subagent stop should not wait on parent's session=None job, took {:?}",
            started.elapsed()
        );

        // Top-level pre-invocation still receives parent's `session: None` completed job.
        let root_pre = handle_pre_invocation(&dir, &root_input);
        let root_msg = root_pre["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(root_msg.contains("from-parent"), "{root_msg}");
        assert!(!root_msg.contains("from-sub"), "{root_msg}");

        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
