//! `bash --mcp`: the MCP server, driven over stdio as a client drives it.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("shill-mcp-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
    /// The root the client offers (`roots/list`), if any.
    root: Option<PathBuf>,
}

impl Client {
    fn start(cwd: &Path) -> Self {
        Self::start_with_options(cwd, None, &[])
    }

    fn start_with_root(cwd: &Path, root: Option<&Path>) -> Self {
        Self::start_with_options(cwd, root, &[])
    }

    fn start_with_options(
        cwd: &Path,
        root: Option<&Path>,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bash"));
        cmd.arg("--mcp")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start bash --mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut c = Self {
            child,
            stdin,
            stdout,
            next: 0,
            root: root.map(Path::to_path_buf),
        };
        let caps = if root.is_some() {
            json!({"roots": {}})
        } else {
            json!({})
        };
        let info = c.request(
            "initialize",
            &json!({"protocolVersion": "2025-06-18", "capabilities": caps, "clientInfo": {"name": "test", "version": "1"}}),
        );
        assert_eq!(info["serverInfo"]["name"], "shill");
        c.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
        c
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        let msg = self.request_raw(method, params);
        assert!(msg.get("error").is_none(), "{msg}");
        msg["result"].clone()
    }

    fn request_raw(&mut self, method: &str, params: &Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed"
            );
            let msg: Value = serde_json::from_str(&line).unwrap();
            // The server asking for the client's roots.
            if msg["method"] == "roots/list" {
                let uri = self.root.as_ref().map(|r| {
                    let p = r.to_string_lossy().replace('\\', "/");
                    if p.starts_with('/') {
                        format!("file://{p}")
                    } else {
                        format!("file:///{p}")
                    }
                });
                let roots: Vec<Value> = uri.into_iter().map(|u| json!({"uri": u})).collect();
                self.send(&json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"roots": roots}}));
                continue;
            }
            if msg["id"] == id {
                return msg;
            }
        }
    }

    /// Calls a tool; returns its text and whether it reported an error.
    fn call(&mut self, tool: &str, args: &Value) -> (String, bool) {
        let r = self.request("tools/call", &json!({"name": tool, "arguments": args}));
        let text = r["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect();
        (text, r["isError"].as_bool().unwrap_or(false))
    }

    fn bash(&mut self, command: &str) -> String {
        self.call("bash", &json!({"command": command})).0
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_job_id(text: &str, marker: &str) -> u64 {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("missing marker {marker:?} in: {text}"))
        + marker.len();
    text[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|e| panic!("failed to parse job id from {text:?}: {e}"))
}

#[test]
fn lists_mcp_tools_with_plain_schemas() {
    let dir = TempDir::new("list");
    let mut c = Client::start(dir.path());
    let tools = c.request("tools/list", &json!({}));
    let list = tools["tools"].as_array().unwrap();
    let mut names: Vec<_> = list
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "bash",
            "bash_kill",
            "bash_output",
            "bash_snapshot",
            "bash_wait"
        ]
    );
    // Integer formats clients' schema checkers know (Gemini's rejects "uint32").
    assert!(!tools.to_string().contains("uint"), "{tools}");
    // WaitMode is a typed enum in the JSON Schema so agents see exact allowed values.
    let wait_tool = list.iter().find(|t| t["name"] == "bash_wait").unwrap();
    let wait_schema = wait_tool["inputSchema"].to_string();
    assert!(
        wait_schema.contains("\"any\"") && wait_schema.contains("\"all\""),
        "{wait_schema}"
    );
}

#[test]
fn directory_and_exports_carry_over() {
    let dir = TempDir::new("state");
    let mut c = Client::start(dir.path());
    let r = c.bash("mkdir -p sub && cd sub && export SHILL_T=kept && LOCAL_T=1");
    assert!(
        r.contains("--- exit 0 · cwd ") && r.contains("/sub · "),
        "{r}"
    );
    let r = c.bash("echo \"[$(basename \"$PWD\")] [$SHILL_T] [${LOCAL_T-unset}]\"");
    assert!(r.starts_with("[sub] [kept] [unset]\n"), "{r}");
    // However the command ends.
    let r = c.bash("cd .. && exit 3");
    assert!(
        r.contains("--- exit 3 · cwd ") && !r.contains("/sub · "),
        "{r}"
    );
    let r = c.bash("unset SHILL_T; echo out; echo err >&2");
    assert!(r.starts_with("out\n--- stderr ---\nerr\n--- exit 0"), "{r}");
    assert!(c.bash("echo \"[${SHILL_T-gone}]\"").starts_with("[gone]"));
}

#[test]
fn a_commands_own_exit_trap_doesnt_lose_the_state() {
    let dir = TempDir::new("trap");
    let mut c = Client::start(dir.path());
    let r = c.bash("mkdir -p build && cd build && export SHILL_T=kept; tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT");
    assert!(r.contains("/build · "), "{r}");
    let r = c.bash("echo \"[$(basename \"$PWD\")] [$SHILL_T]\"");
    assert!(r.starts_with("[build] [kept]\n"), "{r}");
}

#[test]
fn functions_aliases_and_options_carry_over() {
    let dir = TempDir::new("funcs");
    let mut c = Client::start(dir.path());
    c.bash("greet() { echo \"hi $1\"; }; alias say='echo said'; set -o pipefail; set -e");
    let r = c.bash(
        "greet there; say it; false | true; echo \"pipefail=$?\"; false; echo \"after false\"",
    );
    assert!(
        r.starts_with("hi there\nsaid it\npipefail=1\nafter false\n"),
        "{r}"
    );
}

#[test]
fn arguments_models_get_wrong() {
    let dir = TempDir::new("args");
    let mut c = Client::start(dir.path());
    // Claude Code's own name for the timeout.
    let (r, _) = c.call("bash", &json!({"command": "sleep 20", "timeout": 1500}));
    assert!(r.contains("stopped after 1."), "{r}");
    let (r, err) = c.call("bash", &json!({"command": "echo hi", "timout_ms": 10}));
    assert!(
        err && r.contains("`timout_ms`") && r.contains("timeout_ms"),
        "{r}"
    );
    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo hi", "description": "say hi"}),
    );
    assert!(!err && r.starts_with("hi\n"), "{r}");

    // Unknown arguments on bash_wait, bash_output, and bash_kill fail loudly too.
    let (r, err) = c.call("bash_wait", &json!({"timeout_ms": 1000}));
    assert!(
        err && r.contains("`timeout_ms`") && r.contains("wait_ms"),
        "{r}"
    );
    let (r, err) = c.call("bash_wait", &json!({"job_ids": [1]}));
    assert!(err && r.contains("`job_ids`") && r.contains("ids"), "{r}");
    let (r, err) = c.call("bash_output", &json!({"id": 1, "timeout_ms": 100}));
    assert!(
        err && r.contains("`timeout_ms`") && r.contains("wait_ms"),
        "{r}"
    );
    let (r, err) = c.call("bash_kill", &json!({"id": 1, "force": true}));
    assert!(err && r.contains("`force`"), "{r}");

    // Job ids start at 1 and may come as strings.
    let (r, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true}),
    );
    assert!(r.starts_with("started background job 1 "), "{r}");
    let (r, err) = c.call("bash_kill", &json!({"id": "1"}));
    assert!(!err && r.contains("(stopped)"), "{r}");
}

#[test]
fn errors_read_as_in_a_terminal() {
    let dir = TempDir::new("errors");
    let mut c = Client::start(dir.path());
    let r = c.bash("echo \"[$0]\"; nosuchcommand_xyz");
    assert!(r.starts_with("[bash]\n"), "{r}");
    assert!(
        r.contains("bash: line 1: nosuchcommand_xyz: command not found"),
        "{r}"
    );
    assert!(!r.contains("cmd.sh"), "{r}");
    let r = c.bash("f() {");
    assert!(
        r.contains("bash: line ") && r.contains("syntax error") && !r.contains("cmd.sh"),
        "{r}"
    );
}

#[test]
fn the_tools_listed_are_the_ones_here() {
    let dir = TempDir::new("tools");
    let mut c = Client::start(dir.path());
    let tools = c.request("tools/list", &json!({}));
    let bash = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "bash")
        .unwrap();
    let text = bash["description"].as_str().unwrap();
    assert!(
        text.contains("grep, sed, awk") && !text.contains("{tools}"),
        "{text}"
    );
}

#[test]
fn text_is_utf8_and_plain() {
    let dir = TempDir::new("text");
    let mut c = Client::start(dir.path());
    let r = c.bash("printf '\\033[1;31m中文 ✓\\033[0m\\r\\n'");
    assert!(r.starts_with("中文 ✓\n--- exit 0"), "{r:?}");
}

#[test]
fn a_timeout_ends_the_command_and_what_it_started() {
    let dir = TempDir::new("timeout");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    let r = c
        .call(
            "bash",
            &json!({"command": "bash -c 'sleep 3; echo late > late.txt' & sleep 30", "timeout_ms": 1000}),
        )
        .0;
    assert!(started.elapsed() < Duration::from_secs(10), "{r}");
    assert!(r.contains("stopped after"), "{r}");
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        !dir.path().join("late.txt").exists(),
        "the background program survived the timeout"
    );
}

#[test]
fn a_program_left_running_doesnt_hold_the_call() {
    let dir = TempDir::new("leftover");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    let r = c.bash("bash -c 'sleep 5' & echo started");
    assert!(r.starts_with("started\n"), "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn background_jobs() {
    let dir = TempDir::new("jobs");
    let mut c = Client::start(dir.path());
    let (r, _) = c.call(
        "bash",
        &json!({"command": "echo one; sleep 1; echo two", "run_in_background": true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let mut seen = String::new();
    for _ in 0..20 {
        let (r, err) = c.call("bash_output", &json!({"id": id, "wait_ms": 1000}));
        assert!(!err, "{r}");
        seen.push_str(&r);
        if r.contains("ended, exit 0") {
            break;
        }
    }
    assert!(
        seen.contains("one\n") && seen.contains("two\n") && seen.contains("ended, exit 0"),
        "{seen}"
    );

    let (r, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let (r, _) = c.call("bash_kill", &json!({"id": id}));
    assert!(r.contains("(stopped)"), "{r}");
    let (r, err) = c.call("bash_output", &json!({"id": id}));
    assert!(err && r.contains("no background job"), "{r}");
}

#[cfg(windows)]
#[test]
fn programs_a_command_leaves_running_become_a_job() {
    let dir = TempDir::new("adopt");
    let mut c = Client::start(dir.path());
    // cmd starts ping and exits: the command is done, ping isn't.
    let r = c.bash("cmd //c 'start /b ping -n 30 127.0.0.1 >nul'; echo started");
    assert!(r.starts_with("started\n"), "{r}");
    assert!(r.to_ascii_lowercase().contains("ping.exe"), "{r}");
    assert!(r.contains("tracked as daemon"), "{r}");
    let id = parse_job_id(&r, "background job ");
    // Adopted leftovers are tracked as daemons so default bash_wait doesn't block on them,
    // while `include_daemons: true` lets agents inspect them.
    let (w_default, err) = c.call("bash_wait", &json!({"wait_ms": 0}));
    assert!(
        !err && w_default == "no active background jobs",
        "{w_default}"
    );
    let (w_all, err) = c.call("bash_wait", &json!({"wait_ms": 0, "include_daemons": true}));
    assert!(!err && w_all.contains(&format!("[job {id}]")), "{w_all}");
    let (r, _) = c.call("bash_kill", &json!({"id": id}));
    assert!(r.contains("(stopped)"), "{r}");
}

#[test]
fn cwd_override_runs_without_mutating_session_cwd_and_rejects_missing_dir() {
    let dir = TempDir::new("cwd-override");
    let sub = dir.path().join("sub-project");
    std::fs::create_dir_all(&sub).unwrap();
    let mut c = Client::start(dir.path());

    let (r, err) = c.call(
        "bash",
        &json!({"command": "basename \"$PWD\"", "cwd": "sub-project"}),
    );
    assert!(!err && r.starts_with("sub-project\n"), "{r}");
    // Session cwd was not mutated by the scoped `cwd` call.
    let after = c.bash("basename \"$PWD\"");
    assert!(
        after.starts_with(&format!(
            "{}\n",
            dir.path().file_name().unwrap().to_string_lossy()
        )),
        "{after}"
    );
    let (bad, err) = c.call("bash", &json!({"command": "pwd", "cwd": "does-not-exist"}));
    assert!(err && bad.contains("does not exist"), "{bad}");
}

#[test]
fn parallel_cwd_scoped_calls_run_concurrently() {
    let dir = TempDir::new("parallel-cwd");
    std::fs::create_dir_all(dir.path().join("a")).unwrap();
    std::fs::create_dir_all(dir.path().join("b")).unwrap();
    let mut c = Client::start(dir.path());

    let started = Instant::now();
    c.next += 1;
    let id1 = c.next;
    c.send(&json!({
        "jsonrpc": "2.0",
        "id": id1,
        "method": "tools/call",
        "params": {"name": "bash", "arguments": {"command": "sleep 0.9; basename \"$PWD\"", "cwd": "a"}}
    }));
    c.next += 1;
    let id2 = c.next;
    c.send(&json!({
        "jsonrpc": "2.0",
        "id": id2,
        "method": "tools/call",
        "params": {"name": "bash", "arguments": {"command": "sleep 0.9; basename \"$PWD\"", "cwd": "b"}}
    }));

    let mut got = std::collections::HashMap::new();
    while got.len() < 2 {
        let mut line = String::new();
        assert!(c.stdout.read_line(&mut line).unwrap() > 0, "server closed");
        let msg: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = msg["id"].as_u64()
            && (id == id1 || id == id2)
        {
            let text: String = msg["result"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|x| x["text"].as_str())
                .collect();
            got.insert(id, text);
        }
    }
    let elapsed = started.elapsed();
    assert!(got[&id1].starts_with("a\n"), "{:?}", got[&id1]);
    assert!(got[&id2].starts_with("b\n"), "{:?}", got[&id2]);
    assert!(
        elapsed < Duration::from_millis(1600),
        "expected concurrent execution (< 1.6s), took {elapsed:?}"
    );
}

#[test]
fn starts_in_the_root_the_client_offers() {
    let root = TempDir::new("root-project");
    let elsewhere = TempDir::new("root-elsewhere");
    let mut c = Client::start_with_root(elsewhere.path(), Some(root.path()));
    let r = c.bash("basename \"$PWD\"");
    assert!(
        r.starts_with(&format!(
            "{}\n",
            root.path().file_name().unwrap().to_string_lossy()
        )),
        "{r}"
    );
}

#[test]
fn auto_backgrounds_on_wait_ms_without_killing() {
    let dir = TempDir::new("autobg");
    let mut c = Client::start(dir.path());
    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo early; sleep 1; echo finished_ok", "wait_ms": 300}),
    );
    assert!(!err, "{r}");
    let id = parse_job_id(&r, "still running as background job ");

    let (w, err) = c.call(
        "bash_wait",
        &json!({"ids": [id], "mode": "all", "wait_ms": 10000}),
    );
    assert!(!err, "{w}");
    assert!(
        w.contains("finished_ok") && w.contains("ended, exit 0"),
        "{w}"
    );
}

#[test]
fn snapshot_is_immediate_and_shares_wait_state() {
    let dir = TempDir::new("snapshot");
    let mut c = Client::start(dir.path());
    let (msg, err) = c.call("bash_snapshot", &json!({"wait_ms": 42}));
    assert!(err && msg.contains("wait_ms"), "{msg}");
    let (r, _) = c.call(
        "bash",
        &json!({"command":"sleep 30","is_daemon":true,"run_in_background":true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let (empty, err) = c.call("bash_snapshot", &json!({}));
    assert!(!err && empty.contains("no active"), "{empty}");
    for args in [
        json!({"include_daemons":true}),
        json!({"ids":[format!("%{id}"),id]}),
    ] {
        let (msg, err) = c.call("bash_snapshot", &args);
        assert!(!err && msg.matches("running for").count() == 1, "{msg}");
    }
    c.call("bash_kill", &json!({"id":id}));
    let (r, _) = c.call(
        "bash",
        &json!({"command":"echo snapshot-marker","run_in_background":true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (msg, err) = c.call("bash_snapshot", &json!({"ids":[id]}));
        assert!(!err && std::time::Instant::now() < deadline, "{msg}");
        if msg.contains("exit 0") {
            assert!(msg.contains("snapshot-marker\n"), "{msg}");
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (msg, err) = c.call("bash_wait", &json!({"wait_ms":0}));
    assert!(!err && msg.contains("no active"), "{msg}");
}

#[test]
fn bash_wait_supports_any_all_and_ignores_daemons() {
    let dir = TempDir::new("wait-multi");
    let mut c = Client::start(dir.path());
    let (r1, _) = c.call(
        "bash",
        &json!({"command": "sleep 0.2; echo fast_done", "run_in_background": true}),
    );
    let (r2, _) = c.call(
        "bash",
        &json!({"command": "sleep 1.2; echo slow_done", "run_in_background": true}),
    );
    let (rd, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true, "is_daemon": true}),
    );
    let id1 = parse_job_id(&r1, "started background job ");
    let id2 = parse_job_id(&r2, "started background job ");
    let id_daemon = parse_job_id(&rd, "started background job ");

    // Wait-any returns fast job quickly while slow job still runs.
    let (w_any, err) = c.call(
        "bash_wait",
        &json!({"ids": [id1, id2], "mode": "any", "wait_ms": 10000}),
    );
    assert!(!err, "{w_any}");
    assert!(
        w_any.contains("fast_done") && w_any.contains("ended, exit 0"),
        "{w_any}"
    );

    // Default wait-all (omitting ids) waits for slow job and ignores the daemon.
    let (w_all, err) = c.call("bash_wait", &json!({"mode": "all", "wait_ms": 10000}));
    assert!(!err, "{w_all}");
    assert!(
        w_all.contains("slow_done") && w_all.contains("ended, exit 0"),
        "{w_all}"
    );
    assert!(!w_all.contains(&format!("[job {id_daemon}]")), "{w_all}");

    let (k, err) = c.call("bash_kill", &json!({"id": id_daemon}));
    assert!(!err && k.contains("(stopped)"), "{k}");
}

#[test]
fn bash_wait_does_not_miss_rapid_job_completion() {
    let dir = TempDir::new("wait-race");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    for i in 0..8 {
        let (r, err) = c.call(
            "bash",
            &json!({"command": format!("echo fast-{i}"), "run_in_background": true}),
        );
        assert!(!err, "{r}");
        let id = parse_job_id(&r, "started background job ");
        // A lost Notify wakeup here would stall until wait_ms (30 s).
        let (w, err) = c.call(
            "bash_wait",
            &json!({"ids": [id], "mode": "all", "wait_ms": 30000}),
        );
        assert!(!err, "{w}");
        assert!(
            w.contains(&format!("fast-{i}")) && w.contains("ended, exit 0"),
            "{w}"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "rapid bash_wait took {:?} (possible lost wakeup)",
        started.elapsed()
    );
}

#[test]
fn hook_cli_delivers_completion_from_live_mcp_server() {
    let dir = TempDir::new("hook-e2e");
    let events = dir.path().join("events");
    std::fs::create_dir_all(&events).unwrap();

    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[("SHILL_EVENTS_DIR", events.as_os_str())],
    );

    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo hook_payload_ok", "run_in_background": true}),
    );
    assert!(!err && r.starts_with("started background job "), "{r}");

    // Invoke `shill --hook stop --wait-secs 5` while the job finishes.
    let payload = json!({
        "conversationId": "conv-e2e",
        "workspacePaths": [dir.path().to_string_lossy()],
        "cwd": dir.path().to_string_lossy(),
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();
    let mut hook = Command::new(env!("CARGO_BIN_EXE_shill"))
        .args(["--hook", "stop", "--wait-secs", "5"])
        .env("SHILL_EVENTS_DIR", &events)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run shill --hook stop");
    hook.stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = hook.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["decision"], "continue", "{v}");
    assert!(
        v["reason"].as_str().unwrap().contains("hook_payload_ok"),
        "{v}"
    );

    // Follow-up pre-invocation sees nothing new (deduped) -> `{}` (KV-cache safe).
    let mut pre = Command::new(env!("CARGO_BIN_EXE_shill"))
        .args(["--hook", "pre-invocation"])
        .env("SHILL_EVENTS_DIR", &events)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run shill --hook pre-invocation");
    pre.stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let pre_out = pre.wait_with_output().unwrap();
    let pv: Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    assert_eq!(pv, json!({}), "{pv}");
}

#[test]
fn mcp_2026_discover_with_pipelined_notification_before_tools_list() {
    // Reproduces Antigravity ACP (v1.5.30) cold-boot MCP 2026-07-28 sequence:
    // client pipelines `server/discover` and `notifications/roots/list_changed`
    // before sending `tools/list`. Under rmcp 3.7 this aborted startup with
    // `ExpectedInitializeRequest` and exit code 1.
    let dir = TempDir::new("discover-notif");
    let mut child = Command::new(env!("CARGO_BIN_EXE_bash"))
        .arg("--mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start bash --mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let meta = json!({
        "io.modelcontextprotocol/clientCapabilities": {
            "elicitation": {"form": {}, "url": {}},
            "roots": {"listChanged": true}
        },
        "io.modelcontextprotocol/clientInfo": {
            "name": "antigravity-client",
            "version": "v1.0.0"
        },
        "io.modelcontextprotocol/protocolVersion": "2026-07-28"
    });

    // Pipeline `server/discover` and `notifications/roots/list_changed` in one write,
    // matching what antigravity-acp sends on cold boot.
    let discover = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover",
        "params": {"_meta": meta}
    });
    let roots_changed = json!({
        "jsonrpc": "2.0",
        "method": "notifications/roots/list_changed",
        "params": {}
    });
    write!(stdin, "{discover}\n{roots_changed}\n").unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    assert!(
        stdout.read_line(&mut line).unwrap() > 0,
        "server closed before server/discover response"
    );
    let discover_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(discover_resp["id"], 1, "{discover_resp}");
    assert_eq!(
        discover_resp["result"]["capabilities"]["extensions"]["codex/connection-lease"],
        json!({})
    );
    assert!(discover_resp.get("error").is_none(), "{discover_resp}");
    assert_eq!(
        discover_resp["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "shill"
    );

    // Follow with `tools/list` carrying inline 2026-07-28 metadata.
    let list_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {"_meta": meta}
    });
    writeln!(stdin, "{list_req}").unwrap();
    stdin.flush().unwrap();

    line.clear();
    assert!(
        stdout.read_line(&mut line).unwrap() > 0,
        "server closed before tools/list response"
    );
    let list_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(list_resp["id"], 2, "{list_resp}");
    assert!(list_resp.get("error").is_none(), "{list_resp}");
    let mut names: Vec<_> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "bash",
            "bash_kill",
            "bash_output",
            "bash_snapshot",
            "bash_wait"
        ]
    );

    // Verify a tool call also works cleanly under the 2026-07-28 inline-metadata lifecycle.
    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "bash",
            "arguments": {"command": "echo discover_ok"},
            "_meta": meta
        }
    });
    writeln!(stdin, "{call_req}").unwrap();
    stdin.flush().unwrap();

    line.clear();
    assert!(
        stdout.read_line(&mut line).unwrap() > 0,
        "server closed before tools/call response"
    );
    let call_resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(call_resp["id"], 3, "{call_resp}");
    assert!(call_resp.get("error").is_none(), "{call_resp}");
    let text: String = call_resp["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect();
    assert!(text.starts_with("discover_ok\n"), "{text}");

    // Closing stdin cleanly exits with status 0.
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected clean exit, got {:?}; stderr: {stderr}",
        output.status
    );
}

#[test]
fn pre_initialize_notification_does_not_abort_legacy_handshake() {
    let dir = TempDir::new("pre-init-notif");
    let mut child = Command::new(env!("CARGO_BIN_EXE_bash"))
        .arg("--mcp")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start bash --mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/roots/list_changed",
        "params": {}
    });
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"}
        }
    });
    write!(stdin, "{notif}\n{init}\n").unwrap();
    stdin.flush().unwrap();

    let mut line = String::new();
    assert!(
        stdout.read_line(&mut line).unwrap() > 0,
        "server closed before initialize response"
    );
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], 1, "{resp}");
    assert_eq!(resp["result"]["serverInfo"]["name"], "shill");

    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "expected clean exit, got {:?}; stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn isolated_readonly_does_not_block_behind_stateful_writer() {
    let dir = TempDir::new("mixed-rw");
    let mut c = Client::start(dir.path());
    // Warm up session and isolated workers first.
    let _ = c.bash("export WARM=1");
    let _ = c.bash("echo warm");

    // Start a slow stateful writer (1.5s) and immediately fire a readonly call on the same MCP stream.
    let writer_id = 100u64;
    let reader_id = 101u64;
    let started = Instant::now();
    c.send(&json!({
        "jsonrpc": "2.0",
        "id": writer_id,
        "method": "tools/call",
        "params": {"name": "bash", "arguments": {"command": "sleep 1.2 && export DONE=1"}}
    }));
    c.send(&json!({
        "jsonrpc": "2.0",
        "id": reader_id,
        "method": "tools/call",
        "params": {"name": "bash", "arguments": {"command": "echo fast_read"}}
    }));

    let mut first_id = None;
    let mut reader_ms = None;
    for _ in 0..2 {
        let mut line = String::new();
        assert!(c.stdout.read_line(&mut line).unwrap() > 0);
        let msg: Value = serde_json::from_str(&line).unwrap();
        let id = msg["id"].as_u64().unwrap();
        if first_id.is_none() {
            first_id = Some(id);
        }
        if id == reader_id {
            reader_ms = Some(started.elapsed());
        }
    }
    assert_eq!(
        first_id,
        Some(reader_id),
        "readonly call should finish before the 1.2s stateful writer"
    );
    assert!(
        reader_ms.unwrap() < Duration::from_millis(800),
        "readonly call should not block on stateful writer, took {:?}",
        reader_ms.unwrap()
    );
}

#[test]
fn background_job_reports_exact_nonzero_exit_code() {
    let dir = TempDir::new("bg-exit");
    let mut c = Client::start(dir.path());
    let (started, err) = c.call(
        "bash",
        &json!({"command": "echo failing; exit 7", "run_in_background": true}),
    );
    assert!(!err, "{started}");
    let id = parse_job_id(&started, "background job ");
    let (waited, err) = c.call("bash_wait", &json!({"ids": [id], "mode": "all"}));
    assert!(!err, "{waited}");
    assert!(
        waited.contains("failing") && waited.contains("ended, exit 7"),
        "expected exit 7 from background worker: {waited}"
    );
}

#[test]
fn worker_isolates_command_local_state_and_preserves_nameref_exports_and_extglob() {
    let dir = TempDir::new("worker-isolation");
    let mut c = Client::start(dir.path());

    // 1. Nameref cleanup must not unset exported target; command-local set/readonly/IFS/trap/fd must not leak.
    let r = c.bash(
        "export KEEP=good; declare -n scratch=KEEP; set -- a b; readonly RO=1; unset IFS; \
         trap 'export BLEED=1' ERR; echo ok > f.txt; exec 7<f.txt",
    );
    assert!(r.contains("--- exit 0"), "{r}");

    let r = c.bash(
        "RO=2; false; echo \"KEEP=${KEEP-gone} ARGC=$# RO=$RO BLEED=${BLEED-no} IFS_LEN=${#IFS}\"; \
         if read -r -u 7 line 2>/dev/null; then echo fd7=open; else echo fd7=closed; fi",
    );
    assert!(
        r.contains("KEEP=good ARGC=0 RO=2 BLEED=no IFS_LEN=3") && r.contains("fd7=closed"),
        "{r}"
    );

    // 2. `shopt -u extglob` must persist across calls and isolated syncs.
    let r = c.bash("shopt -u extglob");
    assert!(r.contains("--- exit 0"), "{r}");
    let r = c.bash("shopt -q extglob && echo on || echo off");
    assert!(r.starts_with("off\n"), "{r}");
    let (r, err) = c.call(
        "bash",
        &json!({"command": "shopt -q extglob && echo on || echo off", "cwd": dir.path().to_string_lossy()}),
    );
    assert!(!err && r.starts_with("off\n"), "{r}");

    // 3. Multiline `$LINENO` tracking matches `-c`.
    let r = c.bash("true\ntrue\necho line=$LINENO");
    assert!(r.starts_with("line=3\n"), "{r}");
}

#[test]
fn idle_workers_do_not_pin_directories_and_isolated_exec_is_top_level() {
    let dir = TempDir::new("worker-pin-exec");
    let mut c = Client::start(dir.path());

    // Idle isolated workers must not pin `pin/sub` so `rm -rf pin` succeeds on Windows.
    let r = c.bash("mkdir -p pin/sub && cd pin/sub");
    assert!(r.contains("--- exit 0"), "{r}");
    let r = c.bash("ls");
    assert!(r.contains("--- exit 0"), "{r}");
    let r = c.bash("cd ../.. && rm -rf pin");
    assert!(
        r.contains("--- exit 0"),
        "rm -rf pin failed (dir pinned?): {r}"
    );

    // Isolated execution must run at top-level (BASH_SUBSHELL=0) so `exec` replaces cleanly.
    #[cfg(windows)]
    {
        let (r, err) = c.call(
            "bash",
            &json!({
                "command": "exec C:/Windows/System32/cmd.exe /d /c exit 23; exit 77",
                "cwd": dir.path().to_string_lossy()
            }),
        );
        assert!(
            !err && r.contains("--- exit 23"),
            "expected top-level exec exit 23: {r}"
        );
    }
}

#[test]
fn bundled_fast_paths_and_shell_fixes_match_posix_and_gnu_semantics() {
    let dir = TempDir::new("fast-compat");
    let mut c = Client::start(dir.path());

    // Non-ASCII and vertical-tab `wc -w`.
    let r = c.bash("printf 'héllo wörld\\n' | wc -w");
    assert!(r.starts_with("2\n"), "{r}");
    let r = c.bash("printf 'a\\vb' | wc -w");
    assert!(r.starts_with("2\n"), "{r}");

    // Huge `seq | head -n 1` must stop immediately on broken pipe.
    let t0 = Instant::now();
    let r = c.bash("seq 1 300000000 | head -n 1");
    assert!(r.starts_with("1\n"), "{r}");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "seq | head took too long: {:?}",
        t0.elapsed()
    );

    // `cat f >> f` must error instead of looping infinitely.
    let r = c.bash("echo hi > same.txt; cat same.txt >> same.txt");
    assert!(r.contains("--- exit 1"), "cat f >> f must fail safely: {r}");

    // `head -n 0 missing` must fail.
    let r = c.bash("head -n 0 definitely_missing_file");
    assert!(
        !r.contains("--- exit 0"),
        "head -n 0 missing must fail: {r}"
    );

    // Windows drive-root `dirname` matches uutils (`C:/`).
    #[cfg(windows)]
    {
        let r = c.bash("dirname C:/Windows");
        assert!(r.starts_with("C:/\n"), "{r}");

        // `hash -p` must survive first PATH lookup.
        let r = c.bash("hash -r; hash -p C:/Windows/System32/cmd.exe mycmd; mycmd /d /c exit 13");
        assert!(r.contains("--- exit 13"), "hash -p was lost: {r}");
    }

    // Coprocess must observe EOF when parent closes write fd.
    let r = c.bash(
        "coproc { while read -r s; do echo \"got $s\"; done; echo done; }; \
         echo hi >&${COPROC[1]}; eval \"exec ${COPROC[1]}>&-\"; \
         read -r -t 2 -u ${COPROC[0]} a; read -r -t 2 -u ${COPROC[0]} b; \
         echo \"[$a] [$b]\"",
    );
    assert!(r.starts_with("[got hi] [done]\n"), "coproc EOF failed: {r}");
}

#[test]
fn deleted_session_cwd_recovers_after_worker_respawn() {
    let dir = TempDir::new("deleted-cwd");
    let mut c = Client::start(dir.path());
    let root_str = dir.path().to_string_lossy().replace('\\', "/");
    let quoted_root = root_str.replace('\'', r"'\''");
    let expected_name = dir.path().file_name().unwrap().to_string_lossy();

    // Enter a subdirectory that will be removed out from under the session.
    let r = c.bash("mkdir doomed && cd doomed");
    assert!(
        r.contains("--- exit 0") && r.contains("/doomed · "),
        "failed to enter doomed: {r}"
    );

    // Delete `doomed` from another cwd-scoped call.
    let (r, err) = c.call(
        "bash",
        &json!({"command": "rm -rf doomed", "cwd": root_str}),
    );
    assert!(
        !err && r.contains("--- exit 0"),
        "rm -rf doomed failed: {r}"
    );
    assert!(!dir.path().join("doomed").exists());

    // Force a session worker respawn via a hard timeout (in-process shell loop so it doesn't
    // fail `CreateProcess` on the already-deleted `doomed` cwd).
    let (r, err) = c.call(
        "bash",
        &json!({"command": "while :; do :; done", "timeout_ms": 300}),
    );
    assert!(!err && r.contains("stopped after"), "expected timeout: {r}");

    // Recover by `cd`-ing back to an existing directory on the respawned session worker.
    let (r, err) = c.call(
        "bash",
        &json!({"command": format!("cd '{quoted_root}' && basename \"$PWD\"")}),
    );
    assert!(
        !err && r.starts_with(&format!("{expected_name}\n")) && r.contains("--- exit 0"),
        "failed to recover after deleted cwd: {r}"
    );

    // Subsequent commands run cleanly in the recovered cwd.
    let after = c.bash("basename \"$PWD\"");
    assert!(
        after.starts_with(&format!("{expected_name}\n")) && after.contains("--- exit 0"),
        "post-recovery cwd mismatch: {after}"
    );
}

#[test]
fn concurrent_bash_output_reads_do_not_duplicate_or_panic() {
    let dir = TempDir::new("concurrent-output");
    let mut c = Client::start(dir.path());

    // 1. Burst of 8 concurrent `bash_output` calls racing on 200 unread lines.
    let (started, err) = c.call(
        "bash",
        &json!({"command": "seq 1 200 && touch done.flag", "run_in_background": true}),
    );
    assert!(!err, "{started}");
    let id1 = parse_job_id(&started, "started background job ");

    let wait_flag = Instant::now();
    while !dir.path().join("done.flag").exists() {
        assert!(
            wait_flag.elapsed() < Duration::from_secs(10),
            "timed out waiting for background job to produce output"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut req_ids = Vec::with_capacity(8);
    for _ in 0..8 {
        c.next += 1;
        let rid = c.next;
        req_ids.push(rid);
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": rid,
            "method": "tools/call",
            "params": {"name": "bash_output", "arguments": {"id": id1, "wait_ms": 0}}
        }));
    }

    let mut seen_nums = Vec::new();
    let mut responses = 0usize;
    while responses < req_ids.len() {
        let mut line = String::new();
        assert!(c.stdout.read_line(&mut line).unwrap() > 0, "server closed");
        let msg: Value = serde_json::from_str(&line).unwrap();
        let Some(rid) = msg["id"].as_u64() else {
            continue;
        };
        if !req_ids.contains(&rid) {
            continue;
        }
        assert!(msg.get("error").is_none(), "{msg}");
        assert!(
            !msg["result"]["isError"].as_bool().unwrap_or(false),
            "{msg}"
        );
        let text: String = msg["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x["text"].as_str())
            .collect();
        for out_line in text.lines() {
            if let Ok(n) = out_line.parse::<u32>() {
                seen_nums.push(n);
            }
        }
        responses += 1;
    }

    seen_nums.sort_unstable();
    let expected: Vec<u32> = (1..=200).collect();
    assert_eq!(
        seen_nums, expected,
        "concurrent bash_output reads duplicated or missed lines"
    );

    // Follow-up `bash_wait` shares the advanced cursor and must not re-emit already-read lines.
    let (waited, err) = c.call(
        "bash_wait",
        &json!({"ids": [id1], "mode": "all", "wait_ms": 5000}),
    );
    assert!(!err && waited.contains("ended, exit 0"), "{waited}");
    assert!(
        !waited.lines().any(|l| l.parse::<u32>().is_ok()),
        "bash_wait re-emitted lines already read by bash_output: {waited}"
    );

    // 2. Concurrent waiting `bash_output` calls waking simultaneously on a running job's output.
    let (started2, err) = c.call(
        "bash",
        &json!({"command": "sleep 0.15; printf '%s-%s\\n' ATOMIC TOKEN", "run_in_background": true}),
    );
    assert!(!err, "{started2}");
    let id2 = parse_job_id(&started2, "started background job ");

    let mut wait_req_ids = Vec::with_capacity(6);
    for _ in 0..6 {
        c.next += 1;
        let rid = c.next;
        wait_req_ids.push(rid);
        c.send(&json!({
            "jsonrpc": "2.0",
            "id": rid,
            "method": "tools/call",
            "params": {"name": "bash_output", "arguments": {"id": id2, "wait_ms": 5000}}
        }));
    }

    let mut token_hits = 0usize;
    let mut wait_responses = 0usize;
    while wait_responses < wait_req_ids.len() {
        let mut line = String::new();
        assert!(c.stdout.read_line(&mut line).unwrap() > 0, "server closed");
        let msg: Value = serde_json::from_str(&line).unwrap();
        let Some(rid) = msg["id"].as_u64() else {
            continue;
        };
        if !wait_req_ids.contains(&rid) {
            continue;
        }
        assert!(msg.get("error").is_none(), "{msg}");
        assert!(
            !msg["result"]["isError"].as_bool().unwrap_or(false),
            "{msg}"
        );
        let text: String = msg["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x["text"].as_str())
            .collect();
        token_hits += text.lines().filter(|&l| l == "ATOMIC-TOKEN").count();
        wait_responses += 1;
    }

    assert_eq!(
        token_hits, 1,
        "expected ATOMIC-TOKEN exactly once across concurrent waiting bash_output calls"
    );
}

#[test]
fn named_sessions_isolate_state_and_job_consumption() {
    let dir = TempDir::new("named-sessions");
    let mut c = Client::start(dir.path());
    c.bash("export OWNER=default");
    for name in ["left", "right"] {
        let (text, err) = c.call("bash", &json!({"session": name, "command":format!("echo ${{OWNER:-unset}}; export OWNER={name}")}));
        assert!(!err && text.starts_with("unset\n"), "{text}");
    }
    for name in ["left", "right"] {
        let (text, err) = c.call(
            "bash",
            &json!({"session":name,"cwd":".","command":"echo $OWNER"}),
        );
        assert!(!err && text.starts_with(name), "{text}");
    }
    assert!(c.bash("echo $OWNER").starts_with("default\n"));
    let (r, _) = c.call(
        "bash",
        &json!({"session":"left","command":"echo $OWNER","run_in_background":true}),
    );
    let id = parse_job_id(&r, "started background job ");
    for tool in ["bash_output", "bash_kill", "bash_wait", "bash_snapshot"] {
        let args = if matches!(tool, "bash_wait" | "bash_snapshot") {
            json!({"session":"right","ids":[id]})
        } else {
            json!({"session":"right","id":id})
        };
        let (r, err) = c.call(tool, &args);
        assert!(err && r.contains("no background job"), "{r}");
    }
    let (r, _) = c.call("bash_wait", &json!({"session":"right","wait_ms":0}));
    assert!(r.contains("no active"), "{r}");
    let (r, err) = c.call("bash_wait", &json!({"session":"left","wait_ms":5000}));
    assert!(!err && r.contains("left\n") && r.contains("exit 0"), "{r}");
}

#[test]
fn background_admission_rejects_before_launch_and_releases_capacity() {
    let dir = TempDir::new("admission");
    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[("SHILL_MAX_BACKGROUND_JOBS", "1".as_ref())],
    );
    let (r, _) = c.call(
        "bash",
        &json!({"command":"sleep 0.8","run_in_background":true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let (r, err) = c.call(
        "bash",
        &json!({"command":"touch forbidden","run_in_background":true,"session":"other"}),
    );
    assert!(err && r.contains("SHILL_MAX_BACKGROUND_JOBS"), "{r}");
    let (r, err) = c.call(
        "bash",
        &json!({"command":"echo daemon","run_in_background":true,"is_daemon":true}),
    );
    assert!(!err, "{r}");
    c.call("bash_wait", &json!({"ids":[id],"wait_ms":5000}));
    let (r, err) = c.call(
        "bash",
        &json!({"command":"echo accepted","run_in_background":true}),
    );
    assert!(!err, "{r}");
    assert!(!dir.path().join("forbidden").exists());
}

#[test]
fn saturated_foreground_does_not_delay_reads_or_background_dispatch() {
    let dir = TempDir::new("dispatch");
    let mut c = Client::start(dir.path());
    for i in 0..16 {
        c.next += 1;
        c.send(&json!({"jsonrpc":"2.0","method":"tools/call","id":c.next,"params":{"name":"bash","arguments":{"command":format!("touch ready{i}; sleep 10"),"cwd":"."}}}));
    }
    let start = Instant::now();
    while !(0..16).all(|i| dir.path().join(format!("ready{i}")).exists()) {
        assert!(start.elapsed() < Duration::from_secs(8));
        std::thread::sleep(Duration::from_millis(20));
    }
    let start = Instant::now();
    let (r, err) = c.call("bash", &json!({"command":"pwd","cwd":"."}));
    assert!(!err && start.elapsed() < Duration::from_secs(4), "{r}");
    let (r, err) = c.call(
        "bash",
        &json!({"command":"echo launched","run_in_background":true,"timeout_ms":2000}),
    );
    assert!(!err && start.elapsed() < Duration::from_secs(4), "{r}");
    let id = parse_job_id(&r, "started background job ");
    let (r, err) = c.call("bash_wait", &json!({"ids":[id],"wait_ms":5000}));
    assert!(
        !err && r.contains("launched\n") && r.contains("exit 0"),
        "{r}"
    );
}

#[test]
#[cfg(windows)]
fn background_completion_adopts_lingering_helpers() {
    let dir = TempDir::new("bg-helper");
    let mut c = Client::start(dir.path());
    let (r, _) = c.call("bash", &json!({"session":"build","command":"cmd //c 'start /b ping -n 30 127.0.0.1 >nul'; echo compiled", "run_in_background":true}));
    let id = parse_job_id(&r, "started background job ");
    let (r, err) = c.call(
        "bash_wait",
        &json!({"session":"build","ids":[id],"wait_ms":5000}),
    );
    assert!(
        !err && r.contains("compiled\n") && r.contains("exit 0"),
        "{r}"
    );
    let helper = parse_job_id(&r, "tracked as daemon job ");
    let (r, _) = c.call("bash_wait", &json!({"session":"build","wait_ms":0}));
    assert_eq!(r, "no active background jobs");
    let (r, err) = c.call("bash_kill", &json!({"session":"build","id":helper}));
    assert!(!err && r.contains("(stopped)"), "{r}");
}

#[test]
fn queued_stateful_cancellation_and_independent_session() {
    let dir = TempDir::new("queued-cancel");
    let mut c = Client::start(dir.path());
    c.next += 1;
    c.send(&json!({"jsonrpc":"2.0","method":"tools/call","id":c.next,
        "params":{"name":"bash","arguments":{"command":"touch running; sleep 2; touch finished"}}}));
    let start = Instant::now();
    while !dir.path().join("running").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
    c.next += 1;
    let queued = c.next;
    c.send(&json!({"jsonrpc":"2.0","method":"tools/call","id":queued,
        "params":{"name":"bash","arguments":{"command":"touch unwanted"}}}));
    let (r, err) = c.call(
        "bash",
        &json!({"command":"export READY=yes; echo $READY","session":"second"}),
    );
    assert!(
        !err && r.starts_with("yes\n") && !dir.path().join("finished").exists(),
        "{r}"
    );
    c.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":queued,"reason":"cancel queued request"}}));
    let (r, err) = c.call(
        "bash",
        &json!({"command":"export READY=yes; echo $READY","timeout_ms":1000}),
    );
    assert!(!err && r.starts_with("yes\n"), "{r}");
    assert!(dir.path().join("finished").exists());
    assert!(!dir.path().join("unwanted").exists());
}

#[test]
fn promotions_share_capacity_and_respect_deadlines() {
    let dir = TempDir::new("promote-cap");
    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[("SHILL_MAX_BACKGROUND_JOBS", "1".as_ref())],
    );
    let (r, _) = c.call("bash", &json!({"command":"sleep 30","wait_ms":10}));
    let id = parse_job_id(&r, "still running as background job ");
    let (r, err) = c.call(
        "bash",
        &json!({"command":"echo busy","run_in_background":true}),
    );
    assert!(err && r.contains("SHILL_MAX_BACKGROUND_JOBS"), "{r}");
    let (r, _) = c.call(
        "bash",
        &json!({"command":"sleep 2","wait_ms":10,"timeout_ms":150}),
    );
    assert!(r.contains("timeout_ms 150"), "{r}");
    let (r, _) = c.call(
        "bash",
        &json!({"command":"sleep 0.1; echo done","wait_ms":10}),
    );
    assert!(r.starts_with("done\n") && r.contains("exit 0"), "{r}");
    c.call("bash_kill", &json!({"id":id}));
}

fn leased(lease: &str, name: &str, args: &Value) -> Value {
    json!({"_meta":{"codex/connectionLease":lease},"name":name,"arguments":args})
}

#[test]
fn codex_leases_isolate_tools_and_release_jobs() {
    let dir = TempDir::new("lease-tools");
    let events = dir.path().join("events");
    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[("SHILL_EVENTS_DIR", events.as_os_str())],
    );
    for id in ["one", "two"] {
        c.request("codex/connection/open", &json!({"leaseId":id}));
    }
    c.request(
        "tools/call",
        &leased("one", "bash", &json!({"command":"export OWNER=one"})),
    );
    let result = c.request(
        "tools/call",
        &leased(
            "two",
            "bash",
            &json!({"session":"one","command":"echo ${OWNER:-fresh}"}),
        ),
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("fresh\n"),
        "{result}"
    );
    let result = c.request(
        "tools/call",
        &leased(
            "one",
            "bash",
            &json!({"command":"echo $OWNER; sleep 30","run_in_background":true}),
        ),
    );
    let job = parse_job_id(
        result["content"][0]["text"].as_str().unwrap(),
        "started background job ",
    );
    for name in ["bash_output", "bash_kill", "bash_wait", "bash_snapshot"] {
        let args = if matches!(name, "bash_wait" | "bash_snapshot") {
            json!({"ids":[job]})
        } else {
            json!({"id":job})
        };
        let r = c.request("tools/call", &leased("two", name, &args));
        assert_eq!(r["isError"], true, "{r}");
    }
    let r = c.request(
        "tools/call",
        &leased("one", "bash_output", &json!({"id":job,"wait_ms":2000})),
    );
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("one\n"),
        "{r}"
    );
    for _ in 0..2 {
        c.request("codex/connection/release", &json!({"leaseId":"one"}));
    }
    let file = events.join(format!("server-{}.json", c.child.id()));
    let snap: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(snap["active"], json!([]));
    let err = c.request_raw(
        "tools/call",
        &leased("one", "bash", &json!({"command":"touch stale"})),
    );
    assert_eq!(err["error"]["code"], -32602, "{err}");
    assert!(!dir.path().join("stale").exists());
    c.request("codex/connection/open", &json!({"leaseId":"one"}));
    let r = c.request(
        "tools/call",
        &leased("one", "bash", &json!({"command":"echo ${OWNER:-fresh}"})),
    );
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("fresh\n"),
        "{r}"
    );
}

#[test]
fn lease_release_cancels_running_and_queued_commands() {
    let dir = TempDir::new("lease-cancel");
    let mut c = Client::start(dir.path());
    c.request("codex/connection/open", &json!({"leaseId":"one"}));
    for command in ["touch started; sleep 10; touch unwanted", "touch unwanted"] {
        c.next += 1;
        c.send(&json!({"jsonrpc":"2.0","method":"tools/call","id":c.next,
            "params":leased("one","bash",&json!({"command":command}))}));
        let start = Instant::now();
        while !dir.path().join("started").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let start = Instant::now();
    c.request("codex/connection/release", &json!({"leaseId":"one"}));
    assert!(start.elapsed() < Duration::from_secs(4));
    assert!(c.bash("echo alive").starts_with("alive\n"));
    assert!(!dir.path().join("unwanted").exists());
}

#[test]
fn configured_capacity_and_queue_metrics() {
    let dir = TempDir::new("queue-metrics");
    let path = dir.path().join("metrics.jsonl");
    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[
            ("SHILL_MAX_ISOLATED_WORKERS", "1".as_ref()),
            ("SHILL_MCP_METRICS", path.as_os_str()),
        ],
    );
    c.next += 1;
    c.send(&json!({"jsonrpc":"2.0","id":c.next,"method":"tools/call",
        "params":{"name":"bash","arguments":{"cwd":".","command":"touch started; sleep 1"}}}));
    let start = Instant::now();
    while !dir.path().join("started").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(c.bash("echo reserved").starts_with("reserved\n"));
    let (r, err) = c.call(
        "bash",
        &json!({"command":"sleep 0.05","cwd":".","timeout_ms":500}),
    );
    assert!(!err && r.contains("exit 0"), "{r}");
    let data = std::fs::read_to_string(path).unwrap();
    assert!(!data.contains("sleep") && !data.contains("reserved"));
    let rows: Vec<Value> = data
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(rows.iter().any(|r| r["lane"] == "read_reserve"));
    assert!(
        rows.iter().any(|r| r["lane"] == "isolated"
            && r["capacity"] == 1
            && r["occupied_at_admission"] == 1
            && r["queue_us"].as_u64().unwrap() > 100_000
            && r["busy_us"].as_u64().unwrap() > 10_000),
        "{data}"
    );
}

#[test]
fn advertised_tool_descriptions_and_schemas_match_eager_mode() {
    let dir = TempDir::new("eager-schemas");
    let mut c = Client::start(dir.path());
    let tools = c.request("tools/list", &json!({}));
    let list = tools["tools"].as_array().unwrap();

    let bash_tool = list.iter().find(|t| t["name"] == "bash").unwrap();
    let bash_desc = bash_tool["description"].as_str().unwrap();
    for needle in ["C:/x", "/c/x", "msvc-env", "bash_snapshot", "session"] {
        assert!(
            bash_desc.contains(needle),
            "bash description missing {needle:?}: {bash_desc}"
        );
    }

    let wait_tool = list.iter().find(|t| t["name"] == "bash_wait").unwrap();
    let wait_desc = wait_tool["description"].as_str().unwrap();
    assert!(
        wait_desc.contains("bash_snapshot"),
        "bash_wait description should point to bash_snapshot: {wait_desc}"
    );

    let include_daemons_desc =
        wait_tool["inputSchema"]["properties"]["include_daemons"]["description"]
            .as_str()
            .unwrap();
    assert!(
        include_daemons_desc.contains("bash_snapshot")
            && include_daemons_desc.contains("include_daemons")
            && !include_daemons_desc.contains("wait_ms: 0"),
        "stale include_daemons description: {include_daemons_desc}"
    );
}

#[test]
fn named_sessions_evict_lru_idle_without_evicting_active_jobs() {
    let dir = TempDir::new("named-session-lru");
    let mut c = Client::start(dir.path());

    // 1. Session #1 ("active") holds a running background job — must NOT be evicted.
    let (started, err) = c.call(
        "bash",
        &json!({
            "session": "active",
            "command": "sleep 30",
            "run_in_background": true
        }),
    );
    assert!(!err, "{started}");
    let active_job_id = parse_job_id(&started, "started background job ");

    // 2. Session #2 ("oldest-idle") has stateful warm worker + exported env; will be LRU idle.
    let (r, err) = c.call(
        "bash",
        &json!({"session": "oldest-idle", "command": "export MARKER=old"}),
    );
    assert!(!err && r.contains("--- exit 0"), "{r}");

    // 3. Session #3 ("touched-idle") also has stateful env, but will be touched before overflow.
    let (r, err) = c.call(
        "bash",
        &json!({"session": "touched-idle", "command": "export MARKER=kept"}),
    );
    assert!(!err && r.contains("--- exit 0"), "{r}");

    // 4. Fill remaining 61 slots (total = 64) with fast cwd-scoped idle sessions.
    for i in 0..61 {
        let (r, err) = c.call(
            "bash",
            &json!({"session": format!("idle-{i}"), "cwd": ".", "command": "true"}),
        );
        assert!(!err && r.contains("--- exit 0"), "idle-{i}: {r}");
    }

    // Touch "touched-idle" via bash_snapshot so "oldest-idle" remains the LRU idle session.
    let (snap, err) = c.call("bash_snapshot", &json!({"session": "touched-idle"}));
    assert!(!err && snap.contains("no active"), "{snap}");

    // 5. Creating the 65th named session succeeds by evicting "oldest-idle".
    let (r, err) = c.call(
        "bash",
        &json!({"session": "overflow-65", "cwd": ".", "command": "true"}),
    );
    assert!(!err && r.contains("--- exit 0"), "{r}");

    // "oldest-idle" was evicted -> bash_snapshot fails with unknown session.
    let err_resp = c.request_raw(
        "tools/call",
        &json!({"name": "bash_snapshot", "arguments": {"session": "oldest-idle"}}),
    );
    assert_eq!(err_resp["error"]["code"], -32602, "{err_resp}");
    assert!(
        err_resp["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("unknown session"),
        "{err_resp}"
    );

    // "active" was NOT evicted -> its background job is still running and visible.
    let (active_snap, err) = c.call(
        "bash_snapshot",
        &json!({"session": "active", "ids": [active_job_id]}),
    );
    assert!(!err && active_snap.contains("running for"), "{active_snap}");

    // "touched-idle" was NOT evicted -> its exported MARKER is still intact.
    let (kept, err) = c.call(
        "bash",
        &json!({"session": "touched-idle", "cwd": ".", "command": "echo ${MARKER:-gone}"}),
    );
    assert!(!err && kept.starts_with("kept\n"), "{kept}");

    // Recreating "oldest-idle" starts fresh (its previous MARKER=old is gone).
    let (fresh, err) = c.call(
        "bash",
        &json!({"session": "oldest-idle", "cwd": ".", "command": "echo ${MARKER:-gone}"}),
    );
    assert!(!err && fresh.starts_with("gone\n"), "{fresh}");

    // Clean up the active background job.
    let (killed, err) = c.call(
        "bash_kill",
        &json!({"session": "active", "id": active_job_id}),
    );
    assert!(!err && killed.contains("(stopped)"), "{killed}");
}
