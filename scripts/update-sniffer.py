"""Advance the Scoop manifest in Locietta/sniffer using the verified release digest."""

import json
from pathlib import Path
import re
import sys


def version(value):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", value):
        raise ValueError("expected a stable version")
    return tuple(map(int, value.split(".")))


def _validate_manifest_layout(manifest, asset):
    """Ensure the manifest keeps the unversioned Scoop `current\\` layout intact."""
    extract_dir = asset.get("extract_dir", manifest.get("extract_dir"))
    if extract_dir != "shill":
        raise ValueError(f"expected extract_dir 'shill', got {extract_dir!r}")
    bins = manifest.get("bin", [])
    has_shill_shim = any(
        isinstance(entry, list) and len(entry) >= 2 and entry[0] == "bash.exe" and entry[1] == "shill"
        for entry in bins
    )
    if not has_shill_shim:
        raise ValueError("expected bin entry aliasing bash.exe to shill")


def update(path, tag, sha256):
    if not tag.startswith("v") or not re.fullmatch("[0-9a-f]{64}", sha256):
        raise ValueError("invalid release tag or SHA-256")
    manifest = json.loads(path.read_text(encoding="utf-8"))
    current, new = version(manifest["version"]), version(tag[1:])
    if current > new:
        print("Skipping older release")
        return
    asset = manifest["architecture"]["64bit"]
    _validate_manifest_layout(manifest, asset)
    url = f"https://github.com/Locietta/shill/releases/download/{tag}/shill-windows-x64.zip"
    if current == new:
        if asset["hash"].lower() != sha256 or asset["url"] != url:
            raise ValueError("published manifest differs for this version")
        return
    manifest["version"] = tag[1:]
    asset.update(url=url, hash=sha256)
    path.write_text(json.dumps(manifest, indent=4, ensure_ascii=False) + "\n", encoding="utf-8")


if __name__ == "__main__":
    update(Path(sys.argv[1]), *sys.argv[2:])
