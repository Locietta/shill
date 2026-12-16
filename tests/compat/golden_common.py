"""Shared helpers for recording and running GNU Bash 5.3 golden compat tests."""

from __future__ import annotations

import getpass
import os
import re
import shutil
import socket
import stat
import time
from pathlib import Path
from typing import Any

import yaml

WINDOWS_ILLEGAL = re.compile(
    r'[<>:"|?*\x00-\x1f]|^(con|prn|aux|nul|com\d|lpt\d)(\.|$)|[ .]$', re.I
)

# Default shell args passed by brush-test-harness.
BASH_DEFAULT_ARGS = ["--norc", "--noprofile"]
SHILL_DEFAULT_ARGS = [
    "--norc",
    "--noprofile",
    "--no-config",
    "--disable-bracketed-paste",
    "--disable-color",
]


def windows_illegal_fixtures(case: dict[str, Any], common_files: list[dict[str, Any]]) -> bool:
    files = list(common_files) + list(case.get("test_files") or [])
    for f in files:
        raw = f.get("path") or ""
        if any(WINDOWS_ILLEGAL.search(seg) for seg in raw.split("/")):
            return True
    return False


def parse_version(v: str) -> tuple[int, ...]:
    parts = re.findall(r"\d+", str(v))
    return tuple(int(p) for p in parts)


def should_skip_set(doc: dict[str, Any]) -> str | None:
    if "bash" in (doc.get("incompatible_configs") or []):
        return "incompatible_configs: bash"
    if "windows" in (doc.get("incompatible_platforms") or []):
        return "incompatible_platforms: windows"
    return None


def should_skip_case(
    case: dict[str, Any],
    common_files: list[dict[str, Any]],
    bash_version: tuple[int, ...] = (5, 3, 20),
) -> str | None:
    if case.get("skip"):
        return "skip"
    if case.get("pty"):
        return "pty"
    if "bash" in (case.get("incompatible_configs") or []):
        return "incompatible_configs: bash"
    incompat_os = [str(x).lower() for x in (case.get("incompatible_os") or [])]
    incompat_plat = [str(x).lower() for x in (case.get("incompatible_platforms") or [])]
    if "windows" in incompat_os or "windows" in incompat_plat:
        return "incompatible_os: windows"
    if "linux" in incompat_os or "linux" in incompat_plat:
        return "incompatible_os: linux"
    if windows_illegal_fixtures(case, common_files):
        return "windows-illegal fixture name"
    if case.get("min_oracle_version") and bash_version < parse_version(case["min_oracle_version"]):
        return f"min_oracle_version: {case['min_oracle_version']}"
    if case.get("max_oracle_version") and bash_version > parse_version(case["max_oracle_version"]):
        return f"max_oracle_version: {case['max_oracle_version']}"
    return None


def is_known_failure(case: dict[str, Any]) -> bool:
    if case.get("known_failure"):
        return True
    kf_plats = [str(x).lower() for x in (case.get("known_failure_platforms") or [])]
    return "windows" in kf_plats


def load_compat_cases(
    cases_dir: Path,
) -> list[tuple[str, Path, dict[str, Any], dict[str, Any], str]]:
    """Yield (rel_yaml, yaml_path, doc, case, key) for every runnable case in sorted order."""
    result = []
    for yaml_path in sorted(cases_dir.rglob("*.yaml"), key=lambda p: p.relative_to(cases_dir).as_posix()):
        rel = yaml_path.relative_to(cases_dir).as_posix()
        doc = yaml.safe_load(yaml_path.read_text(encoding="utf-8"))
        if not doc or should_skip_set(doc):
            continue
        common_files = doc.get("common_test_files") or []
        seen: dict[str, int] = {}
        for case in doc.get("cases") or []:
            if should_skip_case(case, common_files):
                continue
            name = str(case.get("name") or "unnamed")
            occ = seen.get(name, 0) + 1
            seen[name] = occ
            key = case_key(rel, name if occ == 1 else f"{name}#{occ}")
            result.append((rel, yaml_path, doc, case, key))
    return result


def materialize_fixtures(
    yaml_path: Path, doc: dict[str, Any], case: dict[str, Any], workdir: Path
) -> dict[str, bytes]:
    """Create common_test_files + test_files in workdir and return initial file snapshot."""
    files = list(doc.get("common_test_files") or []) + list(case.get("test_files") or [])
    for entry in files:
        rel_path = entry["path"]
        dst = workdir / rel_path
        dst.parent.mkdir(parents=True, exist_ok=True)
        if entry.get("source_path"):
            src = (yaml_path.parent / entry["source_path"]).resolve()
            shutil.copy2(src, dst)
        else:
            contents = entry.get("contents")
            if contents is None:
                contents = ""
            dst.write_bytes(contents.encode("utf-8"))
        if entry.get("executable") and os.name != "nt":
            st = dst.stat()
            dst.chmod(st.st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return snapshot_dir(workdir)


def snapshot_dir(workdir: Path) -> dict[str, bytes]:
    """Capture files, directories, & symlinks in workdir as {posix_rel_path: bytes}."""
    snap: dict[str, bytes] = {}
    for root, dirs, filenames in os.walk(workdir, followlinks=False):
        dirs.sort()
        filenames.sort()
        rpath = Path(root)
        # Include symlinked directories too (without recursing into them).
        kept_dirs = []
        for d in dirs:
            p = rpath / d
            rel = p.relative_to(workdir).as_posix()
            if p.is_symlink():
                target = os.readlink(p).replace("\\", "/")
                snap[rel] = f"<SYMLINK:{target}>".encode("utf-8", errors="surrogateescape")
            else:
                snap[rel] = b"<DIR>"
                kept_dirs.append(d)
        dirs[:] = kept_dirs
        for fn in filenames:
            if fn.endswith(".profraw"):
                continue
            p = rpath / fn
            rel = p.relative_to(workdir).as_posix()
            try:
                if p.is_symlink():
                    target = os.readlink(p).replace("\\", "/")
                    snap[rel] = f"<SYMLINK:{target}>".encode("utf-8", errors="surrogateescape")
                elif p.is_file():
                    snap[rel] = p.read_bytes()
            except OSError:
                snap[rel] = b"<UNREADABLE>"
    return snap


def diff_dir_snapshots(before: dict[str, bytes], after: dict[str, bytes], workdir: Path) -> dict[str, str]:
    """Return created/modified/deleted files normalized for JSON storage."""
    changes: dict[str, str] = {}
    for k, v in sorted(after.items()):
        if before.get(k) != v:
            changes[k] = normalize_text(v.decode("utf-8", errors="replace"), workdir)
    for k in sorted(before.keys() - after.keys()):
        changes[k] = "<DELETED>"
    return changes


def normalize_text(text: str, workdir: Path) -> str:
    """Normalize line endings and replace temporary directory paths with <TMPDIR>."""
    text = text.replace("\r\n", "\n")
    variants = []
    raw = str(workdir)
    variants.append(raw)
    posix = raw.replace("\\", "/")
    if posix != raw:
        variants.append(posix)
    try:
        resolved = str(workdir.resolve())
        if resolved not in variants:
            variants.append(resolved)
        res_posix = resolved.replace("\\", "/")
        if res_posix not in variants:
            variants.append(res_posix)
    except OSError:
        pass
    # Replace longest variants first so prefix substrings never leave fragments.
    for v in sorted(variants, key=len, reverse=True):
        if v:
            text = text.replace(v, "<TMPDIR>")
    # Also handle Windows short-path vs long-path casing variations if workdir is under Temp.
    if os.name == "nt":
        for v in sorted(variants, key=len, reverse=True):
            if v and v.lower() in text.lower():
                text = re.sub(re.escape(v), "<TMPDIR>", text, flags=re.I)
    # Normalize interactive prompt `\u` expansion (`\[$var\]\u > `) across hosts/containers.
    try:
        user = getpass.getuser()
    except Exception:
        user = ""
    if user:
        text = re.sub(rf"(\x01\x02){re.escape(user)}( > )", r"\1<USER>\2", text)
    # Normalize prompt `\h`/`\H` hostname expansion (`Prompt: '<host> '`) across hosts/containers.
    try:
        host = socket.gethostname()
    except Exception:
        host = ""
    if host:
        short_host = host.split(".", 1)[0]
        for h in sorted({host, short_host}, key=len, reverse=True):
            if h:
                text = re.sub(
                    rf"(Prompt: '){re.escape(h)}( ')",
                    r"\1<HOST>\2",
                    text,
                    flags=re.I if os.name == "nt" else 0,
                )
    # Normalize prompt `\d` current-date expansion (`prompt.yaml::Date format with year`,
    # which writes lowercase `\d{%Y}` and thus expands `\d` to `%a %b %d` plus literal `{%Y}`).
    text = re.sub(
        r"(Date format with year: ')(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) "
        r"(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) "
        r"(?:0[1-9]|[12]\d|3[01])(\{%Y\}')",
        r"\1<DATE>\2",
        text,
    )
    return text


def _make_writable(func, path, _exc_info) -> None:
    try:
        os.chmod(path, stat.S_IRWXU)
    except OSError:
        pass
    try:
        parent = os.path.dirname(path)
        if parent:
            os.chmod(parent, stat.S_IRWXU)
    except OSError:
        pass
    func(path)


def remove_tree_retry(path: Path, attempts: int = 8) -> None:
    for i in range(attempts):
        try:
            if path.exists():
                shutil.rmtree(path, onerror=_make_writable)
            return
        except OSError:
            time.sleep(0.05 * (i + 1))


def case_key(rel_yaml: str, case_name: str) -> str:
    return f"{rel_yaml}::{case_name}"
