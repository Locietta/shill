# shill

**Fast, agent-first native Windows Bash & MCP runtime** (fork of [sill](https://github.com/lemonadesaltbagel/sill) / [brush](https://github.com/reubeno/brush)). Drop-in `bash.exe` and warm-worker stdio MCP server (`bash.exe --mcp`) for coding agents on Windows — with zero WSL, MSYS2, or Git for Windows dependency.

### Why `shill`?

- **PowerShell slows agents down:** models fight PowerShell quoting and cmdlet syntax, and PowerShell itself takes 340–470 ms just to start.
- **Git Bash / MSYS2 breaks at the Windows boundary:** it rewrites `/api/...` flags into install paths, flashes console windows, garbles non-UTF-8 locales, and orphans child trees on timeout.
- **Agent-first, not a 1:1 Linux emulator:** `shill` speaks the Bash + GNU dialect models were trained on while preserving intentional native-Windows contracts — `C:/` paths, `HOME` synthesis, `nocaseglob`, built-in coreutils, UTF-8/GBK pipe hygiene, exact `.exe`/`.bat` argv encoding, and kill-on-close Job Objects.

> **`shill` vs upstream `sill`:**
> - **Persistent warm MCP worker pool:** **1.7 ms** median warm dispatch + parallel read-only and `cwd`-scoped calls.
> - **Zero-polling background jobs & hooks:** auto-backgrounding `wait_ms`, multi-job `bash_wait` (`any`/`all`, 5 s progress heartbeats), `is_daemon` adoption, and Antigravity hooks (`--hook pre-invocation|stop`).
> - **Windows UX & fixes:** Scoop bucket (`Locietta/sniffer`), `shill --doctor`, `python3` → `python` fallback, `tar` `/c/...` archive mapping, named-pipe `cp`/`tee` process substitution, and `coproc` EOF fix.
> - **Clean-Windows Bash 5.3.20 gate:** verified directly against recorded GNU Bash 5.3.20 golden fixtures (no Git Bash oracle).

## Quick Install

### Option A — Scoop (recommended)

```powershell
scoop bucket add sniffer https://github.com/Locietta/sniffer
scoop install sniffer/shill
shill --doctor
```

Scoop shims `shill` onto `PATH` without shadowing an existing `bash.exe`. Point agent harnesses and MCP configs directly at `~\scoop\apps\shill\current\bash.exe`.

### Option B — Release ZIP & Harness Installer

Download `shill-windows-x64.zip` and `install-windows.ps1` from the [latest release](../../releases/latest) and run:

```powershell
powershell -ExecutionPolicy Bypass -File install-windows.ps1 -Zip shill-windows-x64.zip -AddToPath -ClaudeCode -Antigravity -Mcp codex,gemini,claude
```

Unpacks to `%LOCALAPPDATA%\Programs\shill` (override with `-Destination`) and links `shill.exe` to `bash.exe`:

- `-AddToPath` — adds the install directory to your user `PATH`.
- `-ClaudeCode` — sets both `CLAUDE_CODE_GIT_BASH_PATH` and `CLAUDE_CODE_USE_POWERSHELL_TOOL="0"` in `~\.claude\settings.json`.
- `-Antigravity` — registers `shill`'s MCP server (`~\.gemini\config\mcp_config.json`) and background-job hooks (`~\.gemini\config\hooks.json`).
- `-Mcp codex,gemini,claude` — merges `shill` into Codex CLI, Gemini CLI, and/or Claude Desktop (existing configs are backed up as `.bak`).
- `-Uninstall` — removes the install folder and user `PATH` entry (keeps harness configs and `.bak` files).

Run `shill --doctor` anytime to verify bundled `tools/`, console code pages, detected `PATH` toolchains, `python3` fallback, `msvc-env` / Visual Studio detection, and harness configs. (`shill` only creates `\tmp` on the current drive on demand; see [Known Limits](#known-limits).)

## Speed & Compatibility

### Local Speed Benchmarks

| Workload | `shill --mcp` (warm) | `shill` CLI | Git Bash 5.3 | PowerShell 7.7 / 5.1 |
|---|---:|---:|---:|---:|
| Startup (`echo hi`) | **1.7 ms** | 30.0 ms | 57.9 ms | 473.4 ms / 345.9 ms |
| `seq 1 100000 \| wc -l` | **5.6 ms** | 33.6 ms | 111.5 ms | 682.6 ms / — |
| `cat 5MB \| wc -l` | **7.6 ms** | 34.6 ms | 116.3 ms | 1,156.5 ms / — |
| 8 read-only MCP burst | **315.7 ms** *(parallel)* / 630.6 ms *(seq)* | — | 1,041.4 ms *(seq)* | — |

*Medians on AMD Ryzen 7 7435HS, Windows 11 Build 26320; `shill 0.8.0 (git:f12379a)` vs Git Bash 5.3.20 vs PowerShell 7.7.1 / 5.1. On external-process-dominated commands like `git status --short && ls | wc -l`, runtime is governed by `git.exe` (`239.5 ms` warm MCP / `273.0 ms` CLI vs `195.9 ms` Git Bash, `518.5 ms` PS 5.1, `664.2 ms` PS 7.7.1).*

### Compatibility & Conformance

- **Windows agent conformance:** **108 / 108** passing on every commit in CI through both `bash.exe -c` and `bash.exe --mcp` (vs **78 / 108** in Git Bash; breakdown below).
- **GNU Bash 5.3.20 golden suite:** **2,524 / 3,016** runnable cases pass natively on Windows (**95.6%** of non-`known_failure` cases, zero Git Bash on `PATH`) against recorded GNU Bash 5.3.20 fixtures. The 119-entry Windows baseline in [tests/compat/baseline-windows.txt](tests/compat/baseline-windows.txt) is audited by category:
  - **`6` `todo-bug`** — genuine Windows gaps (`exec -a`, partial UTF-8 `read` edge cases, fd > 2 inheritance, `[[ -x/-w ]]` edge cases).
  - **`39` `windows-contract`** — intentional native-Windows behavior (`C:/` paths, `OSTYPE=msys`, `nocaseglob=on`, `HOME` synthesis, built-in coreutils, honest `ulimit`).
  - **`10` `windows-unsupported`** — unfaked Linux kernel semantics (`SIGSTOP`/`SIGCONT` stopped jobs, `SIGTERM` trap delivery, `/dev/full`, sticky bit).
  - **`64` `fixture-artifact`** — Linux-hardcoded upstream fixtures (`/usr`, `/bin/sh`, `mkfifo _sync` in `coproc.yaml`).

## Agent Harnesses & MCP Server

### Harness Setup

| Harness | Installer Flag / Config File | Setting |
|---|---|---|
| **Claude Code** | `-ClaudeCode` → `~\.claude\settings.json` | `env.CLAUDE_CODE_GIT_BASH_PATH = "...\bash.exe"`, `env.CLAUDE_CODE_USE_POWERSHELL_TOOL = "0"` |
| **opencode** | Environment variable | `SHELL = "...\bash.exe"` |
| **Antigravity** | `-Antigravity` → `~\.gemini\config\mcp_config.json` & `hooks.json` | MCP `bash.exe --mcp` + `shill.exe --hook pre-invocation` & `shill.exe --hook stop [--wait-secs 240]` |
| **Codex CLI** | `-Mcp codex` → `~\.codex\config.toml` | `[mcp_servers.shill]` (`supports_parallel_tool_calls = true`, `startup_timeout_sec = 30`, `tool_timeout_sec = 660`) |
| **Gemini CLI** | `-Mcp gemini` → `~\.gemini\settings.json` | `mcpServers.shill` (`timeout = 660000`) |
| **Claude Desktop** | `-Mcp claude` → `%APPDATA%\Claude\claude_desktop_config.json` | `mcpServers.shill` |
| **Any MCP client** | Stdio transport | `command: "...\bash.exe"`, `args: ["--mcp"]` (allow tool calls up to 11 min) |

> **PowerShell 5.1 caveat:** Harnesses launching commands from Windows PowerShell 5.1 should use `--mcp` or a script file (`bash.exe script.sh`), not `& bash.exe -c '...'` with inner double quotes — PowerShell 5.1 strips inner double quotes (`& bash.exe -c 'printf "[%s]\n" "a b"'` prints `[a]n`).

### Antigravity and T3 Code

`-Antigravity` sets `timeoutSeconds` to 660 for new registrations and upgrades the old 600-second limit. This gives a 600-second wait a minute to return its result. Other explicit limits are preserved. The installer enables [eager loading](https://antigravity.google/docs/mcp/?tab=cli) for all tools unless you set an individual tool's `eager` option. It keeps environment variables, tool filters and other server options. It also merges the old `shill-async-jobs` hooks into `shill-background-jobs`, leaving unrelated commands in place.

On Windows, T3 Code copies the user MCP config into each agy profile and refreshes unmodified copies during profile setup. An enabled profile server takes precedence over a T3 server with the same name. Restart the provider after installing. If you edited the profile copy separately, check its settings. T3's profile copy list omits `hooks.json`, so use `bash_wait` to collect results even when standalone agy has hooks installed.

By default agy runs `bash_wait` as a native background task and delivers its result when the wait completes. Use `bash_snapshot` for inline status checks. Even `bash_wait` with `wait_ms: 0` goes through agy's background task queue. Shill's `run_in_background` still controls how the command starts.

The installer preserves an explicit background setting. Pass `-AntigravityWaitBackground off` with `-Antigravity` to force foreground waits, or `always` to re-enable native background waits.

To check overlap, start `sleep 30 && echo done` with `run_in_background: true`, call `bash_wait` for that job, then request an independent `bash` call with `echo ready` while the wait is pending. Compare the tool timestamps with each setting in a fresh agy runtime. Check that `ready` arrives before the wait finishes and that the wait delivers `done` exactly once. Keep the same `session` on all calls from one agent. An ACP runtime can share a shill process across sessions, and a process-wide thread ID cannot distinguish those callers.

- **Permissions (non-Turbo presets):** On Antigravity's default `Request Review` and `Auto` permission presets, all MCP tools prompt for approval by default — including read-only `bash_wait`, `bash_snapshot`, and `bash_output`. Add Antigravity allow rules for `mcp(shill/*)`, or allow read-only tools via `mcp(shill/bash_wait)`, `mcp(shill/bash_snapshot)`, and `mcp(shill/bash_output)`.
- **Terminal sandbox:** Antigravity's Windows Terminal Sandbox (AppContainer) only sandboxes built-in `run_command`, not local stdio MCP servers like `shill`.
- **Hook cooperation:** `shill --hook stop` yields automatically when Antigravity already has active native background tasks (`fullyIdle: false`, such as backgrounded `bash_wait`) and skips untracked parent jobs inside subagents (`rootConversationId`).
- **Preferring `shill` over `run_command` (`~/.gemini/GEMINI.md`):** Because eager tool loading does not inject `instructions.md`, fresh `-Antigravity` installs benefit from a one-line preference rule in `~/.gemini/GEMINI.md` so Antigravity prefers `shill`'s `bash` tool over built-in `run_command` (PowerShell):

  ```markdown
  ## Shell
  - Prefer the `shill` MCP `bash` tool over built-in `run_command` (PowerShell) for shell commands.
  ```

### MCP Tools (`bash.exe --mcp`)

All tools reject unknown arguments loudly; job IDs (`FlexibleJobId`) accept `3`, `"3"`, or `"%3"`.

| Tool | Parameters (defaults, aliases & bounds) | Behavior |
|---|---|---|
| `bash` | `command` *(req)*, `cwd?`, `wait_ms?` *(def `120000` if `timeout_ms` unset; max `600000`)*, `timeout_ms?` *(alias `timeout`; max `600000`)*, `run_in_background?` *(def `false`)*, `is_daemon?` *(def `false`)* | Persists `cwd`, exports, functions, aliases, and options (not `set -e` or unexported vars), even across `trap ... EXIT`. Auto-backgrounds past `wait_ms`; `timeout_ms` hard-kills the tree. `cwd` runs without mutating session `cwd`. |
| `bash_wait` | `ids?` *(omit = all active non-daemon jobs)*, `mode?` *(`"any"` [def] \| `"all"`)*, `wait_ms?` *(def `120000`, max `600000`; `0` = instant snapshot)*, `include_daemons?` *(def `false`)* | Event-driven wait (zero polling) returning incremental output, exit codes, and hook-spool acknowledgement. Use `bash_snapshot` for immediate checks. |
| `bash_snapshot` | `ids?`, `include_daemons?` *(def `false`)* | Same as `bash_wait` with `wait_ms: 0`. Lists running jobs and collects unread output for completed jobs, advancing the shared cursor. |
| `bash_output` | `id` *(req; aliases `job_id`, `bash_id`, `shell_id`)*, `wait_ms?` *(def `0`, max `300000`)* | Reads unread stdout/stderr since the last cursor and reports running/ended status; optionally waits for new output or job exit. |
| `bash_kill` | `id` *(req; aliases `job_id`, `bash_id`, `shell_id`)* | Terminates the Windows Job Object tree, drains final output, marks the job acked in the hook spool, and deletes temp output files. |

### Sharing an MCP connection

Each server process owns its workers and job IDs. Codex can share one stdio process across callers. When it negotiates `codex/connection-lease`, shill gives each lease its own shell, job list, and output cursors. The host's lease takes precedence over `session` on all tools. Releasing a lease cancels queued and running commands, stops that lease's background jobs, and cleans up its logs. Stale lease IDs are rejected.

The Windows installer's `-Mcp codex` option enables parallel dispatch. For an existing installation, add `supports_parallel_tool_calls = true` under `[mcp_servers.shill]` in the Codex config and restart the provider. This allows independent calls to overlap. Await any command whose result or shell changes the next call depends on.

Clients without leases share the default shell. To separate callers, pass a distinct, stable `session` string on **all tools**. For example, start a build with `bash({"session":"builder","command":"cargo build","run_in_background":true})` and collect it with `bash_wait({"session":"builder","mode":"all"})`.

- Each named shell starts from the server's original environment and settled root. It has independent shell state, job visibility, output cursors, and waits. A session name is a routing key, not an access credential. The filesystem is shared.
- A server retains up to 64 named sessions until exit. Names are case-sensitive, nonblank, and at most 128 UTF-8 bytes. Omitting `session` selects the original default shell.
- For lifecycle hooks, use the hook's `conversationId` as the logical session name. Separate server processes can set `SHILL_SESSION_ID` in both the server and hook environments. T3 Code's `T3CODE_THREAD_ID` is used automatically when available. Untagged servers retain workspace-based matching.

### How the MCP Server Runs Commands

- **Worker scheduling.** Stateful commands serialize within each shell. By default, up to 16 isolated calls run concurrently across shells, with two extra slots reserved for recognized reads and four separate slots for background launches. The server caches up to eight idle isolated workers. Passing `cwd` isolates a call from shell state changes. Queue time is excluded from execution deadlines.
- **Background capacity.** Set `SHILL_MAX_BACKGROUND_JOBS` to limit concurrent non-daemon jobs across the server. At capacity, explicit background launches return an error before execution. A command reaching `wait_ms` stays in the foreground until a slot opens, it finishes, or it is cancelled or times out.
- **Auto-backgrounding & progress heartbeats:** commands running past `wait_ms` promote to background jobs instead of dying; `timeout_ms` enforces a hard Job Object kill. `bash`, `bash_wait`, and `bash_output` emit MCP `notifications/progress` every 5 s.
- **Strict Job Objects & daemon adoption:** every worker lives inside a kill-on-close Job Object. Foreground commands and ordinary background commands give remaining helpers a separate daemon job ID. Default waits and stop hooks skip active daemons. For background commands with an explicit hard timeout or `is_daemon: true`, the original job tracks the entire process tree.
- **Roots & tool discovery:** starts in the client's MCP `roots` or `SHILL_MCP_ROOT` (falling back to `$HOME` if launched from an app install dir) and advertises detected `PATH` toolchains on startup.
- **Encoding & output shaping:** decodes non-UTF-8 lines with the system ANSI code page; sets UTF-8 `JAVA_TOOL_OPTIONS` while stripping JVM `Picked up` stderr noise (keeping any user-set value); and shapes >30k-char streams to 8k head + 22k tail with full output saved on disk. Streams over 120,000 unread bytes use bounded head and tail samples and omit exact line counts.

## What's Inside

### Execution & Args

- **Per-target argv encoding:** encodes command lines using CRT rules for `.exe` and `cmd.exe` rules for `.bat`/`.cmd` (`*` and `?` pass through as typed).
- **Long argument lists (>32K):** built-in and bundled GNU tools bypass Windows' 32,767-char limit via an internal args file; external programs fail clearly with `"Argument list too long"`.
- **Scripts, wrappers & build helpers:** `#!` dispatch (`sh` is `shill`), `cmd /c '... >/dev/null'` → `nul` fix, `exec`, `apply_patch` (preserves CRLF/LF), cached `msvc-env [arch]` (~55 ms vs ~2 s `vcvars64.bat`), and automatic npm/npx/yarn/pnpm `script-shell` injection.
- **Safe background jobs:** `cmd > log 2>&1 &` never holds the harness output pipe; `kill`, `pkill`, and `killall` end whole process trees without touching the harness or Windows session.

### Paths, Console & Encoding

- **Native paths without mangling:** `$PWD`, `$HOME`, and `$TMPDIR` use `C:/...` (no 8.3 short names), while `/c/...` and `/tmp` work wherever the shell opens files. External `/c/...` arguments rewrite only when the whole argument names an existing path (plus `tar` archive paths) — `/c` switches, `--opt=/c/...`, and non-existent look-alikes stay untouched.
- **Windowless UTF-8 console:** shells started without a console get an invisible UTF-8 console (zero flashing windows).
- **Clean diagnostics:** POSIX error wording, upfront CRLF/UTF-8-BOM script hints, and unescaped non-ASCII `git` paths.

### Shell & Bundled Tools

- **In-process coreutils & Windows builtins:** `uutils` coreutils + `find` (`/` paths including `-exec`), plus `ps`, `pgrep`, `pkill`, `killall`, `kill`, `lsof`, `file`, `cygpath`, `nohup`, `setsid`, `chmod`, `which`, and `ulimit`.
- **Native `tools/` suite:** patched UTF-8 GNU `grep`, `sed`, `diffutils`, and `make`; pinned `rg` (with `--path-separator=/`) and `jq`; and patched `busybox-w32` applets (`awk`, `xargs`, `patch`, `gzip`, `stat`, `printenv`, plus standalone `.exe` coreutils for child spawns).
- **Modern Bash features:** named-pipe `<(cmd)`/`>(cmd)` (including streaming `cp` and `tee`), unnamed/named `coproc`, `[[ a -ef b ]]`, hardened `ln -s`, `read -t`, `$OSTYPE=msys`, and regular-user `$EUID` even when elevated.

### Agent Defaults

- Sets `PYTHONUTF8=1`, automatic `python3` → `python` fallback (skipping 0-byte Store stubs), and English .NET/MSBuild output.
- Disables pagers, interactive prompts, telemetry, and update notices — always preserving values you set yourself (inspect with `env`).

## Settings (`SHILL_*`)

Empty values are ignored; boolean flags treat any non-empty value other than `"0"` as true.

| Variable | Default / Type | Effect |
|---|---|---|
| `SHILL_NO_ENV_DEFAULTS=1` | Off (flag) | Disables agent env defaults, color-force stripping, `GIT_EDITOR` guard, `core.quotepath=false`, `RIPGREP_CONFIG_PATH`, English Win32 errors, npm/yarn/pnpm `script-shell` injection, and `python3` → `python` fallback. |
| `SHILL_NO_TOOLS=1` | Off (flag) | Stops `shill` from prepending `<exe_dir>\tools` to `PATH` and setting `SHILL_TOOLS_DIR` (`<exe_dir>` stays on `PATH`). |
| `SHILL_TOOLS_DIR` | `<exe_dir>\tools` | Auto-exported when `tools\` exists (unless `SHILL_NO_TOOLS=1`); read by `--doctor`, `ripgreprc` setup, and bundled tool path mapping. |
| `SHILL_MCP_ROOT=<dir>` | Unset (path) | Overrides `--mcp`'s starting working directory (skips MCP `roots` and `$HOME` fallback). |
| `SHILL_MAX_ISOLATED_WORKERS=<n>` | 16 | Positive per-server concurrency limit for isolated foreground calls. The read reserve, idle cache and background slots are separate. |
| `SHILL_MCP_METRICS=<file>` | Off | Append one JSON line per admitted call when it releases capacity. Use a writable file path. |
| `SHILL_MAX_BACKGROUND_JOBS=<n>` | Unlimited | Positive per-server limit for non-daemon background jobs, including automatic promotions. |
| `SHILL_SESSION_ID=<id>` | T3 Code thread ID when present | Matches server events to the hook environment or conversation ID. |
| `SHILL_EVENTS_DIR=<dir>` | `%TEMP%/shill-mcp/events` | Overrides the atomic background-job event spool shared by `--mcp` and `--hook`. |
| `SHILL_CONSOLE_CP=<cp>` | `65001` (UTF-8) | Code page of `shill`'s invisible console (e.g. `936` for legacy GBK `.bat` files). Never alters an interactive terminal. |
| `SHILL_CONSOLE_FALLBACK=1` | Off (flag) | Forces the helper-process windowless console path instead of Win11 24H2 `AllocConsoleWithOptions`. |
| `SHILL_TRACE=<file>` | Unset (path) | Appends `{ "pid", "cwd", "argv" }` JSON lines for every `shill` invocation. |
| `LC_ALL`, `LC_MESSAGES`, `LANG` | Standard locale | Any non-empty locale other than `C`, `POSIX`, `C.*`, or `en*` preserves that language for `shill`'s own Win32 errors. |

### MCP scheduling metrics

Each record contains `unix_ms`, `pid`, `lane`, `capacity`, `occupied_at_admission`, `queue_us` and `busy_us`. Group records by process and lane. Check for sustained queue delays when occupancy reaches capacity before raising the limit. Occupancy is a snapshot of reserved slots. Stateful capacity is per shell. The `background_dispatch` lane measures launch time only. Time spent waiting inside the host before shill receives a request is excluded. Records omit command text, paths, output and lease IDs.

## Known Limits

- **`/tmp` maps to `\tmp` on the current drive** (created if missing, matching how Windows tools read `/tmp/x`): it is per-drive (`D:\tmp` ≠ `C:\tmp`) and inherits drive-root ACLs. Use `$TMPDIR` for private files.
- **No POSIX signals or stopped jobs (`fg` after Ctrl+Z):** `EXIT`, `ERR`, `DEBUG`, and `RETURN` traps run (including subshells and functions); `INT` and `TERM` traps are accepted syntactically; `kill` terminates process trees.
- **Unsupported / narrow gaps:** `/dev/full`, `exec -a`, passing file descriptors > 2 to external native programs, and asynchronous `COPROC` variable auto-unset on reap.
- **Leftover processes:** under bare `bash.exe -c`, processes left running after a command finishes keep running (killed commands take their whole tree with them). Under `--mcp`, leftovers become `is_daemon: true` jobs and end with the session.
- **Java under bare `bash.exe -c`:** JDK 18+ writes piped output in the ANSI code page; `shill` does not set `JAVA_TOOL_OPTIONS` in CLI mode so scripts parsing `java -version 2>&1` don't break on JVM stderr notes. Set `JAVA_TOOL_OPTIONS=-Dstdout.encoding=UTF-8 -Dstderr.encoding=UTF-8` yourself, or use `--mcp` which handles it automatically.
- **Elevation & Linux admin tools:** elevated `shill` cannot see non-elevated mapped network drives (standard Windows behavior); `sudo`, `apt`, and `systemctl` fail with Windows hints (`winget`, etc.).

## Build from Source & Repository Layout

Requires Windows with Rust (`rust-toolchain.toml`) and Visual Studio C++ build tools:

```powershell
cargo build --release -p shill
```

This builds `target\release\bash.exe` and `target\release\shill.exe`. Bundled tools are cross-built on Linux (`scripts/build-busybox.sh`, `scripts/build-gnu-tools.sh`, `scripts/fetch-tools.sh`); `scripts/package-windows.ps1` assembles the ZIP, `scripts/dist-check.sh` verifies it on a clean Windows `PATH`, and `.github/workflows/build.yml` runs the conformance + GNU Bash 5.3.20 golden gates and auto-updates `Locietta/sniffer` on `v*` releases.

| Path | What |
|---|---|
| `crates/shill` | `shill` binary (`bash.exe`/`shill.exe`), console & env setup, MCP server (`src/mcp.rs`), hooks (`src/hooks.rs`), diagnostics (`src/doctor.rs`), shared helpers (`src/util.rs`), and integration tests |
| `crates/shill-winargs` | argv → Windows command-line encoder verified against `spec/argv-test-vectors.json` |
| `crates/shill-errno` | POSIX wording for Windows error codes |
| `third_party/brush` | Vendored Bash interpreter (shill/sill changes marked `// shill:` / `// sill:`) |
| `third_party/findutils`, `uucore`, `uu_ls` | Vendored `uutils` crates with Windows adjustments |
| `third_party/gnu-tools`, `busybox-w32` | UTF-8 manifests, long-args-file shim, and patches for bundled tools |
| `scripts/` | Cross-build, packaging, installer, dist-check, and Scoop updater scripts |
| `tests/` | 108-case CLI+MCP `conformance/` suite, GNU Bash 5.3.20 `compat/` golden runner + `baseline-windows.txt`, and `echoargs/` |

See [CHANGELOG.md](CHANGELOG.md) for release notes.

<details>
<summary><strong>Detailed Conformance & Upstream <code>sill</code> Benchmark Archive</strong></summary>

The 108-case conformance suite runs on every commit in `shill` CI; the agent-harness runs below are upstream `sill` v0.6 benchmarks from [sill-bash-tests](https://github.com/lemonadesaltbagel/sill-bash-tests).

#### 1. Windows Agent Conformance (108 cases — verified in `shill` CI, CLI + MCP)

| Area | Cases | `shill` / `sill` | Git Bash |
|---|---:|---:|---:|
| Encoding (non-English pipes, filenames, git paths, legacy `$(...)`) | 11 | **11** | 5 |
| Arguments to native programs (`*`, quotes, `/` switches, `.bat`) | 13 | **13** | 10 |
| Tools agents use (`rg`, `ps`, `pgrep`, `make`, `jq`, `uname`, `stat`, …) | 17 | **17** | 14 |
| Processes (background jobs, `kill`, `pkill`, `disown`) | 12 | **12** | 10 |
| Line endings and bytes | 5 | **5** | 3 |
| Size limits (long scripts, thousands of arguments) | 4 | **4** | 3 |
| Running scripts (`#!`, `cmd /c NAME.bat`, CRLF files, subshell/fn traps) | 10 | **10** | 7 |
| Programs that prompt (`git commit` without `-m`, `vi`, pagers) | 4 | **4** | 1 |
| Look-alikes (inputs rewriting rules must leave alone) | 12 | **12** | 7 |
| Paths, files, errors (install hints, Bash syntax errors) | 20 | **20** | 18 |
| **Total** | **108** | **108** | **78** |

In a Chinese-locale Windows container (cp936, no Git installed, windowless console), upstream `sill` passed **106 / 106** applicable cases vs **72 / 106** in Git Bash.

#### 2. Real Agent Harnesses — 18 Tasks (Upstream `sill` v0.6 vs Git Bash vs PowerShell)

*Makefile project, npm dev server start/stop, Unicode paths, `.bat` with `%` args, 4,000 files, MSVC build; DeepSeek low-cost model, 2 runs/task on zh-CN laptop.*

| Harness | Upstream `sill` v0.6 | Git Bash | PowerShell |
|---|---|---|---|
| Claude Code | 34/36 passed, **1**/120 failed calls, **493 s** | 35/36, 8/154, 637 s | 35/36, 9/141, 777 s |
| opencode | **35/36**, **3**/104 failed calls, **403 s** | 35/36, 18/149, 622 s | 29/36, 15/132, 904 s |
| Codex CLI | **36/36**, **6**/136 failed calls, **634 s** | 36/36, 22/172, 846 s | 35/36, 44/208, 1094 s |

#### 3. PowerShell Harnesses + MCP Server (Upstream `sill` v0.6 MCP Baseline)

*Same 18 tasks; `shill` v0.8 adds persistent warm workers, parallel read-only/`cwd` calls, and auto-backgrounding on top of this baseline.*

| Harness | With `sill` v0.6 MCP Server | PowerShell Only |
|---|---|---|
| Codex CLI | **36/36** passed, **10**/119 failed calls, **501 s** | 35/36, 44/208, 1094 s |
| Gemini CLI | **36/36**, 5/90 failed calls, **335 s** | 31/36, 5/150, 1195 s |

In upstream `sill-bash-tests`, deterministic `winbench` reference Bash scripts also pass **17 / 17** vs **12 / 17** in Git Bash (which mangles `/api/v2/...` paths and orphans killed servers), and SWE-bench Verified failed shell calls drop from **18%** (PowerShell) to **4%**.

</details>
