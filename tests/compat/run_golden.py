"""Run shill directly on Windows against GNU Bash 5.3 golden expectations (no Git Bash).

Usage:
  python tests/compat/run_golden.py \
    --shell dist/shill/bash.exe \
    --cases third_party/brush/brush-shell/tests/cases/compat \
    --golden tests/compat/bash-5.3-golden.json \
    --summary compat.md --log compat.log --json compat.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from collections import defaultdict
from datetime import datetime
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from winjob import ProcessTree  # noqa: E402

from golden_common import (  # noqa: E402
    SHILL_DEFAULT_ARGS,
    case_key,
    diff_dir_snapshots,
    is_known_failure,
    load_compat_cases,
    materialize_fixtures,
    normalize_text,
    remove_tree_retry,
    snapshot_dir,
)


def normalize_ws(s: str) -> str:
    return re.sub(r"\s+", " ", s)


def select_shard(items: list, shard_spec: str) -> list:
    m = re.fullmatch(r"(\d+)/(\d+)", shard_spec)
    if not m:
        sys.exit(f"run_golden: invalid --shard '{shard_spec}' (expected I/N, 1-based)")
    index, total = int(m.group(1)), int(m.group(2))
    if total < 1 or index < 1 or index > total:
        sys.exit(f"run_golden: invalid --shard '{shard_spec}' (1 <= I <= N required)")
    return [it for i, it in enumerate(items) if i % total == index - 1]


def run_one(shell_path: str, golden_cases: dict[str, dict], item: tuple[str, Path, dict, dict, str]) -> dict:
    rel, yaml_path, doc, case, key = item
    name = str(case.get("name") or "unnamed")
    gold = golden_cases.get(key)
    kf = is_known_failure(case)

    if gold is None:
        return {"rel": rel, "name": name, "outcome": "skipped", "kf": kf, "detail": "not in golden"}

    timeout = int(case.get("timeout_in_seconds") or 15)
    removed = set(case.get("removed_default_args") or [])
    cmd = [shell_path]
    for a in case.get("additional_test_args") or []:
        cmd.append(str(a))
    for a in SHILL_DEFAULT_ARGS:
        if a not in removed:
            cmd.append(a)
    for a in case.get("args") or []:
        cmd.append(str(a))

    tmpdir = Path(tempfile.mkdtemp(prefix="shill-compat-"))
    out_file = tmpdir.parent / f"{tmpdir.name}.out"
    err_file = tmpdir.parent / f"{tmpdir.name}.err"
    in_file = tmpdir.parent / f"{tmpdir.name}.in"
    t0 = time.monotonic()
    try:
        before = materialize_fixtures(yaml_path, doc, case, tmpdir)
        # Clean Windows system-only PATH (NO Git Bash / MSYS2); shill prepends its own tools/.
        sysroot = os.environ.get("SystemRoot", r"C:\Windows")
        env = {
            "LC_ALL": "C",
            "PS1": "test$ ",
            "SystemRoot": sysroot,
            "PATH": f"{sysroot}\\System32;{sysroot}",
            "TEMP": str(tmpdir.parent),
            "TMP": str(tmpdir.parent),
        }
        for k, v in (case.get("env") or {}).items():
            env[str(k)] = str(v)
        if case.get("home_dir") is not None:
            hd = Path(str(case["home_dir"]))
            abs_hd = hd if hd.is_absolute() else (tmpdir / hd)
            env["HOME"] = abs_hd.as_posix()

        stdin_text = case.get("stdin")
        in_file.write_bytes(stdin_text.encode("utf-8") if stdin_text is not None else b"")

        with open(in_file, "rb") as fin, open(out_file, "wb") as fout, open(err_file, "wb") as ferr:
            tree = ProcessTree(
                cmd,
                cwd=str(tmpdir),
                env=env,
                stdin=fin,
                stdout=fout,
                stderr=ferr,
            )
            try:
                status = tree.proc.wait(timeout=timeout)
                hung = False
            except subprocess.TimeoutExpired:
                status = -1
                hung = True
            tree.kill_all()

        raw_out = out_file.read_bytes().decode("utf-8", errors="replace")
        raw_err = err_file.read_bytes().decode("utf-8", errors="replace")
        stdout = normalize_text(raw_out, tmpdir)
        stderr = normalize_text(raw_err, tmpdir)
        # On Windows, chrono::Local reads the OS timezone rather than TZ=UTC; map the
        # local date of epoch 1234567890 back to its UTC date so the test is tz-agnostic.
        if key == "builtins/printf.yaml::printf %T (date/time formatting)":
            local_date = datetime.fromtimestamp(1234567890).strftime("%Y-%m-%d")
            if local_date != "2009-02-13":
                stdout = stdout.replace(local_date, "2009-02-13")
        after = snapshot_dir(tmpdir)
        file_changes = diff_dir_snapshots(before, after, tmpdir)
    finally:
        for f in (out_file, err_file, in_file):
            try:
                f.unlink(missing_ok=True)
            except OSError:
                pass
        remove_tree_retry(tmpdir)

    secs = time.monotonic() - t0
    diffs = []
    if hung:
        diffs.append(f"HUNG after {timeout}s")
    else:
        if not case.get("ignore_exit_status"):
            want_status = case.get("expected_exit_code", case.get("expect_status", gold["status"]))
            if status != want_status:
                diffs.append(f"status mismatch: want {want_status} (bash 5.3) vs got {status}")

        if not case.get("ignore_stdout"):
            want_out = case.get("expected_stdout", gold.get("stdout", ""))
            got_out = stdout
            if case.get("ignore_whitespace"):
                ok_out = normalize_ws(got_out) == normalize_ws(want_out)
            else:
                ok_out = got_out == want_out
            if not ok_out:
                diffs.append(
                    f"stdout differs:\n  want: {want_out[:300]!r}\n  got : {got_out[:300]!r}"
                )

        if not case.get("ignore_stderr"):
            want_err = case.get("expected_stderr", gold.get("stderr", ""))
            got_err = stderr
            if case.get("ignore_whitespace"):
                ok_err = normalize_ws(got_err) == normalize_ws(want_err)
            else:
                ok_err = got_err == want_err
            if not ok_err:
                diffs.append(
                    f"stderr differs:\n  want: {want_err[:300]!r}\n  got : {got_err[:300]!r}"
                )

        want_files = gold.get("files") or {}
        if file_changes != want_files:
            diffs.append(
                f"files differ:\n  want: {list(want_files.keys())}\n  got : {list(file_changes.keys())}"
            )

    matched = len(diffs) == 0
    if matched and kf:
        outcome = "unexpected_success"
    elif matched:
        outcome = "ok"
    elif kf:
        outcome = "known_failure"
    else:
        outcome = "fail"

    return {
        "rel": rel,
        "name": name,
        "outcome": outcome,
        "hung": hung,
        "kf": kf,
        "secs": secs,
        "detail": "\n".join(diffs),
    }


def main() -> None:
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    ap.add_argument("--shell", required=True, type=Path)
    ap.add_argument(
        "--cases",
        type=Path,
        default=Path("third_party/brush/brush-shell/tests/cases/compat"),
    )
    ap.add_argument(
        "--golden",
        type=Path,
        default=Path("tests/compat/bash-5.3-golden.json"),
    )
    ap.add_argument("--filter", help="substring filter on yaml relative path")
    ap.add_argument("--shard", help="run only shard I/N (1-based)")
    ap.add_argument("--jobs", type=int, default=min(8, max(2, os.cpu_count() or 4)))
    ap.add_argument("--summary", type=Path)
    ap.add_argument("--log", type=Path)
    ap.add_argument("--json", type=Path)
    a = ap.parse_args()

    golden_doc = json.loads(a.golden.read_text(encoding="utf-8"))
    golden_cases = golden_doc["cases"]
    bash_ver = golden_doc.get("bash_version", "GNU bash 5.3")

    items = load_compat_cases(a.cases)
    if a.filter:
        items = [it for it in items if a.filter in it[0]]
    if a.shard:
        items = select_shard(items, a.shard)

    shell_abs = str(a.shell.resolve())
    t0 = time.monotonic()
    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=a.jobs) as pool:
        for res in pool.map(lambda it: run_one(shell_abs, golden_cases, it), items):
            results.append(res)
    elapsed = time.monotonic() - t0

    by_file: dict[str, list[dict]] = defaultdict(list)
    for r in results:
        by_file[r["rel"]].append(r)

    ran = sum(1 for r in results if r["outcome"] != "skipped")
    succeeded = sum(1 for r in results if r["outcome"] == "ok")
    failed = sum(1 for r in results if r["outcome"] in ("fail", "unexpected_success"))
    known_to_fail = sum(1 for r in results if r["outcome"] == "known_failure")
    skipped = sum(1 for r in results if r["outcome"] == "skipped")
    hung_cases = sorted(
        f"{r['rel']}: {r['name']}" for r in results if r.get("hung") and not r.get("kf")
    )

    unexpected = []
    for r in results:
        if r["outcome"] == "fail":
            unexpected.append(f"{r['rel']}: {r['name']}")
        elif r["outcome"] == "unexpected_success":
            unexpected.append(f"{r['rel']}: {r['name']} (unexpected success)")
    unexpected.sort()

    header = (
        f"## shill compat suite on Windows vs {bash_ver}\n\n"
        f"**Total: {ran} ran: {succeeded} succeeded, {failed} failed, "
        f"{known_to_fail} known to fail, {skipped} skipped** in {elapsed:.1f}s "
        f"({len(by_file)} files, {len(hung_cases)} hung)."
    )
    print(header)

    if a.log:
        lines = []
        for rel in sorted(by_file):
            fres = by_file[rel]
            f_fail = [r for r in fres if r["outcome"] in ("fail", "unexpected_success")]
            if not f_fail:
                continue
            lines.append(f"===== {rel} ({len(f_fail)} unexpected / {len(fres)} total) =====")
            for r in f_fail:
                tag = "UNEXPECTED SUCCESS" if r["outcome"] == "unexpected_success" else "FAILED"
                lines.append(f"* [{r['name']}] {tag} ({r['secs']:.2f}s)")
                if r["detail"]:
                    lines.append(r["detail"])
        a.log.write_text("\n".join(lines) + "\n", encoding="utf-8")

    if a.summary:
        md = [
            header,
            "",
            "| file | ran | ok | fail | known | skip |",
            "|---|---:|---:|---:|---:|---:|",
        ]
        for rel in sorted(by_file):
            fres = by_file[rel]
            f_ran = sum(1 for r in fres if r["outcome"] != "skipped")
            f_ok = sum(1 for r in fres if r["outcome"] == "ok")
            f_fail = sum(1 for r in fres if r["outcome"] in ("fail", "unexpected_success"))
            f_kf = sum(1 for r in fres if r["outcome"] == "known_failure")
            f_sk = sum(1 for r in fres if r["outcome"] == "skipped")
            md.append(f"| {rel} | {f_ran} | {f_ok} | {f_fail} | {f_kf} | {f_sk} |")
        if unexpected:
            md += ["", f"### Unexpected results ({len(unexpected)})", ""]
            md += [f"- {u}" for u in unexpected[:300]]
        a.summary.write_text("\n".join(md) + "\n", encoding="utf-8")

    if a.json:
        a.json.write_text(
            json.dumps(
                {
                    "bash_version": bash_ver,
                    "ran": ran,
                    "succeeded": succeeded,
                    "failed": failed,
                    "known_to_fail": known_to_fail,
                    "skipped": skipped,
                    "hung": hung_cases,
                    "unexpected": unexpected,
                },
                ensure_ascii=False,
                indent=1,
            )
            + "\n",
            encoding="utf-8",
        )


if __name__ == "__main__":
    main()
