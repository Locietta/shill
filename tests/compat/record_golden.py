"""Record GNU Bash 5.3 golden expectations for brush's compat YAML suite.

Run inside Linux (WSL Arch Bash 5.3 locally, or `docker run ... bash:5.3`):
  wsl -- python3 tests/compat/record_golden.py \
    --cases third_party/brush/brush-shell/tests/cases/compat \
    --out tests/compat/bash-5.3-golden.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from golden_common import (
    BASH_DEFAULT_ARGS,
    case_key,
    diff_dir_snapshots,
    load_compat_cases,
    materialize_fixtures,
    normalize_text,
    remove_tree_retry,
    snapshot_dir,
)


def detect_bash_version(bash_path: str) -> str:
    r = subprocess.run([bash_path, "--version"], capture_output=True, text=True, check=True)
    return r.stdout.splitlines()[0].strip()


def record_one(bash_path: str, item: tuple[str, Path, dict, dict, str]) -> tuple[str, dict]:
    rel, yaml_path, doc, case, key = item
    timeout = int(case.get("timeout_in_seconds") or 15)

    removed = set(case.get("removed_default_args") or [])
    cmd = [bash_path]
    for a in BASH_DEFAULT_ARGS:
        if a not in removed:
            cmd.append(a)
    for a in case.get("args") or []:
        cmd.append(str(a))

    tmpdir = Path(tempfile.mkdtemp(prefix="shill-golden-"))
    in_file = tmpdir.parent / f"{tmpdir.name}.in"
    out_file = tmpdir.parent / f"{tmpdir.name}.out"
    err_file = tmpdir.parent / f"{tmpdir.name}.err"
    try:
        before = materialize_fixtures(yaml_path, doc, case, tmpdir)
        env = {
            "LC_ALL": "C",
            "PS1": "test$ ",
            "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        }
        if key == "builtins/printf.yaml::printf %T (date/time formatting)":
            env["TZ"] = "UTC"
        for k, v in (case.get("env") or {}).items():
            env[str(k)] = str(v)
        if case.get("home_dir") is not None:
            hd = Path(str(case["home_dir"]))
            abs_hd = hd if hd.is_absolute() else (tmpdir / hd)
            env["HOME"] = str(abs_hd)

        stdin_text = case.get("stdin")
        in_file.write_bytes(stdin_text.encode("utf-8") if stdin_text is not None else b"")

        with open(in_file, "rb") as fin, open(out_file, "wb") as fout, open(err_file, "wb") as ferr:
            proc = subprocess.Popen(
                cmd,
                stdin=fin,
                stdout=fout,
                stderr=ferr,
                cwd=tmpdir,
                env=env,
                start_new_session=True,
            )
            try:
                status = proc.wait(timeout=timeout)
                timed_out = False
            except subprocess.TimeoutExpired:
                status = -1
                timed_out = True
            if not timed_out and status < 0:
                status = 128 + (-status)
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                pass
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass

        if timed_out:
            stdout = ""
            stderr = "TIMEOUT"
        else:
            stdout = normalize_text(out_file.read_bytes().decode("utf-8", errors="replace"), tmpdir)
            stderr = normalize_text(err_file.read_bytes().decode("utf-8", errors="replace"), tmpdir)

        after = snapshot_dir(tmpdir)
        file_changes = diff_dir_snapshots(before, after, tmpdir)
    finally:
        for f in (in_file, out_file, err_file):
            try:
                f.unlink(missing_ok=True)
            except OSError:
                pass
        remove_tree_retry(tmpdir)

    entry: dict = {"status": status}
    if not case.get("ignore_stdout"):
        entry["stdout"] = stdout
    if not case.get("ignore_stderr"):
        entry["stderr"] = stderr
    if file_changes:
        entry["files"] = file_changes
    if timed_out:
        entry["timed_out"] = True
    return key, entry


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument(
        "--cases",
        type=Path,
        default=Path("third_party/brush/brush-shell/tests/cases/compat"),
    )
    ap.add_argument("--bash", default="bash")
    ap.add_argument("--out", type=Path, default=Path("tests/compat/bash-5.3-golden.json"))
    ap.add_argument("--jobs", type=int, default=max(4, os.cpu_count() or 4))
    a = ap.parse_args()

    bash_ver = detect_bash_version(a.bash)
    print(f"Recording golden expectations with: {bash_ver}", flush=True)
    items = load_compat_cases(a.cases)
    print(f"Loaded {len(items)} runnable compat cases from {a.cases}", flush=True)

    t0 = time.monotonic()
    recorded: dict[str, dict] = {}
    timeouts = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as pool:
        for i, (key, entry) in enumerate(
            pool.map(lambda it: record_one(a.bash, it), items), 1
        ):
            recorded[key] = entry
            if entry.get("timed_out"):
                timeouts += 1
                print(f"  TIMEOUT: {key}", flush=True)
            if i % 500 == 0 or i == len(items):
                print(f"  recorded {i}/{len(items)} ({time.monotonic() - t0:.1f}s)", flush=True)

    payload = {
        "bash_version": bash_ver,
        "case_count": len(recorded),
        "cases": recorded,
    }
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_text(
        json.dumps(payload, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
    )
    size_kb = a.out.stat().st_size / 1024
    print(
        f"Wrote {a.out} ({len(recorded)} cases, {timeouts} timeouts, {size_kb:.0f} KB) in {time.monotonic() - t0:.1f}s"
    )
    if timeouts:
        sys.exit(1)


if __name__ == "__main__":
    main()
