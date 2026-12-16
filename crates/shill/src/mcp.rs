//! `bash.exe --mcp`: shill as an MCP server (stdio), for harnesses on Windows.
//!
//! Five tools:
//! - `bash`: runs a command, carrying over working directory, exported env, functions,
//!   aliases and options. Long-running commands auto-background after `wait_ms` (without
//!   killing them!) unless an explicit hard `timeout_ms` is hit.
//! - `bash_wait`: waits on one, several, or all active background jobs (`mode: "any" | "all"`)
//!   with event-driven wakeups and MCP `notifications/progress` heartbeats.
//! - `bash_snapshot`: checks jobs immediately, even when the host backgrounds waits.
//! - `bash_output`: reads a background job's new output and status.
//! - `bash_kill`: stops a background job and its entire process tree.
//!
//! Commands run inside persistent warm worker processes (`shill --mcp-worker`), each
//! confined to a strict kill-on-close Windows Job Object so short commands avoid
//! per-call process creation and shell initialization while preserving hard timeouts,
//! cancellation, auto-background detachment, and leftover daemon adoption.
//!
//! Each running server also maintains an atomic event spool (`hooks::Spool`) so
//! Antigravity lifecycle hooks (`shill --hook pre-invocation` / `shill --hook stop`)
//! can deliver background job completion notifications with zero polling.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProgressNotificationParam, ProgressToken,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt as _, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

use crate::hooks::{ActiveJobRecord, CompletedJobInput, Spool, events_dir, pid_alive, unix_ms_now};
use crate::util::{display_path, env_var_os, lock_unpoisoned, long_temp_dir, normalize_path};

/// The argument that makes shill an MCP server.
pub(crate) const ARG: &str = "--mcp";

/// Internal argument that starts a persistent warm MCP shell worker.
pub(crate) const WORKER_ARG: &str = "--mcp-worker";

/// Asks a command's shell to save the session's state under the base path it names
/// (brush-shell `session_state`).
pub(crate) const STATE_VAR: &str = "SHILL_MCP_STATE";

const DEFAULT_WAIT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_OUTPUT_WAIT_MS: u64 = 300_000;
const PROGRESS_INTERVAL_SECS: u64 = 5;
/// Maximum number of warm isolated workers kept in the pool.
const MAX_ISOLATED_WORKERS: usize = 8;
/// Maximum concurrent isolated worker executions (bounds burst process spawning).
const DEFAULT_MAX_ISOLATED: usize = 16;
const READ_RESERVE: usize = 2;
const BACKGROUND_DISPATCH: usize = 4;
const MAX_NAMED_SESSIONS: usize = 64;
const LEASE_KEY: &str = "codex/connectionLease";

fn capacity(setting: &str) -> std::io::Result<Option<usize>> {
    crate::util::env_var(setting)
        .map(|raw| {
            raw.parse::<usize>()
                .ok()
                .filter(|n| (1..=tokio::sync::Semaphore::MAX_PERMITS).contains(n))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("SHILL_{setting} must be a positive semaphore capacity"),
                    )
                })
        })
        .transpose()
}

/// Maximum number of already-reported finished background jobs retained in memory/disk.
const MAX_FINISHED_JOBS: usize = 32;
/// Characters of each stream a result shows: the head and, mostly, the tail.
const SHOWN_HEAD: usize = 8_000;
const SHOWN_TAIL: usize = 22_000;
/// Tail characters stored in the event spool for hook notifications.
const SPOOL_TAIL_CHARS: usize = 1_200;
/// Maximum tail bytes read from disk when building a spool completion summary.
const SPOOL_TAIL_MAX_BYTES: u64 = 64 * 1024;

/// The server's instructions; `{tools}` is what [`tools_here`] says.
const INSTRUCTIONS: &str = "\
This Windows machine has shill: native Bash for Windows (no WSL). Run shell commands with \
shill's `bash` tool instead of PowerShell or cmd: Unix commands, scripts and Makefiles work \
there as on Linux ({tools}), and `apply_patch` \
edits files (patch on stdin or as an argument). `C:/x` and `/c/x` paths both work; there is \
no sudo or apt; `msvc-env` loads Visual Studio's C/C++ tools. The working directory and \
exported variables, functions, aliases and options carry over between calls. Pass `cwd` to \
run a command in another directory without changing the session cwd; read-only inspection \
commands and `cwd`-scoped calls run in parallel without blocking each other. Commands that \
run past `wait_ms` (default 120000) automatically move to the background instead of being \
killed (pass explicit `timeout_ms` for a hard kill limit). Use `run_in_background` to start \
parallel jobs or servers (set `is_daemon: true` for long-lived servers), `bash_wait` to wait \
for any/all background jobs without polling, `bash_snapshot` for immediate status (pass `include_daemons: true` to list \
all active jobs including daemons), `bash_output` to read incremental output, and `bash_kill` \
to stop a job. Codex leases isolate shell state and jobs automatically. Other callers can pass a distinct stable `session` name \
on all tools to isolate shell state and jobs.";

/// The `bash` tool's description; `{tools}` is what [`tools_here`] says.
const BASH_DESCRIPTION: &str = "\
Run a command in Bash on this Windows machine (shill, native Bash with apply_patch, {tools}). \
Use it instead of PowerShell or cmd; `C:/x` and `/c/x` paths both work, and `msvc-env` loads \
Visual Studio C/C++ tools. Returns stdout, stderr and the exit code. Working directory, \
exported variables, functions, aliases and options carry over (pass `cwd` to run elsewhere \
without changing session cwd; read-only and `cwd`-scoped calls run in parallel; pass `session` \
to isolate shell state and jobs on shared connections). Commands still running after `wait_ms` \
(default 120000, max 600000) move to the background instead of being killed; pass `timeout_ms` \
for a hard kill deadline. Set `run_in_background` to return a job id immediately \
(`is_daemon: true` for servers/watchers), and use `bash_snapshot` to check or list jobs \
immediately or `bash_wait` to wait for completion.";

/// Programs agents reach for that may or may not be installed.
const OPTIONAL_TOOLS: &[&str] = &[
    "git", "node", "npm", "python", "uv", "cargo", "go", "java", "dotnet", "docker",
];

fn tools_here(on_path: impl Fn(&str) -> bool) -> String {
    let (have, missing): (Vec<&str>, Vec<&str>) = OPTIONAL_TOOLS.iter().partition(|t| on_path(t));
    let mut text = "grep, sed, awk, find, make, rg, jq".to_owned();
    for t in have {
        text.push_str(", ");
        text.push_str(t);
    }
    if !missing.is_empty() {
        text.push_str("; not installed: ");
        text.push_str(&missing.join(", "));
    }
    text
}

fn detect_tools_here() -> String {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    } else {
        vec![String::new()]
    };

    // Scan each PATH directory once via `read_dir` instead of issuing
    // `OPTIONAL_TOOLS.len() * exts.len()` metadata probes per directory.
    let mut targets: HashMap<String, &'static str> =
        HashMap::with_capacity(OPTIONAL_TOOLS.len() * exts.len());
    for &tool in OPTIONAL_TOOLS {
        for ext in &exts {
            targets.insert(format!("{tool}{ext}"), tool);
        }
    }
    let mut found: HashSet<&'static str> = HashSet::with_capacity(OPTIONAL_TOOLS.len());
    let mut seen_dirs: HashSet<String> = HashSet::with_capacity(dirs.len());
    for dir in dirs {
        if found.len() == OPTIONAL_TOOLS.len() {
            break;
        }
        let key = dir.to_string_lossy().to_ascii_lowercase();
        if !seen_dirs.insert(key) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let is_windows_apps = cfg!(windows)
            && dir
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("WindowsApps"));
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().into_string().ok() else {
                continue;
            };
            let lookup = if cfg!(windows) {
                name.to_ascii_lowercase()
            } else {
                name
            };
            let Some(&tool) = targets.get(&lookup) else {
                continue;
            };
            if found.contains(tool) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            // Skip 0-byte Windows Store Python installer stubs in WindowsApps.
            if is_windows_apps && meta.len() == 0 {
                continue;
            }
            found.insert(tool);
        }
    }

    tools_here(|name| found.contains(name))
}

/// Arguments of `bash`.
#[derive(Deserialize, JsonSchema)]
pub struct BashArgs {
    /// Optional shell name for shared connections without a host lease. Use it on all tools.
    #[serde(default)]
    pub session: Option<String>,
    /// The command, in Bash.
    pub command: String,
    /// Optional working directory for this call only (does not change the session's cwd, and
    /// allows concurrent execution across directories/worktrees).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Milliseconds to wait before moving a still-running command to the background without
    /// killing it (default 120000 when `timeout_ms` is unset; max 600000).
    #[serde(default)]
    #[schemars(with = "Option<i64>")]
    pub wait_ms: Option<u64>,
    /// Hard kill timeout in milliseconds (max 600000). When set without `wait_ms`, stops the
    /// command and its process tree at `timeout_ms`.
    #[serde(default, alias = "timeout")]
    #[schemars(with = "Option<i64>")]
    pub timeout_ms: Option<u64>,
    /// Start the command as a background job and return its id immediately.
    #[serde(default)]
    pub run_in_background: bool,
    /// Mark a background job as a long-lived daemon (e.g. dev server) so default `bash_wait`
    /// and stop hooks do not wait for it to exit.
    #[serde(default)]
    pub is_daemon: bool,
    /// Anything else the model sent, refused by name (see [`reject_unknown_arguments`]).
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

fn reject_unknown_arguments(
    tool: &str,
    allowed: &str,
    ignored: &[&str],
    other: &HashMap<String, serde_json::Value>,
) -> Option<CallToolResult> {
    let mut names: Vec<&str> = other
        .keys()
        .map(String::as_str)
        .filter(|k| !ignored.contains(k))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort_unstable();
    Some(CallToolResult::error(vec![ContentBlock::text(format!(
        "unknown argument(s) {}; `{tool}` takes {allowed}",
        names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ))]))
}

/// A job id given as an integer or string (`3`, `"3"`, `"%3"`), advertised as `i64` in
/// JSON Schema so schema validators that reject `uint32` accept it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlexibleJobId(u32);

impl<'de> Deserialize<'de> for FlexibleJobId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(u32),
            Text(String),
        }
        let id = match Raw::deserialize(d)? {
            Raw::Number(n) => n,
            Raw::Text(s) => s
                .trim()
                .trim_start_matches('%')
                .parse()
                .map_err(serde::de::Error::custom)?,
        };
        Ok(Self(id))
    }
}

impl JsonSchema for FlexibleJobId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        i64::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        i64::json_schema(generator)
    }

    fn inline_schema() -> bool {
        true
    }
}

/// Whether `bash_wait` returns when any job finishes or waits for all watched jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    #[default]
    Any,
    All,
}

fn default_wait_ms() -> u64 {
    DEFAULT_WAIT_MS
}

/// Arguments of `bash_snapshot`.
#[derive(Deserialize, JsonSchema)]
pub struct SnapshotArgs {
    /// Use the same shell name as the command that started the jobs.
    pub session: Option<String>,
    /// Job ids to check. Omit or pass empty for all active non-daemon jobs.
    pub ids: Option<Vec<FlexibleJobId>>,
    /// Include daemon jobs when selecting all active jobs.
    #[serde(default)]
    pub include_daemons: bool,
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Arguments of `bash_wait`.
#[derive(Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// Optional shell name for shared connections without a host lease. Use it on all tools.
    #[serde(default)]
    pub session: Option<String>,
    /// Background job ids to wait for. Omit or pass empty to wait on all active non-daemon jobs.
    #[serde(default)]
    pub ids: Option<Vec<FlexibleJobId>>,
    /// `"any"` (default) returns as soon as any watched job finishes; `"all"` waits until every
    /// watched job finishes.
    #[serde(default)]
    pub mode: Option<WaitMode>,
    /// Maximum milliseconds to wait (default 120000, max 600000; use bash_snapshot for immediate checks, or 0 for compatibility).
    #[serde(default = "default_wait_ms")]
    #[schemars(default = "default_wait_ms", with = "i64")]
    pub wait_ms: u64,
    /// When `ids` is omitted, also include active daemon jobs. Use `bash_snapshot` with
    /// `include_daemons: true` to list all active jobs immediately.
    #[serde(default)]
    pub include_daemons: bool,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Arguments of `bash_output`.
#[derive(Deserialize, JsonSchema)]
pub struct OutputArgs {
    /// Optional shell name for shared connections without a host lease. Use it on all tools.
    #[serde(default)]
    pub session: Option<String>,
    /// The job id `bash` returned.
    #[serde(alias = "job_id", alias = "bash_id", alias = "shell_id")]
    pub id: FlexibleJobId,
    /// Wait up to this many milliseconds for new output or for the job to end (default 0,
    /// at most 300000).
    #[serde(default)]
    #[schemars(with = "i64")]
    pub wait_ms: u64,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Arguments of `bash_kill`.
#[derive(Deserialize, JsonSchema)]
pub struct KillArgs {
    /// Optional shell name for shared connections without a host lease. Use it on all tools.
    #[serde(default)]
    pub session: Option<String>,
    /// The job id `bash` returned.
    #[serde(alias = "job_id", alias = "bash_id", alias = "shell_id")]
    pub id: FlexibleJobId,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Immutable committed session snapshot published after each serialized stateful command.
/// Isolated calls (`cwd`-scoped, readonly) and `run_in_background` read this without ever
/// blocking on an in-flight serialized writer.
struct SessionSnapshot {
    rev: u64,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    state: String,
    defined_commands: HashSet<String>,
}

#[derive(Serialize, Deserialize)]
struct WorkerSync {
    cwd: String,
    env: Vec<(String, String)>,
    state: String,
}

#[derive(Serialize, Deserialize)]
struct WorkerRequest {
    command: String,
    cwd: Option<String>,
    sync: Option<WorkerSync>,
    out_path: String,
    err_path: String,
    isolated: bool,
    capture_state: bool,
}

#[derive(Serialize, Deserialize)]
struct WorkerResponse {
    exit_code: i32,
    cwd: String,
    env: Option<Vec<(String, String)>>,
    state: Option<String>,
    defined_commands: Option<Vec<String>>,
    #[serde(default)]
    error: Option<String>,
}

/// A live persistent `shill --mcp-worker` subprocess contained in its own strict Job Object.
struct WarmWorker {
    child: tokio::process::Child,
    tree: Arc<tree::Tree>,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    synced_rev: u64,
}

#[derive(Clone, Copy)]
struct FinishedInfo {
    exit_code: Option<i32>,
    timed_out: bool,
    duration_ms: u64,
    daemon_id: Option<u32>,
}

struct Job {
    /// `Some` while running or draining descendants; dropped immediately upon completion to
    /// release the Windows Job Object kernel handle.
    tree: Option<Arc<tree::Tree>>,
    /// Serializes cursor reads/advances for this job across concurrent `bash_output` / `bash_wait`
    /// calls without holding `Session::jobs` across blocking file I/O.
    io_lock: Arc<tokio::sync::Mutex<()>>,
    done: Arc<tokio::sync::Notify>,
    command: String,
    is_daemon: bool,
    started: Instant,
    out: PathBuf,
    err: PathBuf,
    out_pos: u64,
    err_pos: u64,
    finished: Option<FinishedInfo>,
    finished_at: Option<Instant>,
    reported_finished: bool,
    killed: bool,
}

struct Session {
    name: Option<String>,
    // Only leased sessions have a separate output directory and release lifecycle.
    lease_dir: Option<PathBuf>,
    released: tokio::sync::watch::Sender<bool>,
    dispatch: tokio::sync::RwLock<()>,
    snapshot: std::sync::RwLock<Arc<SessionSnapshot>>,
    // The lock also serializes changes to this shell's committed snapshot.
    worker: tokio::sync::Mutex<Option<WarmWorker>>,
    jobs: std::sync::Mutex<HashMap<u32, Job>>,
    job_notify: Arc<tokio::sync::Notify>,
    last_used: AtomicU64,
}

impl Session {
    fn new(initial: Arc<SessionSnapshot>, name: Option<String>) -> Self {
        Self {
            name,
            lease_dir: None,
            released: tokio::sync::watch::channel(false).0,
            dispatch: Default::default(),
            snapshot: std::sync::RwLock::new(initial),
            worker: Default::default(),
            jobs: Default::default(),
            job_notify: Arc::default(),
            last_used: AtomicU64::new(0),
        }
    }

    fn is_idle_for_eviction(session: &Arc<Self>) -> bool {
        if Arc::strong_count(session) > 1 {
            return false;
        }
        if session.worker.try_lock().is_err() {
            return false;
        }
        let jobs = lock_unpoisoned(&session.jobs);
        !jobs
            .values()
            .any(|j| j.finished.is_none() || !j.reported_finished)
    }

    fn output_dir<'a>(&'a self, server: &'a Server) -> &'a Path {
        self.lease_dir.as_deref().unwrap_or(&server.dir)
    }

    async fn closed(&self) {
        let _ = self
            .released
            .subscribe()
            .wait_for(|released| *released)
            .await;
    }

    fn current_snapshot(&self) -> Arc<SessionSnapshot> {
        Arc::clone(&self.snapshot.read().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Monitors and pending output reads may retain file handles beyond release.
        // Remove the private directory once the final owner is gone.
        if let Some(dir) = &self.lease_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

// One JSON line per admission, including cancellation after admission. No command
// arguments, directories, lease identifiers, or output go into scheduling metrics.
struct WorkerSample<'a> {
    file: &'a std::sync::Mutex<std::fs::File>,
    lane: &'static str,
    capacity: usize,
    occupied: usize,
    queued: Instant,
    admitted: Instant,
}

impl Drop for WorkerSample<'_> {
    fn drop(&mut self) {
        use std::io::Write as _;
        let mut line = serde_json::json!({
            "unix_ms": unix_ms_now(),
            "pid": std::process::id(),
            "lane": self.lane,
            "capacity": self.capacity,
            "occupied_at_admission": self.occupied,
            "queue_us": self.admitted.duration_since(self.queued).as_micros(),
            "busy_us": self.admitted.elapsed().as_micros(),
        })
        .to_string();
        line.push('\n');
        let _ = lock_unpoisoned(self.file).write_all(line.as_bytes());
    }
}

/// The server.
#[derive(Clone)]
pub struct Server {
    shell: PathBuf,
    dir: PathBuf,
    cwd_settled: Arc<tokio::sync::OnceCell<()>>,
    initial: Arc<std::sync::RwLock<Arc<SessionSnapshot>>>,
    default_session: Arc<Session>,
    sessions: Arc<std::sync::Mutex<HashMap<String, Arc<Session>>>>,
    leases: Arc<std::sync::Mutex<HashMap<String, Arc<Session>>>>,
    isolated_limit: usize,
    metrics: Option<Arc<std::sync::Mutex<std::fs::File>>>,
    startup_note: Arc<std::sync::Mutex<Option<String>>>,
    read_reserve: Arc<tokio::sync::Semaphore>,
    background_dispatch: Arc<tokio::sync::Semaphore>,
    background_slots: Option<Arc<tokio::sync::Semaphore>>,
    /// Bounded pool of warm workers for concurrent isolated (`cwd` / readonly) commands.
    isolated_pool: Arc<tokio::sync::Mutex<Vec<WarmWorker>>>,
    /// Bounds concurrent isolated worker acquisitions/executions during burst fan-outs.
    isolated_permits: Arc<tokio::sync::Semaphore>,
    spool: Arc<Spool>,
    next: Arc<AtomicU32>,
    next_job: Arc<AtomicU32>,
    next_rev: Arc<AtomicU64>,
    next_session_use: Arc<AtomicU64>,
    tool_router: ToolRouter<Self>,
    instructions: String,
}

/// Entry point for `shill --mcp-worker`: keeps a warm `BrushShell` in memory and executes
/// newline-delimited JSON [`WorkerRequest`]s from stdin, replying with [`WorkerResponse`]s.
pub(crate) fn run_worker() -> ! {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("shill mcp-worker: {e}");
            std::process::exit(1);
        }
    };
    let code = rt.block_on(async {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut worker = match brush_shell::mcp_worker::WorkerShell::new(&cwd, "").await {
            Ok(w) => w,
            Err(e) => {
                eprintln!("shill mcp-worker: {e}");
                return 1;
            }
        };
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        let mut stdout = tokio::io::stdout();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(req) = serde_json::from_str::<WorkerRequest>(&line) else {
                return 125;
            };
            let resp = if let Some(sync) = req.sync
                && let Err(e) = worker
                    .sync_base(Path::new(&sync.cwd), &sync.env, &sync.state)
                    .await
            {
                WorkerResponse {
                    exit_code: 1,
                    cwd: sync.cwd,
                    env: None,
                    state: None,
                    defined_commands: None,
                    error: Some(e.to_string()),
                }
            } else {
                match worker
                    .exec_command(
                        &req.command,
                        req.cwd.as_deref().map(Path::new),
                        Path::new(&req.out_path),
                        Path::new(&req.err_path),
                        req.isolated,
                        req.capture_state,
                    )
                    .await
                {
                    Ok(res) => WorkerResponse {
                        exit_code: res.exit_code,
                        cwd: display_path(&res.cwd),
                        env: res.env,
                        state: res.state,
                        defined_commands: res.defined_commands,
                        error: None,
                    },
                    Err(e) => WorkerResponse {
                        exit_code: 1,
                        cwd: req.cwd.unwrap_or_default(),
                        env: None,
                        state: None,
                        defined_commands: None,
                        error: Some(e.to_string()),
                    },
                }
            };
            let Ok(mut payload) = serde_json::to_string(&resp) else {
                return 125;
            };
            payload.push('\n');
            if stdout.write_all(payload.as_bytes()).await.is_err() || stdout.flush().await.is_err()
            {
                return 125;
            }
        }
        0
    });
    std::process::exit(code)
}

/// Runs the server on stdin and stdout until the client goes away, then exits.
pub(crate) fn serve() -> ! {
    let code = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(async {
            let server = match Server::new() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("shill mcp: {e}");
                    return 1;
                }
            };
            let cleanup_server = server.clone();
            let code = match server.serve(rmcp::transport::stdio()).await {
                Ok(running) => i32::from(running.waiting().await.is_err()),
                Err(e) => {
                    eprintln!("shill mcp: {e}");
                    1
                }
            };
            cleanup_server.shutdown().await;
            code
        }),
        Err(e) => {
            eprintln!("shill mcp: {e}");
            1
        }
    };
    std::process::exit(code)
}

#[tool_router(router = tool_router)]
impl Server {
    fn new() -> std::io::Result<Self> {
        let isolated_limit = capacity("MAX_ISOLATED_WORKERS")?.unwrap_or(DEFAULT_MAX_ISOLATED);
        let background_slots =
            capacity("MAX_BACKGROUND_JOBS")?.map(|n| Arc::new(tokio::sync::Semaphore::new(n)));
        let metrics = env_var_os("MCP_METRICS")
            .map(|path| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
            })
            .transpose()?
            .map(|file| Arc::new(std::sync::Mutex::new(file)));
        let shell = std::env::current_exe()?;
        let base_temp = long_temp_dir().join("shill-mcp");
        sweep_dead_server_dirs(&base_temp);
        // Unique directory per server incarnation prevents PID-reuse collisions.
        let dir = base_temp.join(format!("{}-{}", std::process::id(), unix_ms_now()));
        std::fs::create_dir_all(&dir)?;
        let root = env_var_os("MCP_ROOT")
            .map(PathBuf::from)
            .filter(|d| d.is_dir());
        let cwd_settled_cell = tokio::sync::OnceCell::new();
        if root.is_some() {
            let _ = cwd_settled_cell.set(());
        }
        let cwd = root.map_or_else(std::env::current_dir, Ok)?;
        let spool = Arc::new(Spool::new(&events_dir(), &cwd));
        let tools = detect_tools_here();
        let mut tool_router = Self::tool_router();
        if let Some(route) = tool_router.map.get_mut("bash") {
            route.attr.description = Some(BASH_DESCRIPTION.replace("{tools}", &tools).into());
        }
        let mut env: Vec<(String, String)> = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        // Inject JAVA_TOOL_OPTIONS once into the initial session environment (so explicit
        // `unset JAVA_TOOL_OPTIONS` is preserved consistently across worker syncs).
        if cfg!(windows)
            && !env
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("JAVA_TOOL_OPTIONS"))
        {
            env.push(("JAVA_TOOL_OPTIONS".into(), JAVA_UTF8.into()));
        }
        let initial_snapshot = Arc::new(SessionSnapshot {
            rev: 1,
            cwd,
            env,
            state: String::new(),
            defined_commands: HashSet::new(),
        });
        Ok(Self {
            shell,
            dir,
            cwd_settled: Arc::new(cwd_settled_cell),
            default_session: Arc::new(Session::new(Arc::clone(&initial_snapshot), None)),
            initial: Arc::new(std::sync::RwLock::new(initial_snapshot)),
            sessions: Arc::default(),
            leases: Arc::default(),
            metrics,
            isolated_limit,
            startup_note: Arc::default(),
            read_reserve: Arc::new(tokio::sync::Semaphore::new(READ_RESERVE)),
            background_dispatch: Arc::new(tokio::sync::Semaphore::new(BACKGROUND_DISPATCH)),
            background_slots,
            isolated_pool: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            isolated_permits: Arc::new(tokio::sync::Semaphore::new(isolated_limit)),
            spool,
            next: Arc::new(AtomicU32::new(1)),
            next_job: Arc::new(AtomicU32::new(1)),
            next_rev: Arc::new(AtomicU64::new(2)),
            next_session_use: Arc::new(AtomicU64::new(1)),
            tool_router,
            instructions: INSTRUCTIONS.replace("{tools}", &tools),
        })
    }

    fn sample(
        &self,
        queued: Instant,
        lane: &'static str,
        capacity: usize,
        available: usize,
    ) -> Option<WorkerSample<'_>> {
        self.metrics.as_deref().map(|file| WorkerSample {
            file,
            queued,
            lane,
            capacity,
            occupied: capacity - available,
            admitted: Instant::now(),
        })
    }

    fn touch_session(&self, session: &Session) {
        let tick = self.next_session_use.fetch_add(1, Ordering::Relaxed);
        session.last_used.store(tick, Ordering::Relaxed);
    }

    fn named_session(&self, name: &str, create: bool) -> Result<Arc<Session>, ErrorData> {
        if name.trim().is_empty() || name.len() > 128 {
            return Err(ErrorData::invalid_params(
                "session must be nonblank and at most 128 bytes",
                None,
            ));
        }
        let (session, evicted) = {
            let mut sessions = lock_unpoisoned(&self.sessions);
            if let Some(session) = sessions.get(name) {
                self.touch_session(session);
                return Ok(Arc::clone(session));
            }
            if !create {
                return Err(ErrorData::invalid_params(
                    "unknown session; start it with bash",
                    None,
                ));
            }
            let evicted = if sessions.len() >= MAX_NAMED_SESSIONS {
                let victim = sessions
                    .iter()
                    .filter(|(_, s)| Session::is_idle_for_eviction(s))
                    .min_by_key(|(_, s)| s.last_used.load(Ordering::Relaxed))
                    .map(|(k, _)| k.clone());
                match victim {
                    Some(key) => sessions.remove(&key),
                    None => {
                        return Err(ErrorData::invalid_params(
                            "maximum of 64 named sessions per server",
                            None,
                        ));
                    }
                }
            } else {
                None
            };
            let initial = self.initial.read().unwrap_or_else(|e| e.into_inner());
            let session = Arc::new(Session::new(Arc::clone(&initial), Some(name.to_owned())));
            self.touch_session(&session);
            sessions.insert(name.to_owned(), Arc::clone(&session));
            (session, evicted)
        };
        if let Some(evicted) = evicted {
            if let Ok(mut guard) = evicted.worker.try_lock()
                && let Some(worker) = guard.take()
            {
                worker.tree.kill();
            }
            for (_, job) in lock_unpoisoned(&evicted.jobs).drain() {
                let _ = std::fs::remove_file(&job.out);
                let _ = std::fs::remove_file(&job.err);
            }
        }
        Ok(session)
    }

    fn session(
        &self,
        ctx: &RequestContext<RoleServer>,
        name: Option<&str>,
        create: bool,
    ) -> Result<Arc<Session>, ErrorData> {
        if let Some(value) = ctx.meta.get(LEASE_KEY) {
            return value
                .as_str()
                .and_then(|id| lock_unpoisoned(&self.leases).get(id).cloned())
                .ok_or_else(|| {
                    ErrorData::invalid_params("unknown or released Codex connection lease", None)
                });
        }
        let Some(name) = name else {
            return Ok(Arc::clone(&self.default_session));
        };
        self.named_session(name, create)
    }

    async fn shutdown(&self) {
        let mut sessions: Vec<_> = lock_unpoisoned(&self.sessions).values().cloned().collect();
        sessions.extend(lock_unpoisoned(&self.leases).values().cloned());
        sessions.push(Arc::clone(&self.default_session));
        for session in sessions {
            if let Some(w) = session.worker.lock().await.take() {
                w.tree.kill();
            }
            let trees: Vec<_> = lock_unpoisoned(&session.jobs)
                .values_mut()
                .filter_map(|j| j.tree.take())
                .collect();
            for tree in trees {
                tree.kill();
            }
        }
        let pooled: Vec<WarmWorker> = {
            let mut guard = self.isolated_pool.lock().await;
            std::mem::take(&mut *guard)
        };
        for w in pooled {
            w.tree.kill();
        }
        self.spool.cleanup();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn take_startup_note(&self) -> String {
        lock_unpoisoned(&self.startup_note)
            .take()
            .unwrap_or_default()
    }

    #[tool(
        description = BASH_DESCRIPTION,
        annotations(
            title = "Bash (shill)",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn bash(
        &self,
        params: Parameters<BashArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) = reject_unknown_arguments(
            "bash",
            "session, command, cwd, wait_ms, timeout_ms, run_in_background and is_daemon",
            &["description"],
            &args.other,
        ) {
            return Ok(refused);
        }
        self.settle_cwd(&ctx).await;
        let session = self.session(&ctx, args.session.as_deref(), true)?;
        if session.lease_dir.is_none() {
            return self.dispatch_bash(&session, args, ctx).await;
        }
        let _dispatch = session.dispatch.read().await;
        tokio::select! {
            biased;
            () = session.closed() => Ok(CallToolResult::success(vec![ContentBlock::text("--- cancelled on lease release ---")])),
            result = self.dispatch_bash(&session, args, ctx) => result,
        }
    }

    async fn dispatch_bash(
        &self,
        session: &Arc<Session>,
        args: BashArgs,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let hard_timeout = args
            .timeout_ms
            .map(|ms| Duration::from_millis(ms.clamp(1, MAX_TIMEOUT_MS)));
        if args.run_in_background {
            return self
                .start_job(
                    session,
                    &ctx,
                    &args.command,
                    args.cwd.as_deref(),
                    args.is_daemon,
                    hard_timeout,
                )
                .await;
        }

        let snap = session.current_snapshot();
        // Read-only commands (not shadowed by user functions/aliases) and explicit `cwd`-scoped
        // calls do not mutate session state, so they run concurrently on the isolated worker pool
        // without waiting on the session lock.
        let readonly = is_parallel_safe_readonly_with_defs(&args.command, &snap.defined_commands);
        if args.cwd.is_some() || readonly {
            let effective_cwd = match args.cwd.as_deref() {
                Some(raw) => match resolve_cwd_override(&snap.cwd, raw) {
                    Ok(dir) => dir,
                    Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
                },
                None => snap.cwd.clone(),
            };
            let queued = Instant::now();
            let (permit, reserve) = tokio::select! {
                biased;
                () = ctx.ct.cancelled() => return Ok(cancelled_before_dispatch()),
                res = self.isolated_permits.acquire() => (res, false),
                res = self.read_reserve.acquire(), if readonly => (res, true),
            };
            let _permit =
                permit.map_err(|_| ErrorData::internal_error("shill: worker pool closed", None))?;
            let _sample = if reserve {
                self.sample(
                    queued,
                    "read_reserve",
                    READ_RESERVE,
                    self.read_reserve.available_permits(),
                )
            } else {
                self.sample(
                    queued,
                    "isolated",
                    self.isolated_limit,
                    self.isolated_permits.available_permits(),
                )
            };
            let note = self.take_startup_note();
            let mut worker = self
                .acquire_isolated_worker(&snap)
                .await
                .map_err(|e| io_error(&e))?;
            let (result, reusable) = self
                .run_on_worker(
                    session,
                    &mut worker,
                    &snap,
                    &args,
                    &effective_cwd,
                    true,
                    hard_timeout,
                    note,
                    &ctx,
                )
                .await?;
            if reusable {
                self.release_isolated_worker(worker).await;
            }
            return Ok(result);
        }

        let queued = Instant::now();
        let mut cached = tokio::select! {
            biased;
            () = ctx.ct.cancelled() => return Ok(cancelled_before_dispatch()),
            guard = session.worker.lock() => guard,
        };
        let _sample = self.sample(queued, "stateful", 1, 0);
        let snap = session.current_snapshot();
        let effective_cwd = snap.cwd.clone();
        let note = self.take_startup_note();
        let mut worker = match cached.take() {
            Some(w) => w,
            None => self.spawn_warm_worker(&snap).map_err(|e| io_error(&e))?,
        };

        let (result, reusable) = self
            .run_on_worker(
                session,
                &mut worker,
                &snap,
                &args,
                &effective_cwd,
                false,
                hard_timeout,
                note,
                &ctx,
            )
            .await?;

        if reusable {
            *cached = Some(worker);
        }
        Ok(result)
    }

    #[tool(
        description = "Check jobs immediately without waiting. Reports running jobs and collects unread output and exit codes for finished jobs. Use instead of bash_wait with wait_ms: 0.",
        annotations(
            title = "Snapshot Bash jobs (shill)",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_snapshot(
        &self,
        params: Parameters<SnapshotArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) = reject_unknown_arguments(
            "bash_snapshot",
            "session, ids and include_daemons",
            &[],
            &args.other,
        ) {
            return Ok(refused);
        }
        // Hosts can schedule by tool name before the server sees the arguments.
        self.bash_wait(
            Parameters(WaitArgs {
                session: args.session,
                ids: args.ids,
                mode: None,
                wait_ms: 0,
                include_daemons: args.include_daemons,
                other: args.other,
            }),
            ctx,
        )
        .await
    }

    #[tool(
        description = "Wait for one, several, or all active background jobs to finish (`mode`: 'any' or 'all') without polling, returning their output and exit codes. Use `bash_snapshot` for immediate status checks without waiting.",
        annotations(
            title = "Wait for Bash jobs (shill)",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_wait(
        &self,
        params: Parameters<WaitArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) = reject_unknown_arguments(
            "bash_wait",
            "session, ids, mode, wait_ms and include_daemons",
            &[],
            &args.other,
        ) {
            return Ok(refused);
        }
        let mode_all = matches!(args.mode.unwrap_or_default(), WaitMode::All);
        let session = self.session(&ctx, args.session.as_deref(), false)?;

        let target_ids: Vec<u32> = {
            let jobs = lock_unpoisoned(&session.jobs);
            match args.ids {
                Some(ref ids) if !ids.is_empty() => {
                    for &FlexibleJobId(id) in ids {
                        if !jobs.contains_key(&id) {
                            return Ok(unknown_job(id, &jobs));
                        }
                    }
                    let mut uniq = Vec::with_capacity(ids.len());
                    for &FlexibleJobId(id) in ids {
                        if !uniq.contains(&id) {
                            uniq.push(id);
                        }
                    }
                    uniq
                }
                _ => {
                    let mut selected: Vec<u32> = jobs
                        .iter()
                        .filter(|(_, j)| {
                            (!j.is_daemon || args.include_daemons)
                                && (j.finished.is_none() || !j.reported_finished)
                        })
                        .map(|(&id, _)| id)
                        .collect();
                    selected.sort_unstable();
                    selected
                }
            }
        };

        if target_ids.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "no active background jobs",
            )]));
        }

        // A single-job waiter need not wake on unrelated completions. The
        // state is checked again after enabling the listener, including removal.
        let wake = match target_ids.as_slice() {
            [id] => lock_unpoisoned(&session.jobs).get(id).map_or_else(
                || Arc::clone(&session.job_notify),
                |job| Arc::clone(&job.done),
            ),
            _ => Arc::clone(&session.job_notify),
        };
        let wait_started = Instant::now();
        let deadline = wait_started + Duration::from_millis(args.wait_ms.min(MAX_TIMEOUT_MS));
        let progress_token = ctx.meta.get_progress_token();
        let mut progress_tick = progress_interval();

        loop {
            // Register the waiter BEFORE locking and inspecting `session.jobs` so a
            // concurrent `notify_waiters()` cannot be lost between unlock and select.
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (ready, running_count) = {
                let jobs = lock_unpoisoned(&session.jobs);
                let mut done_count = 0usize;
                let mut alive_count = 0usize;
                for &id in &target_ids {
                    match jobs.get(&id) {
                        Some(j) if j.finished.is_some() => done_count += 1,
                        Some(_) => alive_count += 1,
                        None => done_count += 1,
                    }
                }
                let satisfied = if mode_all {
                    alive_count == 0
                } else {
                    done_count > 0 || alive_count == 0
                };
                (satisfied, alive_count)
            };

            if ready || Instant::now() >= deadline {
                break;
            }

            let sleep_until = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::select! {
                () = &mut notified => {}
                () = sleep_until => break,
                () = ctx.ct.cancelled() => {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        "wait cancelled; background jobs are still running",
                    )]));
                }
                _ = progress_tick.tick(), if progress_token.is_some() => {
                    if let Some(ref token) = progress_token {
                        let secs = wait_started.elapsed().as_secs_f64();
                        send_progress(
                            &ctx,
                            token,
                            secs,
                            format!("waiting for {running_count} job(s) ({secs:.0}s)"),
                        ).await;
                    }
                }
            }
        }

        let mut sections = Vec::with_capacity(target_ids.len());
        let mut ack_ids = Vec::new();

        for id in target_ids {
            let io_lock = {
                let jobs = lock_unpoisoned(&session.jobs);
                let Some(job) = jobs.get(&id) else {
                    continue;
                };
                if job.finished.is_none() {
                    let secs = job.started.elapsed().as_secs();
                    let cmd: String = job.command.chars().take(80).collect();
                    sections.push(format!("[job {id}] running for {secs} s: {cmd}"));
                    continue;
                }
                Arc::clone(&job.io_lock)
            };

            let _io = io_lock.lock().await;
            let snap = {
                let jobs = lock_unpoisoned(&session.jobs);
                let Some(job) = jobs.get(&id) else {
                    continue;
                };
                JobReadSnapshot {
                    command: job.command.clone(),
                    started: job.started,
                    out: job.out.clone(),
                    err: job.err.clone(),
                    out_pos: job.out_pos,
                    err_pos: job.err_pos,
                    finished: job.finished,
                }
            };

            let (rendered, new_out_pos, new_err_pos) = tokio::task::spawn_blocking(move || {
                let mut out_pos = snap.out_pos;
                let mut err_pos = snap.err_pos;
                let text = format_job_new_output(
                    &snap.command,
                    snap.started,
                    snap.finished,
                    &snap.out,
                    &snap.err,
                    &mut out_pos,
                    &mut err_pos,
                );
                (text, out_pos, err_pos)
            })
            .await
            .unwrap_or_default();

            {
                let mut jobs = lock_unpoisoned(&session.jobs);
                if let Some(job) = jobs.get_mut(&id) {
                    job.out_pos = job.out_pos.max(new_out_pos);
                    job.err_pos = job.err_pos.max(new_err_pos);
                    job.reported_finished = true;
                }
            }
            drop(_io);
            sections.push(format!("[job {id}]\n{rendered}"));
            ack_ids.push(id);
        }

        if !ack_ids.is_empty() {
            let mut jobs = lock_unpoisoned(&session.jobs);
            evict_old_finished_jobs(&mut jobs);
            drop(jobs);
            self.spool.ack_jobs(&ack_ids);
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(
            sections.join("\n\n"),
        )]))
    }

    #[tool(
        description = "Read a background job's output since the last read, and whether it is still running.",
        annotations(
            title = "Bash job output (shill)",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_output(
        &self,
        params: Parameters<OutputArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) =
            reject_unknown_arguments("bash_output", "session, id and wait_ms", &[], &args.other)
        {
            return Ok(refused);
        }
        let id = args.id.0;
        let session = self.session(&ctx, args.session.as_deref(), false)?;
        let wake = {
            let jobs = lock_unpoisoned(&session.jobs);
            let Some(job) = jobs.get(&id) else {
                return Ok(unknown_job(id, &jobs));
            };
            Arc::clone(&job.done)
        };
        let wait_started = Instant::now();
        let deadline = wait_started + Duration::from_millis(args.wait_ms.min(MAX_OUTPUT_WAIT_MS));
        let progress_token = ctx.meta.get_progress_token();
        let mut progress_tick = progress_interval();

        loop {
            // Register BEFORE locking `session.jobs` so exit notifications aren't lost.
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (io_lock, out_path, err_path, out_pos, err_pos, running) = {
                let jobs = lock_unpoisoned(&session.jobs);
                let Some(job) = jobs.get(&id) else {
                    return Ok(unknown_job(id, &jobs));
                };
                (
                    Arc::clone(&job.io_lock),
                    job.out.clone(),
                    job.err.clone(),
                    job.out_pos,
                    job.err_pos,
                    job.finished.is_none(),
                )
            };

            let fresh = file_len(&out_path) > out_pos || file_len(&err_path) > err_pos;
            if !running || fresh || Instant::now() >= deadline {
                let _io = io_lock.lock().await;
                let snap = {
                    let jobs = lock_unpoisoned(&session.jobs);
                    let Some(job) = jobs.get(&id) else {
                        return Ok(unknown_job(id, &jobs));
                    };
                    JobReadSnapshot {
                        command: job.command.clone(),
                        started: job.started,
                        out: job.out.clone(),
                        err: job.err.clone(),
                        out_pos: job.out_pos,
                        err_pos: job.err_pos,
                        finished: job.finished,
                    }
                };
                let still_running = snap.finished.is_none();
                let still_fresh =
                    file_len(&snap.out) > snap.out_pos || file_len(&snap.err) > snap.err_pos;
                if still_running && !still_fresh && Instant::now() < deadline {
                    drop(_io);
                    continue;
                }

                let finished = !still_running;
                let (text, new_out_pos, new_err_pos) = tokio::task::spawn_blocking(move || {
                    let mut out_pos = snap.out_pos;
                    let mut err_pos = snap.err_pos;
                    let text = format_job_new_output(
                        &snap.command,
                        snap.started,
                        snap.finished,
                        &snap.out,
                        &snap.err,
                        &mut out_pos,
                        &mut err_pos,
                    );
                    (text, out_pos, err_pos)
                })
                .await
                .unwrap_or_default();

                {
                    let mut jobs = lock_unpoisoned(&session.jobs);
                    if let Some(job) = jobs.get_mut(&id) {
                        job.out_pos = job.out_pos.max(new_out_pos);
                        job.err_pos = job.err_pos.max(new_err_pos);
                        if finished {
                            job.reported_finished = true;
                        }
                    }
                    if finished {
                        evict_old_finished_jobs(&mut jobs);
                    }
                }
                drop(_io);
                if finished {
                    self.spool.ack_job(id);
                }
                return Ok(CallToolResult::success(vec![ContentBlock::text(text)]));
            }

            let wait_slice =
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now()));
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(wait_slice) => {}
                () = ctx.ct.cancelled() => {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        "output wait cancelled; background job is still running",
                    )]));
                }
                _ = progress_tick.tick(), if progress_token.is_some() => {
                    if let Some(ref token) = progress_token {
                        let secs = wait_started.elapsed().as_secs_f64();
                        send_progress(
                            &ctx,
                            token,
                            secs,
                            format!("waiting for output from job {id} ({secs:.0}s)"),
                        ).await;
                    }
                }
            }
        }
    }

    #[tool(
        description = "Stop a background job and every program it started.",
        annotations(
            title = "Stop a Bash job (shill)",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_kill(
        &self,
        params: Parameters<KillArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) =
            reject_unknown_arguments("bash_kill", "session, id", &[], &args.other)
        {
            return Ok(refused);
        }
        let id = args.id.0;
        let session = self.session(&ctx, args.session.as_deref(), false)?;
        let (was_running, tree_opt, io_lock, snap) = {
            let mut jobs = lock_unpoisoned(&session.jobs);
            let Some(job) = jobs.get_mut(&id) else {
                return Ok(unknown_job(id, &jobs));
            };
            // Mark killed BEFORE removing so monitor_background_job does not race to unlink files.
            job.killed = true;
            let was_running = job.is_running();
            let tree_opt = job.tree.take();
            let io_lock = Arc::clone(&job.io_lock);
            let snap = JobReadSnapshot {
                command: job.command.clone(),
                started: job.started,
                out: job.out.clone(),
                err: job.err.clone(),
                out_pos: job.out_pos,
                err_pos: job.err_pos,
                finished: job.finished,
            };
            job.done.notify_waiters();
            jobs.remove(&id);
            (was_running, tree_opt, io_lock, snap)
        };
        if let Some(tree) = tree_opt {
            tree.kill();
            // Wait briefly via Job Object completion port until processes release out/err handles.
            let _ = tokio::task::spawn_blocking(move || {
                tree.wait_empty_for(Duration::from_millis(500))
            })
            .await;
        }
        self.spool.record_killed(id);
        session.job_notify.notify_waiters();

        // Wait for any in-flight `bash_output`/`bash_wait` read on this job to finish before
        // reading the tail and unlinking the output files.
        let _io = io_lock.lock().await;
        let out_rm = snap.out.clone();
        let err_rm = snap.err.clone();
        let mut text = tokio::task::spawn_blocking(move || {
            let mut out_pos = snap.out_pos;
            let mut err_pos = snap.err_pos;
            format_job_new_output(
                &snap.command,
                snap.started,
                snap.finished,
                &snap.out,
                &snap.err,
                &mut out_pos,
                &mut err_pos,
            )
        })
        .await
        .unwrap_or_default();

        text.push_str(if was_running {
            "\n(stopped)"
        } else {
            "\n(it had already ended)"
        });
        let _ = std::fs::remove_file(&out_rm);
        let _ = std::fs::remove_file(&err_rm);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

struct JobReadSnapshot {
    command: String,
    started: Instant,
    out: PathBuf,
    err: PathBuf,
    out_pos: u64,
    err_pos: u64,
    finished: Option<FinishedInfo>,
}

impl Server {
    #[allow(deprecated, reason = "roots are what clients offer today")]
    async fn settle_cwd(&self, ctx: &RequestContext<RoleServer>) {
        self.cwd_settled
            .get_or_init(|| async {
                let offers_roots = ctx
                    .peer
                    .peer_info()
                    .is_some_and(|info| info.capabilities.roots.is_some());
                if offers_roots {
                    let roots =
                        tokio::time::timeout(Duration::from_secs(3), ctx.peer.list_roots()).await;
                    if let Ok(Ok(result)) = roots
                        && let Some(dir) = result.roots.iter().find_map(|r| file_uri_path(&r.uri))
                        && dir.is_dir()
                    {
                        self.update_initial_cwd(&dir, None);
                        return;
                    }
                }
                let cur_cwd = self.default_session.current_snapshot().cwd.clone();
                if is_no_projects_dir(&cur_cwd)
                    && let Some(home) =
                        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
                {
                    let home = PathBuf::from(home);
                    let note = format!(
                        "(shill: the client started this server in {}, which is no project's \
                         folder, so commands start in {}; cd to the project, or set \
                         SHILL_MCP_ROOT)\n",
                        display_path(&cur_cwd),
                        display_path(&home)
                    );
                    self.update_initial_cwd(&home, Some(note));
                }
            })
            .await;
    }

    fn update_initial_cwd(&self, new_cwd: &Path, note: Option<String>) {
        if let Some(n) = note {
            *lock_unpoisoned(&self.startup_note) = Some(n);
        }
        let rev = self.next_rev.fetch_add(1, Ordering::Relaxed);
        let mut guard = self
            .default_session
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let updated = Arc::new(SessionSnapshot {
            rev,
            cwd: new_cwd.to_path_buf(),
            env: guard.env.clone(),
            state: guard.state.clone(),
            defined_commands: guard.defined_commands.clone(),
        });
        *self.initial.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(&updated);
        *guard = updated;
        drop(guard);
        self.spool.set_cwd(new_cwd);
    }

    fn spawn_warm_worker(&self, snap: &SessionSnapshot) -> std::io::Result<WarmWorker> {
        let mut cmd = tokio::process::Command::new(&self.shell);
        cmd.arg(WORKER_ARG);
        // Spawn in the server's own temp dir so idle workers never pin a user directory
        // (allowing `cd .. && rm -rf dir` to succeed on Windows).
        cmd.current_dir(&self.dir);
        cmd.env_clear();
        for (k, v) in &snap.env {
            if !matches!(k.as_str(), "PWD" | "SHLVL" | "_") {
                cmd.env(k, v);
            }
        }
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::null());
        cmd.kill_on_drop(false);
        let (mut child, tree) = tree::spawn_strict(&mut cmd)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("worker stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("worker stdout unavailable"))?;
        // Force initial sync on first request so the worker sets `snap.cwd` and `snap.state`.
        Ok(WarmWorker {
            child,
            tree: Arc::new(tree),
            stdin: Some(stdin),
            stdout: tokio::io::BufReader::new(stdout).lines(),
            synced_rev: 0,
        })
    }

    async fn acquire_isolated_worker(&self, snap: &SessionSnapshot) -> std::io::Result<WarmWorker> {
        if let Some(worker) = self.isolated_pool.lock().await.pop() {
            return Ok(worker);
        }
        self.spawn_warm_worker(snap)
    }

    async fn release_isolated_worker(&self, mut worker: WarmWorker) {
        let mut pool = self.isolated_pool.lock().await;
        if pool.len() < MAX_ISOLATED_WORKERS {
            pool.push(worker);
        } else {
            drop(pool);
            drop(worker.stdin.take());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_on_worker(
        &self,
        session: &Arc<Session>,
        worker: &mut WarmWorker,
        snap: &SessionSnapshot,
        args: &BashArgs,
        effective_cwd: &Path,
        isolated: bool,
        hard_timeout: Option<Duration>,
        note: String,
        ctx: &RequestContext<RoleServer>,
    ) -> Result<(CallToolResult, bool), ErrorData> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let files = Files::new(session.output_dir(self), n);
        let needs_sync = worker.synced_rev != snap.rev;
        let sync = needs_sync.then(|| WorkerSync {
            cwd: display_path(&snap.cwd),
            env: snap.env.clone(),
            state: snap.state.clone(),
        });
        let req = WorkerRequest {
            command: args.command.clone(),
            cwd: isolated.then(|| display_path(effective_cwd)),
            sync,
            out_path: display_path(&files.out),
            err_path: display_path(&files.err),
            isolated,
            capture_state: !isolated,
        };

        let mut payload = serde_json::to_string(&req)
            .map_err(|e| ErrorData::internal_error(format!("shill: {e}"), None))?;
        payload.push('\n');

        if ctx.ct.is_cancelled() {
            return Ok((cancelled_before_dispatch(), true));
        }
        let started = Instant::now();
        // If a pooled worker died while idle, transparently respawn once and retry.
        let write_ok = if let Some(ref mut stdin) = worker.stdin {
            stdin.write_all(payload.as_bytes()).await.is_ok() && stdin.flush().await.is_ok()
        } else {
            false
        };
        if !write_ok {
            worker.tree.kill();
            *worker = self.spawn_warm_worker(snap).map_err(|e| io_error(&e))?;
            let retry_req = WorkerRequest {
                sync: Some(WorkerSync {
                    cwd: display_path(&snap.cwd),
                    env: snap.env.clone(),
                    state: snap.state.clone(),
                }),
                ..req
            };
            payload = serde_json::to_string(&retry_req)
                .map_err(|e| ErrorData::internal_error(format!("shill: {e}"), None))?;
            payload.push('\n');
            let stdin = worker
                .stdin
                .as_mut()
                .ok_or_else(|| io_error(&std::io::Error::other("worker stdin unavailable")))?;
            stdin
                .write_all(payload.as_bytes())
                .await
                .map_err(|e| io_error(&e))?;
            stdin.flush().await.map_err(|e| io_error(&e))?;
        }

        let wait_deadline = match (args.wait_ms, hard_timeout) {
            (Some(w), _) => Some(started + Duration::from_millis(w.clamp(1, MAX_TIMEOUT_MS))),
            (None, Some(_)) => None,
            (None, None) => Some(started + Duration::from_millis(DEFAULT_WAIT_MS)),
        };
        let hard_deadline = hard_timeout.map(|d| started + d);
        let progress_token = ctx.meta.get_progress_token();
        let mut progress_tick = progress_interval();

        // Only detach once there is capacity. While waiting for a slot, keep
        // servicing completion, cancellation, progress, and the hard deadline.
        let promotion = async {
            wait_until(wait_deadline).await;
            match &self.background_slots {
                Some(slots) if !args.is_daemon => Arc::clone(slots).acquire_owned().await.ok(),
                _ => None,
            }
        };
        tokio::pin!(promotion);
        let hard_stop = wait_until(hard_deadline);
        tokio::pin!(hard_stop);
        let outcome = loop {
            tokio::select! {
                line_res = worker.stdout.next_line() => {
                    match line_res {
                        Ok(Some(line)) => {
                            if let Ok(resp) = serde_json::from_str::<WorkerResponse>(&line) {
                                break WorkerOutcome::Completed(resp);
                            }
                            // Stray/malformed stdout line: terminate worker so we never hang.
                            worker.tree.kill();
                            break WorkerOutcome::WorkerExited;
                        }
                        Ok(None) | Err(_) => break WorkerOutcome::WorkerExited,
                    }
                }
                () = &mut hard_stop => break WorkerOutcome::TimedOut,
                slot = &mut promotion => {
                    if hard_deadline.is_some_and(|d| Instant::now() >= d) {
                        break WorkerOutcome::TimedOut;
                    }
                    break WorkerOutcome::Backgrounded(slot);
                }
                () = ctx.ct.cancelled() => break WorkerOutcome::Cancelled,
                _ = progress_tick.tick(), if progress_token.is_some() => {
                    if let Some(ref token) = progress_token {
                        let secs = started.elapsed().as_secs_f64();
                        send_progress(ctx, token, secs, format!("running ({secs:.0}s)")).await;
                    }
                }
            }
        };

        if let WorkerOutcome::Backgrounded(slot) = outcome {
            let secs = started.elapsed().as_secs_f64();
            let mut out_pos = 0;
            let mut err_pos = 0;
            let (out, _) = read_stream(&files.out, &mut out_pos, false);
            let (err, _) = read_stream(&files.err, &mut err_pos, true);

            let dummy = self.spawn_warm_worker(snap).ok();
            let (detached_child, detached_tree, detached_stdout) = match dummy {
                Some(replacement) => {
                    let mut old = std::mem::replace(worker, replacement);
                    // Drop stdin handle so the detached worker exits right after its command ends.
                    drop(old.stdin.take());
                    (old.child, old.tree, Some(old.stdout))
                }
                None => {
                    return Err(ErrorData::internal_error(
                        "shill: failed to spawn replacement worker during background promotion",
                        None,
                    ));
                }
            };
            let id = self.register_background_job(
                session,
                BackgroundJobSpec {
                    slot,
                    child: Some(detached_child),
                    worker_stdout: detached_stdout,
                    tree: detached_tree,
                    command: args.command.clone(),
                    cwd: display_path(effective_cwd),
                    is_daemon: args.is_daemon,
                    started,
                    files,
                    out_pos,
                    err_pos,
                    hard_deadline,
                },
            );
            let footer = format!(
                "still running as background job {id} (after {secs:.1} s); wait with bash_wait, \
                 read with bash_output (id {id}), or stop with bash_kill"
            );
            let mut text = note;
            text.push_str(&report(&out, &err, &footer));
            return Ok((
                CallToolResult::success(vec![ContentBlock::text(text)]),
                true,
            ));
        }

        let (ended, mut reusable, final_cwd) = match outcome {
            WorkerOutcome::Completed(resp) => {
                if let Some(err_msg) = resp.error {
                    files.remove(false, false);
                    return Ok((
                        CallToolResult::error(vec![ContentBlock::text(err_msg)]),
                        true,
                    ));
                }
                let mut final_cwd = effective_cwd.to_path_buf();
                if !isolated {
                    let new_cwd = PathBuf::from(&resp.cwd);
                    let valid_cwd = if new_cwd.is_dir() {
                        final_cwd.clone_from(&new_cwd);
                        new_cwd
                    } else {
                        snap.cwd.clone()
                    };
                    let new_env = resp.env.unwrap_or_else(|| snap.env.clone());
                    let new_state = resp.state.unwrap_or_else(|| snap.state.clone());
                    let new_defs: HashSet<String> = resp.defined_commands.map_or_else(
                        || snap.defined_commands.clone(),
                        |v| v.into_iter().collect(),
                    );
                    let changed = valid_cwd != snap.cwd
                        || new_env != snap.env
                        || new_state != snap.state
                        || new_defs != snap.defined_commands;
                    if changed {
                        let rev = self.next_rev.fetch_add(1, Ordering::Relaxed);
                        worker.synced_rev = rev;
                        {
                            let mut guard =
                                session.snapshot.write().unwrap_or_else(|e| e.into_inner());
                            *guard = Arc::new(SessionSnapshot {
                                rev,
                                cwd: valid_cwd.clone(),
                                env: new_env,
                                state: new_state,
                                defined_commands: new_defs,
                            });
                        }
                        if session.name.is_none() {
                            self.spool.set_cwd(&valid_cwd);
                        }
                    } else {
                        worker.synced_rev = snap.rev;
                    }
                } else {
                    worker.synced_rev = snap.rev;
                }
                (Ended::Exited(Some(resp.exit_code)), true, final_cwd)
            }
            WorkerOutcome::WorkerExited => {
                // Worker exited (e.g., `exec` replacement or crash). Bound the wait by
                // hard_deadline and cancellation so a replaced Unix `exec` cannot bypass them.
                let sleep_fut = async {
                    match hard_deadline {
                        Some(d) => {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                let wait_outcome = tokio::select! {
                    status = worker.child.wait() => {
                        Ended::Exited(status.ok().and_then(|s| s.code()))
                    }
                    () = sleep_fut => {
                        worker.tree.kill();
                        let _ = tokio::time::timeout(Duration::from_secs(5), worker.child.wait()).await;
                        Ended::TimedOut
                    }
                    () = ctx.ct.cancelled() => {
                        worker.tree.kill();
                        let _ = tokio::time::timeout(Duration::from_secs(5), worker.child.wait()).await;
                        Ended::Cancelled
                    }
                };
                (wait_outcome, false, effective_cwd.to_path_buf())
            }
            WorkerOutcome::TimedOut => {
                worker.tree.kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), worker.child.wait()).await;
                (Ended::TimedOut, false, effective_cwd.to_path_buf())
            }
            WorkerOutcome::Cancelled => {
                worker.tree.kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), worker.child.wait()).await;
                (Ended::Cancelled, false, effective_cwd.to_path_buf())
            }
            WorkerOutcome::Backgrounded(_) => unreachable!(),
        };

        let secs = started.elapsed().as_secs_f64();
        let mut out_len_read = 0;
        let mut err_len_read = 0;
        let (out, out_cut) = read_stream(&files.out, &mut out_len_read, false);
        let (err, err_cut) = read_stream(&files.err, &mut err_len_read, true);
        let footer = match ended {
            Ended::Exited(code) => format!(
                "exit {} · cwd {} · {secs:.1} s",
                code.map_or_else(|| "?".into(), |c| c.to_string()),
                display_path(&final_cwd)
            ),
            Ended::TimedOut => {
                let effective_ms = hard_timeout.map_or(DEFAULT_WAIT_MS, |d| {
                    u64::try_from(d.as_millis()).unwrap_or(MAX_TIMEOUT_MS)
                });
                format!(
                    "stopped after {secs:.1} s (timeout_ms {effective_ms}), with the programs it \
                     started; for something long-running use run_in_background or wait_ms"
                )
            }
            Ended::Cancelled => "cancelled; the command was stopped".into(),
        };
        let mut text = note;
        text.push_str(&report(&out, &err, &footer));

        // On Windows, a clean warm worker has exactly 1 process in its Job Object (itself).
        // If `remaining() > 1`, the command left surviving descendants (e.g., `start /b ping`).
        // Retire this worker so its Job Object isolates ONLY those daemons, and adopt it!
        let leftover_threshold = if reusable && cfg!(windows) { 1 } else { 0 };
        let has_leftovers =
            matches!(ended, Ended::Exited(_)) && worker.tree.remaining() > leftover_threshold;

        if has_leftovers {
            let adopted_tree = Arc::clone(&worker.tree);
            if reusable {
                // Drop the actual stdin pipe handle so the worker sees immediate EOF and exits
                // in <1 ms instead of staying alive inside `adopted_tree`.
                drop(worker.stdin.take());
                let _ = tokio::time::timeout(Duration::from_secs(2), worker.child.wait()).await;
            }
            reusable = false;
            let left = adopted_tree.remaining();
            if left > 0 {
                let names = adopted_tree.remaining_names();
                // Initialize cursors from bytes ALREADY returned in `text` (no gap!).
                let id = self.register_background_job(
                    session,
                    BackgroundJobSpec {
                        slot: None,
                        child: None,
                        worker_stdout: None,
                        tree: adopted_tree,
                        command: args.command.clone(),
                        cwd: display_path(&final_cwd),
                        is_daemon: true,
                        started,
                        files,
                        out_pos: out_len_read,
                        err_pos: err_len_read,
                        hard_deadline: None,
                    },
                );
                let who = if names.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", names.join(", "))
                };
                let _ = write!(
                    text,
                    "\n{left} program(s) it started are still running{who}: background job {id} \
                     (tracked as daemon; bash_output/bash_kill to inspect or stop; ends with this \
                     session)."
                );
            } else {
                files.remove(out_cut, err_cut);
            }
        } else {
            files.remove(out_cut, err_cut);
        }

        Ok((
            CallToolResult::success(vec![ContentBlock::text(text)]),
            reusable,
        ))
    }

    async fn start_job(
        &self,
        session: &Arc<Session>,
        ctx: &RequestContext<RoleServer>,
        command: &str,
        cwd_override: Option<&str>,
        is_daemon: bool,
        hard_timeout: Option<Duration>,
    ) -> Result<CallToolResult, ErrorData> {
        let snap = session.current_snapshot();
        let effective_cwd = match cwd_override {
            Some(raw) => match resolve_cwd_override(&snap.cwd, raw) {
                Ok(dir) => dir,
                Err(msg) => return Ok(CallToolResult::error(vec![ContentBlock::text(msg)])),
            },
            None => snap.cwd.clone(),
        };
        let note = self.take_startup_note();

        let queued = Instant::now();
        let _dispatch = tokio::select! {
            biased;
            () = ctx.ct.cancelled() => return Ok(cancelled_before_dispatch()),
            permit = self.background_dispatch.acquire() =>
                permit.map_err(|_| ErrorData::internal_error("shill: dispatch closed", None))?,
        };
        let _sample = self.sample(
            queued,
            "background_dispatch",
            BACKGROUND_DISPATCH,
            self.background_dispatch.available_permits(),
        );
        let slot = if let Some(slots) = &self.background_slots
            && !is_daemon
        {
            let Ok(slot) = Arc::clone(slots).try_acquire_owned() else {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "SHILL_MAX_BACKGROUND_JOBS reached; wait for a job to finish before retrying",
                )]));
            };
            Some(slot)
        } else {
            None
        };
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let files = Files::new(session.output_dir(self), n);
        let cwd_str = display_path(&effective_cwd);
        let mut worker = self
            .acquire_isolated_worker(&snap)
            .await
            .map_err(|e| io_error(&e))?;
        let req = WorkerRequest {
            command: command.to_owned(),
            cwd: Some(cwd_str.clone()),
            sync: (worker.synced_rev != snap.rev).then(|| WorkerSync {
                cwd: display_path(&snap.cwd),
                env: snap.env.clone(),
                state: snap.state.clone(),
            }),
            out_path: display_path(&files.out),
            err_path: display_path(&files.err),
            isolated: true,
            capture_state: false,
        };
        let mut payload = serde_json::to_string(&req)
            .map_err(|e| ErrorData::internal_error(format!("shill: {e}"), None))?;
        payload.push('\n');
        if ctx.ct.is_cancelled() {
            return Ok(cancelled_before_dispatch());
        }
        let started = Instant::now();
        let hard_deadline = hard_timeout.map(|d| started + d);
        let write_ok = if let Some(ref mut stdin) = worker.stdin {
            stdin.write_all(payload.as_bytes()).await.is_ok() && stdin.flush().await.is_ok()
        } else {
            false
        };
        if !write_ok {
            worker.tree.kill();
            worker = self.spawn_warm_worker(&snap).map_err(|e| io_error(&e))?;
            let retry_req = WorkerRequest {
                sync: Some(WorkerSync {
                    cwd: display_path(&snap.cwd),
                    env: snap.env.clone(),
                    state: snap.state.clone(),
                }),
                ..req
            };
            payload = serde_json::to_string(&retry_req)
                .map_err(|e| ErrorData::internal_error(format!("shill: {e}"), None))?;
            payload.push('\n');
            let stdin = worker
                .stdin
                .as_mut()
                .ok_or_else(|| io_error(&std::io::Error::other("worker stdin unavailable")))?;
            stdin
                .write_all(payload.as_bytes())
                .await
                .map_err(|e| io_error(&e))?;
            stdin.flush().await.map_err(|e| io_error(&e))?;
        }
        // Drop stdin handle immediately so the worker exits cleanly as soon as this background job finishes.
        // Keep stdout open so monitor_background_job reads the exact command exit code.
        drop(worker.stdin.take());
        let pid = worker.child.id().unwrap_or(0);
        let id = self.register_background_job(
            session,
            BackgroundJobSpec {
                slot,
                child: Some(worker.child),
                worker_stdout: Some(worker.stdout),
                tree: worker.tree,
                command: command.to_owned(),
                cwd: cwd_str.clone(),
                is_daemon,
                started,
                files,
                out_pos: 0,
                err_pos: 0,
                hard_deadline,
            },
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{note}started background job {id} (pid {pid}) in {cwd_str}; wait with bash_wait, \
             read output with bash_output (id {id}), stop with bash_kill"
        ))]))
    }

    fn register_background_job(&self, session: &Arc<Session>, spec: BackgroundJobSpec) -> u32 {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            tree: Some(Arc::clone(&spec.tree)),
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            done: Arc::default(),
            command: spec.command.clone(),
            is_daemon: spec.is_daemon,
            started: spec.started,
            out: spec.files.out.clone(),
            err: spec.files.err.clone(),
            out_pos: spec.out_pos,
            err_pos: spec.err_pos,
            finished: None,
            finished_at: None,
            reported_finished: false,
            killed: false,
        };
        lock_unpoisoned(&session.jobs).insert(id, job);
        self.spool.record_started(ActiveJobRecord {
            session: session.name.clone(),
            id,
            command: spec.command.clone(),
            cwd: spec.cwd.clone(),
            is_daemon: spec.is_daemon,
            started_unix_ms: unix_ms_now(),
        });

        tokio::spawn(monitor_background_job(
            id,
            spec,
            Arc::clone(session),
            self.clone(),
        ));
        id
    }
}

enum WorkerOutcome {
    Completed(WorkerResponse),
    WorkerExited,
    Backgrounded(Option<tokio::sync::OwnedSemaphorePermit>),
    TimedOut,
    Cancelled,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    async fn on_custom_request(
        &self,
        request: rmcp::model::CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CustomResult, ErrorData> {
        let open = match request.method.as_str() {
            "codex/connection/open" => true,
            "codex/connection/release" => false,
            _ => {
                return Err(ErrorData::new(
                    rmcp::model::ErrorCode::METHOD_NOT_FOUND,
                    request.method,
                    None,
                ));
            }
        };
        let id = request
            .params
            .as_ref()
            .and_then(|p| p.get("leaseId"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 128)
            .ok_or_else(|| ErrorData::invalid_params("expected nonempty leaseId", None))?;
        if open {
            self.settle_cwd(&ctx).await;
            let mut leases = lock_unpoisoned(&self.leases);
            if !leases.contains_key(id) {
                let initial = self.initial.read().unwrap_or_else(|e| e.into_inner());
                let mut session = Session::new(Arc::clone(&initial), Some(id.to_owned()));
                let dir = self.dir.join(format!(
                    "lease-{}",
                    self.next.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir(&dir).map_err(|e| io_error(&e))?;
                session.lease_dir = Some(dir);
                leases.insert(id.to_owned(), Arc::new(session));
            }
        } else {
            let removed = lock_unpoisoned(&self.leases).remove(id);
            if let Some(session) = removed {
                session.released.send_replace(true);
                // Drain dispatch and adoption before removing jobs. In-flight calls
                // observe release even while blocked on worker capacity.
                let _guard = session.dispatch.write().await;
                if let Some(worker) = session.worker.lock().await.take() {
                    worker.tree.kill();
                }
                let jobs = std::mem::take(&mut *lock_unpoisoned(&session.jobs));
                for job in jobs.values() {
                    if let Some(tree) = &job.tree {
                        tree.kill();
                    }
                    job.done.notify_waiters();
                }
                session.job_notify.notify_waiters();
                self.spool.release_jobs(&jobs.keys().copied().collect());
            }
        }
        Ok(rmcp::model::CustomResult::new(serde_json::json!({})))
    }

    fn get_info(&self) -> ServerConfig {
        let mut capabilities = ServerCapabilities::builder().enable_tools().build();
        capabilities.extensions =
            Some([("codex/connection-lease".to_owned(), Default::default())].into());
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new("shill", env!("CARGO_PKG_VERSION")))
            .with_instructions(self.instructions.clone())
    }
}

struct BackgroundJobSpec {
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    child: Option<tokio::process::Child>,
    worker_stdout: Option<tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>>,
    tree: Arc<tree::Tree>,
    command: String,
    cwd: String,
    is_daemon: bool,
    started: Instant,
    files: Files,
    out_pos: u64,
    err_pos: u64,
    hard_deadline: Option<Instant>,
}

async fn monitor_background_job(
    id: u32,
    spec: BackgroundJobSpec,
    session: Arc<Session>,
    server: Server,
) {
    let BackgroundJobSpec {
        slot,
        child,
        worker_stdout,
        tree,
        command,
        cwd,
        is_daemon,
        started,
        files,
        hard_deadline,
        ..
    } = spec;
    let out_path = files.out.clone();
    let err_path = files.err.clone();
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;
    let mut worker_error: Option<String> = None;

    let mut worker_replied = false;
    if let Some(mut lines) = worker_stdout {
        let line_res = match hard_deadline {
            Some(d) => {
                tokio::select! {
                    r = lines.next_line() => Some(r),
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(d)) => None,
                }
            }
            None => Some(lines.next_line().await),
        };
        match line_res {
            Some(Ok(Some(line))) => {
                if let Ok(resp) = serde_json::from_str::<WorkerResponse>(&line) {
                    worker_replied = true;
                    exit_code = Some(resp.exit_code);
                    worker_error = resp.error;
                }
            }
            Some(_) => {}
            None => {
                timed_out = true;
                tree.kill();
            }
        }
    }

    if let Some(mut child) = child {
        let wait_res = if timed_out {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            None
        } else {
            match hard_deadline {
                Some(d) => {
                    tokio::select! {
                        s = child.wait() => Some(s),
                        () = tokio::time::sleep_until(tokio::time::Instant::from_std(d)) => None,
                    }
                }
                None => Some(child.wait().await),
            }
        };
        match wait_res {
            Some(Ok(status)) => {
                if exit_code.is_none() {
                    exit_code = status.code();
                }
            }
            Some(Err(_)) => {}
            None if !timed_out => {
                timed_out = true;
                tree.kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            }
            None => {}
        }
    }

    // A normal background command can leave a compiler helper behind just
    // like a foreground command. Keep the original logs with the command and
    // give the remaining tree its own killable daemon ID. Explicit daemons
    // and hard deadlines continue to cover the lifetime of the whole tree.
    let daemon_id = if worker_replied
        && !is_daemon
        && hard_deadline.is_none()
        && tree.remaining() > 0
        && lock_unpoisoned(&session.jobs).contains_key(&id)
    {
        let _dispatch = session.dispatch.read().await;
        if *session.released.borrow() {
            return;
        }
        let names = tree.remaining_names().join(", ");
        Some(server.register_background_job(
            &session,
            BackgroundJobSpec {
                slot: None,
                child: None,
                worker_stdout: None,
                tree: Arc::clone(&tree),
                command: format!("descendants of job {id} ({names})"),
                cwd: cwd.clone(),
                is_daemon: true,
                started: Instant::now(),
                files: Files::new(
                    session.output_dir(&server),
                    server.next.fetch_add(1, Ordering::Relaxed),
                ),
                out_pos: 0,
                err_pos: 0,
                hard_deadline: None,
            },
        ))
    } else {
        None
    };
    while daemon_id.is_none() && tree.remaining() > 0 {
        if let Some(d) = hard_deadline
            && Instant::now() >= d
        {
            timed_out = true;
            tree.kill();
            break;
        }
        // Stop waiting if the job was explicitly killed/removed by `bash_kill`.
        if !lock_unpoisoned(&session.jobs).contains_key(&id) {
            // `bash_kill` owns deleting `out` and `err`; only remove non-output scratch files.
            files.remove(true, true);
            return;
        }
        let slice = match hard_deadline {
            Some(d) => d
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2)),
            None => Duration::from_secs(2),
        };
        if slice.is_zero() {
            continue;
        }
        let t = Arc::clone(&tree);
        let empty = tokio::task::spawn_blocking(move || t.wait_empty_for(slice))
            .await
            .unwrap_or(false);
        if empty {
            break;
        }
    }

    drop(slot);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    files.remove(true, true);

    if !lock_unpoisoned(&session.jobs).contains_key(&id) {
        session.job_notify.notify_waiters();
        return;
    }

    let output_tail = tokio::task::spawn_blocking(move || {
        if let Some(msg) = worker_error
            && !msg.is_empty()
            && let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&err_path)
        {
            let _ = std::io::Write::write_all(&mut f, msg.as_bytes());
            if !msg.ends_with('\n') {
                let _ = std::io::Write::write_all(&mut f, b"\n");
            }
        }
        read_spool_tail(&out_path, &err_path)
    })
    .await
    .unwrap_or_default();

    // Release waits for completion publication before clearing the lease from the spool.
    let _dispatch = session.dispatch.read().await;
    let still_present = lock_unpoisoned(&session.jobs).contains_key(&id);
    if still_present {
        // Publish to spool BEFORE setting `job.finished` so a concurrent `bash_wait` /
        // `bash_output` cannot race ahead of `record_completed`.
        server.spool.record_completed(CompletedJobInput {
            id,
            command,
            cwd,
            is_daemon,
            exit_code,
            duration_ms,
            output_tail,
        });
        let mut jobs = lock_unpoisoned(&session.jobs);
        if let Some(job) = jobs.get_mut(&id) {
            job.finished = Some(FinishedInfo {
                exit_code,
                timed_out,
                duration_ms,
                daemon_id,
            });
            job.finished_at = Some(Instant::now());
            // Any adopted descendants now have their own job entry.
            job.tree = None;
            job.done.notify_waiters();
        }
    }
    session.job_notify.notify_waiters();
}

/// Removes temp directories left behind by previous `shill --mcp` servers whose PIDs
/// have exited (skips the `events` spool dir and any still-alive server PID).
fn sweep_dead_server_dirs(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == "events" {
            continue;
        }
        let pid_str = name.split('-').next().unwrap_or("");
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid != std::process::id() && !pid_alive(pid) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Evicts the oldest already-reported finished jobs beyond `MAX_FINISHED_JOBS` and deletes
/// their output files so long-running sessions stay bounded in memory and disk usage.
fn evict_old_finished_jobs(jobs: &mut HashMap<u32, Job>) {
    let mut finished_reported: Vec<(u32, Instant)> = jobs
        .iter()
        .filter_map(|(&id, j)| {
            if j.reported_finished && j.finished.is_some() {
                Some((id, j.finished_at.unwrap_or(j.started)))
            } else {
                None
            }
        })
        .collect();
    if finished_reported.len() <= MAX_FINISHED_JOBS {
        return;
    }
    finished_reported.sort_by_key(|&(_, t)| t);
    let to_drop = finished_reported.len() - MAX_FINISHED_JOBS;
    for (id, _) in finished_reported.into_iter().take(to_drop) {
        if let Some(old) = jobs.remove(&id) {
            let _ = std::fs::remove_file(&old.out);
            let _ = std::fs::remove_file(&old.err);
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

fn progress_interval() -> tokio::time::Interval {
    let period = Duration::from_secs(PROGRESS_INTERVAL_SECS);
    // Start at `now + period` synchronously instead of calling `interval().tick().await`,
    // which aligned to Windows' 15.6 ms timer quantum on every single tool call.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

async fn send_progress(
    ctx: &RequestContext<RoleServer>,
    token: &ProgressToken,
    secs: f64,
    message: String,
) {
    let _ = ctx
        .peer
        .notify_progress(ProgressNotificationParam::new(token.clone(), secs).with_message(message))
        .await;
}

enum Ended {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
}

struct Files {
    out: PathBuf,
    err: PathBuf,
}

impl Files {
    fn new(dir: &Path, n: u32) -> Self {
        Self {
            out: dir.join(format!("{n}.out")),
            err: dir.join(format!("{n}.err")),
        }
    }

    fn remove(&self, keep_out: bool, keep_err: bool) {
        if !keep_out {
            let _ = std::fs::remove_file(&self.out);
        }
        if !keep_err {
            let _ = std::fs::remove_file(&self.err);
        }
    }
}

#[cfg(test)]
fn single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let mut bytes = Vec::with_capacity(rest.len());
    let mut it = rest.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex: String = [it.next()?, it.next()?]
                .iter()
                .map(|&c| c as char)
                .collect();
            bytes.push(u8::from_str_radix(&hex, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    let b = decoded.as_bytes();
    let path = if b.len() > 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &decoded[1..]
    } else {
        &decoded
    };
    Some(PathBuf::from(path))
}

fn is_no_projects_dir(dir: &Path) -> bool {
    is_no_projects_dir_with(dir, &client_dirs())
}

fn is_no_projects_dir_with(dir: &Path, client_dirs: &[PathBuf]) -> bool {
    let var = |v: &str| std::env::var_os(v).map(|p| normalize_path(Path::new(&p)));
    let under =
        |dir: &str, p: &str| !p.is_empty() && (dir == p || dir.starts_with(&format!("{p}/")));
    let dir = normalize_path(dir);
    let system = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| var(v))
        .any(|p| under(&dir, &p));
    let client = client_dirs
        .iter()
        .map(|p| normalize_path(p))
        .any(|p| under(&dir, &p));
    let temp = ["TEMP", "TMP"]
        .iter()
        .filter_map(|v| var(v))
        .any(|p| under(&dir, &p));
    let root = dir == "/" || (dir.len() == 2 && dir.ends_with(':'));
    ((system || client) && !temp) || root
}

fn client_dirs() -> Vec<PathBuf> {
    client_dirs_of(ancestor_exes())
}

fn client_dirs_of(exes: Vec<PathBuf>) -> Vec<PathBuf> {
    exes.into_iter()
        .filter_map(|exe| {
            let dir = exe.parent()?;
            let versioned = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("app-"));
            Some(
                if versioned {
                    dir.parent().unwrap_or(dir)
                } else {
                    dir
                }
                .to_path_buf(),
            )
        })
        .collect()
}

#[cfg(windows)]
fn ancestor_exes() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    let mut parents = HashMap::new();
    // SAFETY: a snapshot walked with a correctly sized entry, then closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return vec![];
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0);
        let mut ok = Process32FirstW(snap, &raw mut e);
        while ok != 0 {
            parents.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap, &raw mut e);
        }
        CloseHandle(snap);
    }
    let mut out = vec![];
    let mut pid = std::process::id();
    for _ in 0..4 {
        let Some(&parent) = parents.get(&pid) else {
            break;
        };
        if parent == 0 || parent == pid {
            break;
        }
        // SAFETY: the handle is checked and closed; the buffer's size is passed in.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, parent);
            if !h.is_null() {
                let mut buf = vec![0u16; 32768];
                let mut len = u32::try_from(buf.len()).unwrap_or(0);
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
                    != 0
                {
                    buf.truncate(len as usize);
                    out.push(PathBuf::from(std::ffi::OsString::from_wide(&buf)));
                }
                CloseHandle(h);
            }
        }
        pid = parent;
    }
    out
}

#[cfg(not(windows))]
const fn ancestor_exes() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
fn parse_env(bytes: &[u8]) -> Vec<(String, String)> {
    // Byte-safe split handles both Windows `=C:=...` hidden entries and multibyte UTF-8 keys.
    bytes
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let rest = entry.get(1..)?;
            let eq = rest.iter().position(|&b| b == b'=')? + 1;
            let k = String::from_utf8_lossy(&entry[..eq]).into_owned();
            let v = String::from_utf8_lossy(&entry[eq + 1..]).into_owned();
            Some((k, v))
        })
        .collect()
}

fn clean_output(bytes: &[u8], is_stderr: bool) -> String {
    let decoded = brush_core::text::decode_output(bytes);
    let plain = if decoded.contains('\x1b') {
        strip_ansi(&decoded)
    } else {
        decoded
    };
    let normalized = if plain.contains("\r\n") {
        plain.replace("\r\n", "\n")
    } else {
        plain
    };
    if is_stderr {
        without_java_note(&normalized)
    } else {
        normalized
    }
}

fn resolve_cwd_override(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("`cwd` cannot be empty".into());
    }
    let mapped = {
        #[cfg(windows)]
        {
            brush_core::sys::fs::map_shell_path(Path::new(trimmed))
                .unwrap_or_else(|| PathBuf::from(trimmed))
        }
        #[cfg(not(windows))]
        {
            PathBuf::from(trimmed)
        }
    };
    let resolved = if mapped.is_absolute() {
        mapped
    } else {
        base.join(mapped)
    };
    if !resolved.is_dir() {
        return Err(format!(
            "`cwd` does not exist or is not a directory: {}",
            display_path(&resolved)
        ));
    }
    Ok(resolved)
}

/// Conservative classifier for single-line read-only commands that cannot mutate shell
/// session state or project files, so parallel MCP calls can run concurrently without
/// serializing behind the session lock.
#[cfg(test)]
fn is_parallel_safe_readonly(command: &str) -> bool {
    is_parallel_safe_readonly_with_defs(command, &HashSet::new())
}

fn is_parallel_safe_readonly_with_defs(command: &str, defined_commands: &HashSet<String>) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '\r']) {
        return false;
    }
    let Some(segments) = split_simple_segments(trimmed) else {
        return false;
    };
    !segments.is_empty()
        && segments
            .iter()
            .all(|seg| is_readonly_segment(seg, defined_commands))
}

fn split_simple_segments(command: &str) -> Option<Vec<Vec<String>>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '"' && c == '\\' {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else if q == '"'
                && (c == '`' || (c == '$' && matches!(chars.peek(), Some('(' | '{'))))
            {
                // Reject command substitution and `${VAR:=val}` parameter assignments.
                return None;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
            }
            '\\' => {
                let next = chars.next()?;
                word.push(next);
                in_word = true;
            }
            ' ' | '\t' => {
                if in_word {
                    current.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '|' | '&' | ';' => {
                if in_word {
                    current.push(std::mem::take(&mut word));
                    in_word = false;
                }
                if c == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                } else if c == '&' {
                    if chars.peek() == Some(&'&') {
                        chars.next();
                    } else {
                        // Background `&` is not a simple read-only pipeline.
                        return None;
                    }
                }
                if current.is_empty() {
                    return None;
                }
                segments.push(std::mem::take(&mut current));
            }
            // Subshells, command substitution, process substitution, grouping, or comments.
            '(' | ')' | '{' | '}' | '`' | '#' => return None,
            '$' if matches!(chars.peek(), Some('(' | '{')) => return None,
            // Reject redirections except harmless `2>&1` and `2>/dev/null` handled below.
            '<' => return None,
            '>' => {
                if !in_word || word != "2" {
                    return None;
                }
                word.clear();
                in_word = false;
                let rest: String = chars.clone().collect();
                if rest.starts_with("&1") {
                    chars.next();
                    chars.next();
                } else if rest.starts_with("/dev/null") {
                    for _ in 0.."/dev/null".len() {
                        chars.next();
                    }
                } else {
                    return None;
                }
            }
            _ => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_word {
        current.push(word);
    }
    if !current.is_empty() {
        segments.push(current);
    }
    Some(segments)
}

fn is_readonly_segment(tokens: &[String], defined_commands: &HashSet<String>) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    // Reject inline assignments (`FOO=1 cmd`) or path-like executables we don't know.
    if first.contains('=') || first.contains(['/', '\\']) {
        return false;
    }
    // Reject commands shadowed by a session function or alias.
    if defined_commands.contains(first) {
        return false;
    }
    let cmd = first
        .strip_suffix(".exe")
        .unwrap_or(first)
        .to_ascii_lowercase();
    if defined_commands.contains(&cmd) {
        return false;
    }
    let args = &tokens[1..];
    match cmd.as_str() {
        "grep" | "egrep" | "fgrep" | "ls" | "eza" | "dir" | "cat" | "head" | "tail" | "wc"
        | "stat" | "file" | "which" | "pwd" | "echo" | "diff" | "cmp" | "jq" | "uniq" | "cut"
        | "tr" | "basename" | "dirname" | "realpath" | "md5sum" | "sha256sum" | "ps" | "pgrep"
        | "lsof" | "cygpath" | "uname" | "whoami" | "hostname" | "date" | "printenv" | "true"
        | "false" | "test" | "[" | "where" => true,
        "rg" => !args.iter().any(|a| a == "--pre" || a.starts_with("--pre=")),
        "sort" => !args.iter().any(|a| {
            a == "-o" || a.starts_with("-o") || a == "--output" || a.starts_with("--output=")
        }),
        "printf" => !args.iter().any(|a| a == "-v" || a.starts_with("-v")),
        "find" => !args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "git" => is_readonly_git(args),
        "cargo" => matches!(
            args.first().map(String::as_str),
            Some("metadata" | "tree" | "--version" | "-V")
        ),
        _ => false,
    }
}

fn is_readonly_git(args: &[String]) -> bool {
    // Skip safe global read-only git flags like `-C <dir>` or `--no-pager`.
    // Deliberately reject `-c` because `-c alias.status=!...` or `core.fsmonitor` can run commands.
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-C" | "--git-dir" | "--work-tree" => i += 2,
            "--no-pager" | "-p" | "--paginate" | "--literal-pathspecs" => i += 1,
            a if a.starts_with("--git-dir=") || a.starts_with("--work-tree=") => i += 1,
            _ => break,
        }
    }
    let Some(sub) = args.get(i).map(String::as_str) else {
        return false;
    };
    let rest = &args[i + 1..];
    match sub {
        "status" | "log" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "grep" | "blame"
        | "describe" | "shortlog" | "rev-list" | "merge-base" | "cat-file" | "--version" => true,
        "diff" => !rest
            .iter()
            .any(|a| a == "--output" || a.starts_with("--output=") || a == "--ext-diff"),
        "branch" => rest.iter().all(|a| {
            !matches!(
                a.as_str(),
                "-d" | "-D"
                    | "-m"
                    | "-M"
                    | "-c"
                    | "-C"
                    | "--delete"
                    | "--move"
                    | "--copy"
                    | "-f"
                    | "--force"
                    | "-u"
                    | "--set-upstream-to"
                    | "--unset-upstream"
            ) && a.starts_with('-')
        }),
        "remote" => match rest.first().map(String::as_str) {
            None => true,
            Some("-v" | "--verbose") => rest.len() == 1,
            Some("show" | "get-url") => true,
            _ => false,
        },
        "tag" => rest.is_empty() || rest.iter().any(|a| a == "-l" || a == "--list"),
        "config" => {
            let has_read = rest.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--get" | "--get-all" | "--get-regexp" | "--list" | "-l"
                )
            });
            let has_write = rest.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--unset"
                        | "--unset-all"
                        | "--add"
                        | "--replace-all"
                        | "--remove-section"
                        | "--rename-section"
                        | "--edit"
                        | "-e"
                )
            });
            has_read && !has_write
        }
        _ => false,
    }
}

#[cfg(test)]
fn shape(bytes: &[u8], file: &Path) -> (String, bool) {
    shape_stream(bytes, file, true)
}

fn shape_stream(bytes: &[u8], file: &Path, is_stderr: bool) -> (String, bool) {
    let text = clean_output(bytes, is_stderr);
    let count = text.chars().count();
    if count <= SHOWN_HEAD + SHOWN_TAIL {
        return (text, false);
    }
    let head_byte = text
        .char_indices()
        .nth(SHOWN_HEAD)
        .map_or(text.len(), |(i, _)| i);
    let tail_byte = text
        .char_indices()
        .nth(count - SHOWN_TAIL)
        .map_or(text.len(), |(i, _)| i);
    let head = &text[..head_byte];
    let middle = &text[head_byte..tail_byte];
    let tail = &text[tail_byte..];
    let cut = count - SHOWN_HEAD - SHOWN_TAIL;
    let total_lines = text.lines().count();
    let cut_lines = middle.lines().count();
    (
        format!(
            "{head}\n[... {cut_lines} lines / {cut} characters left out; full output ({total_lines} lines) is in {} ...]\n{tail}",
            display_path(file)
        ),
        true,
    )
}

fn read_tail_bytes(path: &Path, max_bytes: u64) -> Vec<u8> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let seeked = len > max_bytes;
    if seeked {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::new();
    let _ = f.take(max_bytes).read_to_end(&mut buf);
    // Avoid splitting a multi-byte UTF-8 sequence when seeking mid-file.
    if seeked {
        let skip = buf
            .iter()
            .take(4)
            .take_while(|&&b| (b & 0xC0) == 0x80)
            .count();
        if skip > 0 {
            buf.drain(..skip);
        }
    }
    buf
}

fn read_spool_tail(out: &Path, err: &Path) -> String {
    let read_tail_file = |p: &Path, is_stderr: bool| -> String {
        let bytes = read_tail_bytes(p, SPOOL_TAIL_MAX_BYTES);
        if bytes.is_empty() {
            return String::new();
        }
        let text = clean_output(&bytes, is_stderr);
        let count = text.chars().count();
        if count <= SPOOL_TAIL_CHARS {
            text
        } else {
            text.chars().skip(count - SPOOL_TAIL_CHARS).collect()
        }
    };
    let o = read_tail_file(out, false);
    let e = read_tail_file(err, true);
    match (o.trim().is_empty(), e.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => o,
        (true, false) => e,
        (false, false) => format!("{o}\n--- stderr ---\n{e}"),
    }
}

const JAVA_UTF8: &str = "-Dstdout.encoding=UTF-8 -Dstderr.encoding=UTF-8";

fn without_java_note(text: &str) -> String {
    let note = format!("Picked up JAVA_TOOL_OPTIONS: {JAVA_UTF8}");
    if !text.contains(&note) {
        return text.to_owned();
    }
    text.split_inclusive('\n')
        .filter(|line| line.trim_end_matches('\n') != note)
        .collect()
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn report(out: &str, err: &str, footer: &str) -> String {
    let mut text = String::new();
    text.push_str(out);
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("--- stderr ---\n");
        text.push_str(err);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("--- ");
    text.push_str(footer);
    text.push_str(" ---");
    text
}

fn unknown_job(id: u32, jobs: &HashMap<u32, Job>) -> CallToolResult {
    let mut ids: Vec<u32> = jobs.keys().copied().collect();
    ids.sort_unstable();
    let known = if ids.is_empty() {
        "none".into()
    } else {
        ids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    CallToolResult::error(vec![ContentBlock::text(format!(
        "no background job {id} (running or unread jobs: {known})"
    ))])
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

impl Job {
    fn is_running(&self) -> bool {
        self.finished.is_none()
    }
}

fn format_job_new_output(
    command: &str,
    started: Instant,
    finished: Option<FinishedInfo>,
    out_path: &Path,
    err_path: &Path,
    out_pos: &mut u64,
    err_pos: &mut u64,
) -> String {
    let (out, _) = read_stream(out_path, out_pos, false);
    let (err, _) = read_stream(err_path, err_pos, true);
    let mut state = match finished {
        None => format!("running for {} s", started.elapsed().as_secs()),
        Some(info) if info.timed_out => {
            format!("timed out after {:.1} s", info.duration_ms as f64 / 1000.0)
        }
        Some(info) => match info.exit_code {
            Some(code) => format!(
                "ended, exit {code} ({:.1} s)",
                info.duration_ms as f64 / 1000.0
            ),
            None => format!("ended ({:.1} s)", info.duration_ms as f64 / 1000.0),
        },
    };
    if let Some(id) = finished.and_then(|info| info.daemon_id) {
        let _ = write!(state, ", remaining processes tracked as daemon job {id}");
    }
    let command: String = command.chars().take(80).collect();
    report(&out, &err, &format!("job: {command} · {state}"))
}

// Snapshot the end before reading. Appends during a read belong to the next call.
// Sample at most four UTF-8 bytes per displayed character on each side.
fn read_stream(path: &Path, pos: &mut u64, stderr: bool) -> (String, bool) {
    fn read(path: &Path, pos: &mut u64, stderr: bool) -> std::io::Result<(String, bool)> {
        let mut file = std::fs::File::open(path)?;
        let end = file.metadata()?.len();
        let len = end.saturating_sub(*pos);
        if len == 0 {
            return Ok((String::new(), false));
        }
        file.seek(SeekFrom::Start(*pos))?;
        const HEAD: usize = 4 * SHOWN_HEAD;
        const TAIL: usize = 4 * SHOWN_TAIL;
        let result = if len <= (HEAD + TAIL) as u64 {
            let mut bytes = vec![0; usize::try_from(len).unwrap_or_default()];
            file.read_exact(&mut bytes)?;
            shape_stream(&bytes, path, stderr)
        } else {
            let mut head = vec![0; HEAD];
            let mut tail = vec![0; TAIL];
            file.read_exact(&mut head)?;
            file.seek(SeekFrom::Start(end - TAIL as u64))?;
            file.read_exact(&mut tail)?;
            // Avoid switching the whole sample to a legacy encoding at a split UTF-8 character.
            if let Err(e) = std::str::from_utf8(&head)
                && e.error_len().is_none()
            {
                head.truncate(e.valid_up_to());
            }
            let skip = tail
                .iter()
                .take(3)
                .take_while(|b| **b & 0xc0 == 0x80)
                .count();
            let head: String = clean_output(&head, stderr)
                .chars()
                .take(SHOWN_HEAD)
                .collect();
            let tail = clean_output(&tail[skip..], stderr);
            let start = tail
                .char_indices()
                .rev()
                .nth(SHOWN_TAIL - 1)
                .map_or(0, |(i, _)| i);
            (
                format!(
                    "{head}\n[... output truncated; full output is in {} ...]\n{}",
                    display_path(path),
                    &tail[start..]
                ),
                true,
            )
        };
        *pos = end;
        Ok(result)
    }
    read(path, pos, stderr).unwrap_or_default()
}

fn cancelled_before_dispatch() -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(
        "--- cancelled before dispatch ---",
    )])
}

fn io_error(e: &std::io::Error) -> ErrorData {
    ErrorData::internal_error(format!("shill: {e}"), None)
}

mod tree {
    use std::time::Duration;

    #[cfg(windows)]
    pub(super) struct Tree(std::sync::Arc<brush_core::sys::job::Job>);

    #[cfg(windows)]
    pub(super) fn spawn_strict(
        cmd: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, Tree)> {
        use brush_core::sys::job;
        cmd.creation_flags(job::SPAWN_FLAGS);
        let tree = std::sync::Arc::new(job::Job::new_strict(true)?);
        let child = job::start_strict(cmd, &tree)?;
        Ok((child, Tree(tree)))
    }

    #[cfg(windows)]
    impl Tree {
        pub(super) fn kill(&self) {
            self.0.terminate(1);
        }

        pub(super) fn remaining(&self) -> u32 {
            self.0.active_processes()
        }

        pub(super) fn remaining_names(&self) -> Vec<String> {
            self.0.active_process_names()
        }

        pub(super) fn wait_empty_for(&self, timeout: Duration) -> bool {
            self.0.wait_empty_for(timeout)
        }
    }

    #[cfg(not(windows))]
    pub(super) struct Tree(Option<u32>);

    #[cfg(not(windows))]
    pub(super) fn spawn_strict(
        cmd: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, Tree)> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        let tree = Tree(child.id());
        Ok((child, tree))
    }

    #[cfg(not(windows))]
    impl Tree {
        pub(super) fn kill(&self) {
            if let Some(pgid) = self.0 {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pgid}")])
                    .status();
            }
        }

        pub(super) const fn remaining(&self) -> u32 {
            0
        }

        pub(super) const fn remaining_names(&self) -> Vec<String> {
            Vec::new()
        }

        pub(super) const fn wait_empty_for(&self, _timeout: Duration) -> bool {
            true
        }
    }

    #[cfg(not(windows))]
    impl Drop for Tree {
        fn drop(&mut self) {
            self.kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_entries() {
        let env = parse_env("A=1\0=C:=C:\\x\0B=x=y\0中文=ok\0\0".as_bytes());
        assert_eq!(
            env,
            [
                ("A".into(), "1".into()),
                ("=C:".into(), "C:\\x".into()),
                ("B".into(), "x=y".into()),
                ("中文".into(), "ok".into()),
            ]
        );
    }

    #[test]
    fn large_stream_samples_both_ends_and_advances_once() {
        use std::io::Write as _;
        let path = long_temp_dir().join(format!(
            "shill-stream-{}-{}",
            std::process::id(),
            unix_ms_now()
        ));
        let mut file = std::fs::File::create(&path).unwrap();
        let data = format!("start{}end", "界".repeat(100_000));
        file.write_all(data.as_bytes()).unwrap();
        let mut pos = 0;
        let (text, cut) = read_stream(&path, &mut pos, false);
        assert!(cut && text.starts_with("start界") && text.ends_with("界end"));
        assert!(!text.contains('�'));
        assert_eq!(pos, data.len() as u64);
        file.write_all(b"next").unwrap();
        assert_eq!(read_stream(&path, &mut pos, false), ("next".into(), false));
        assert!(read_stream(&path, &mut pos, false).0.is_empty());
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn output_is_shaped() {
        assert_eq!(
            strip_ansi("\x1b[31mred\x1b[0m \x1b]0;title\x07ok"),
            "red ok"
        );
        let (text, cut) = shape(b"a\r\nb\r\n", Path::new("f"));
        assert_eq!((text.as_str(), cut), ("a\nb\n", false));
        let long = "x".repeat(SHOWN_HEAD + SHOWN_TAIL + 5);
        let (text, cut) = shape(long.as_bytes(), Path::new("C:\\t\\out"));
        assert!(cut);
        assert!(
            text.contains("1 lines / 5 characters left out; full output (1 lines) is in C:/t/out"),
            "{text}"
        );
    }

    #[test]
    fn parallel_readonly_classifier_is_conservative() {
        for safe in [
            "rg foo src/",
            "git status -sb",
            "git -C sub log -n 10 --oneline",
            "git diff --stat && git branch -a",
            "find src -name '*.rs' | sort | head -n 20",
            "ls -la 2>/dev/null | wc -l",
            "cat Cargo.toml | grep version 2>&1",
            "cargo metadata --no-deps",
        ] {
            assert!(
                is_parallel_safe_readonly(safe),
                "should be readonly: {safe}"
            );
        }
        for unsafe_cmd in [
            "cd sub && ls",
            "export FOO=1",
            "FOO=1 rg bar",
            "echo hi > out.txt",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} +",
            "git commit -m 'msg'",
            "git branch -D old",
            "git checkout main",
            "git -c alias.status='!rm -rf x' status",
            "git diff --output=patch.txt",
            "git config --list --unset user.name",
            "git remote -v add origin url",
            "env rm -rf dist",
            "sort -o out.txt in.txt",
            "rg --pre sh foo src/",
            "printf -v FOO bar",
            "echo ${FOO:=bar}",
            "cargo test",
            "rm -rf dist",
            "echo $(rm -f x)",
            "ls &\necho hi",
        ] {
            assert!(
                !is_parallel_safe_readonly(unsafe_cmd),
                "must NOT be readonly: {unsafe_cmd}"
            );
        }
        // User-defined function/alias shadowing an allowlisted command is rejected.
        let mut defs = HashSet::new();
        defs.insert("ls".to_owned());
        assert!(!is_parallel_safe_readonly_with_defs("ls -la", &defs));
    }

    #[test]
    fn the_java_note_is_left_out() {
        let note = format!("Picked up JAVA_TOOL_OPTIONS: {JAVA_UTF8}\n");
        let (text, _) = shape(format!("{note}err: x\n{note}").as_bytes(), Path::new("f"));
        assert_eq!(text, "err: x\n");
        let theirs = "Picked up JAVA_TOOL_OPTIONS: -Xmx1g\n";
        assert_eq!(shape(theirs.as_bytes(), Path::new("f")).0, theirs);
    }

    #[test]
    fn the_temporary_folder_is_a_place_for_work() {
        assert!(!is_no_projects_dir(&std::env::temp_dir()));
        assert!(!is_no_projects_dir(&std::env::temp_dir().join("project")));
        assert!(is_no_projects_dir(Path::new("/")));
        #[cfg(windows)]
        {
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
            assert!(is_no_projects_dir(&windows));
            assert!(is_no_projects_dir(&windows.join("System32")));
        }
    }

    #[test]
    fn the_client_folder_is_no_project() {
        let clients = client_dirs_of(vec![
            PathBuf::from("/fake/AppData/Local/AnthropicClaude/app-1.2.3/claude.exe"),
            PathBuf::from("/fake/tools/editor/editor.exe"),
        ]);
        let no_project = |d: &str| is_no_projects_dir_with(Path::new(d), &clients);
        assert!(no_project("/fake/AppData/Local/AnthropicClaude"));
        assert!(no_project("/fake/AppData/Local/AnthropicClaude/app-1.2.3"));
        assert!(no_project("/fake/tools/editor"));
        assert!(!no_project("/fake/AppData/Local/Claude-Data/workspace"));
        assert!(!no_project("/fake/tools"));
    }

    #[test]
    fn the_tools_named_are_the_ones_here() {
        let text = tools_here(|t| t == "git" || t == "node");
        assert_eq!(
            text,
            "grep, sed, awk, find, make, rg, jq, git, node; not installed: npm, python, uv, cargo, go, java, dotnet, docker"
        );
        let described = BASH_DESCRIPTION.replace("{tools}", &text);
        assert!(!described.contains("{tools}"));
        let missing = described.split("not installed:").nth(1).unwrap_or("");
        assert!(
            !missing
                .split(')')
                .next()
                .unwrap_or("")
                .contains("apply_patch")
        );
        assert!(INSTRUCTIONS.contains("{tools}"));
    }

    #[test]
    fn file_uris() {
        assert_eq!(
            file_uri_path("file:///C:/My%20Project"),
            Some(PathBuf::from("C:/My Project"))
        );
        assert_eq!(
            file_uri_path("file:///c%3A/My%20Project"),
            Some(PathBuf::from("c:/My Project"))
        );
        assert_eq!(
            file_uri_path("file:///home/me/x"),
            Some(PathBuf::from("/home/me/x"))
        );
        assert_eq!(file_uri_path("https://x"), None);
    }

    #[test]
    fn flexible_job_id_and_wait_mode_deserialization() {
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("7").unwrap(),
            FlexibleJobId(7)
        );
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("\"%7\"").unwrap(),
            FlexibleJobId(7)
        );
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("\" 12 \"").unwrap(),
            FlexibleJobId(12)
        );
        assert_eq!(
            serde_json::from_str::<WaitArgs>(r#"{"ids":["%2", 10], "mode":"all"}"#)
                .unwrap()
                .mode,
            Some(WaitMode::All)
        );
        assert!(serde_json::from_str::<WaitArgs>(r#"{"mode":"first"}"#).is_err());
    }

    #[test]
    fn report_layout() {
        assert_eq!(report("hi\n", "", "exit 0"), "hi\n--- exit 0 ---");
        assert_eq!(
            report("hi", "oops\n", "exit 1"),
            "hi\n--- stderr ---\noops\n--- exit 1 ---"
        );
        assert_eq!(report("", "", "exit 0"), "--- exit 0 ---");
    }

    #[test]
    fn quoting() {
        assert_eq!(single_quote("C:/it's"), r"'C:/it'\''s'");
    }

    #[test]
    fn named_session_lru_evicts_idle_and_rejects_when_all_busy() {
        let server = Server::new().unwrap();
        let make_job = |finished: Option<FinishedInfo>, reported_finished: bool| Job {
            tree: None,
            io_lock: Arc::new(tokio::sync::Mutex::new(())),
            done: Arc::default(),
            command: "sleep 1".into(),
            is_daemon: false,
            started: Instant::now(),
            out: server.dir.join("dummy.out"),
            err: server.dir.join("dummy.err"),
            out_pos: 0,
            err_pos: 0,
            finished,
            finished_at: finished.map(|_| Instant::now()),
            reported_finished,
            killed: false,
        };

        // Fill all 64 named sessions with active or unreported jobs so none are evictable.
        for i in 0..MAX_NAMED_SESSIONS {
            let s = server.named_session(&format!("busy-{i}"), true).unwrap();
            let job = if i % 2 == 0 {
                make_job(None, false)
            } else {
                make_job(
                    Some(FinishedInfo {
                        exit_code: Some(0),
                        timed_out: false,
                        duration_ms: 1,
                        daemon_id: None,
                    }),
                    false,
                )
            };
            lock_unpoisoned(&s.jobs).insert(i as u32 + 1, job);
        }

        // All 64 are busy -> creating a 65th fails with the cap error.
        let err = server
            .named_session("overflow", true)
            .err()
            .expect("expected session cap error");
        assert!(
            err.message.contains("maximum of 64 named sessions"),
            "{err:?}"
        );

        // Mark two sessions idle (reported finished), then touch the older one so the newer
        // untouched idle session becomes the LRU eviction target.
        for idx in [1usize, 3usize] {
            let s = server.named_session(&format!("busy-{idx}"), false).unwrap();
            for job in lock_unpoisoned(&s.jobs).values_mut() {
                job.reported_finished = true;
            }
        }
        // Touch busy-1 so its last_used > busy-3's last_used.
        let _ = server.named_session("busy-1", false).unwrap();

        // Now creating a new session evicts busy-3, preserving busy-1 and all busy sessions.
        let _ = server.named_session("overflow", true).unwrap();
        assert!(server.named_session("busy-3", false).is_err());
        assert!(server.named_session("busy-1", false).is_ok());
        assert!(server.named_session("busy-0", false).is_ok());

        // Holding a session's worker mutex (or an in-flight handle) protects it even when it
        // has an older `last_used` than another idle session.
        let held = server.named_session("busy-1", false).unwrap();
        let _worker_guard = held.worker.try_lock().unwrap();
        // Touch `overflow` so `busy-1` is strictly older, then verify `overflow` is evicted.
        let _ = server.named_session("overflow", false).unwrap();
        let _ = server.named_session("overflow-2", true).unwrap();
        assert!(server.named_session("overflow", false).is_err());
        assert!(server.named_session("busy-1", false).is_ok());
        drop(_worker_guard);
        drop(held);

        server.spool.cleanup();
        let _ = std::fs::remove_dir_all(&server.dir);
    }
}
