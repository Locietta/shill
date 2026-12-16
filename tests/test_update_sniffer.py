"""Unit tests for scripts/update-sniffer.py."""

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "update-sniffer.py"
SPEC = importlib.util.spec_from_file_location("update_sniffer", SCRIPT)
assert SPEC and SPEC.loader
UPDATE_SNIFFER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(UPDATE_SNIFFER)


SAMPLE_MANIFEST = {
    "version": "0.8.2",
    "description": "Agent-first native Windows Bash",
    "homepage": "https://github.com/Locietta/shill",
    "license": "MIT",
    "architecture": {
        "64bit": {
            "url": "https://github.com/Locietta/shill/releases/download/v0.8.2/shill-windows-x64.zip",
            "hash": "a" * 64,
            "extract_dir": "shill",
        }
    },
    "bin": [["bash.exe", "shill"]],
    "notes": [
        "shill's bash.exe (harnesses / BAZEL_SH): $dir\\bash.exe",
        "MCP clients (Antigravity, Codex CLI, T3 Code): command = $dir\\bash.exe, args = --mcp",
        "Antigravity hooks: shill --hook pre-invocation / shill --hook stop",
    ],
    "checkver": {"github": "https://github.com/Locietta/shill"},
    "autoupdate": {
        "architecture": {
            "64bit": {
                "url": "https://github.com/Locietta/shill/releases/download/v$version/shill-windows-x64.zip"
            }
        },
        "hash": {"url": "$url.sha256"},
    },
}


class UpdateSnifferTests(unittest.TestCase):
    def _write(self, tmp: Path, data: dict) -> Path:
        path = tmp / "shill.json"
        path.write_text(json.dumps(data, indent=4) + "\n", encoding="utf-8")
        return path

    def test_advances_version_and_preserves_layout(self):
        with tempfile.TemporaryDirectory() as d:
            path = self._write(Path(d), SAMPLE_MANIFEST)
            new_hash = "b" * 64
            UPDATE_SNIFFER.update(path, "v0.8.3", new_hash)
            updated = json.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(updated["version"], "0.8.3")
            asset = updated["architecture"]["64bit"]
            self.assertEqual(
                asset["url"],
                "https://github.com/Locietta/shill/releases/download/v0.8.3/shill-windows-x64.zip",
            )
            self.assertEqual(asset["hash"], new_hash)
            self.assertEqual(asset["extract_dir"], "shill")
            self.assertEqual(updated["bin"], [["bash.exe", "shill"]])
            self.assertEqual(updated["notes"], SAMPLE_MANIFEST["notes"])

    def test_skips_older_release(self):
        with tempfile.TemporaryDirectory() as d:
            path = self._write(Path(d), SAMPLE_MANIFEST)
            before = path.read_text(encoding="utf-8")
            UPDATE_SNIFFER.update(path, "v0.8.1", "c" * 64)
            self.assertEqual(path.read_text(encoding="utf-8"), before)

    def test_same_version_accepts_matching_digest_case_insensitively(self):
        with tempfile.TemporaryDirectory() as d:
            data = json.loads(json.dumps(SAMPLE_MANIFEST))
            data["architecture"]["64bit"]["hash"] = "A" * 64
            path = self._write(Path(d), data)
            before = path.read_text(encoding="utf-8")
            UPDATE_SNIFFER.update(path, "v0.8.2", "a" * 64)
            self.assertEqual(path.read_text(encoding="utf-8"), before)

    def test_same_version_rejects_mismatched_digest(self):
        with tempfile.TemporaryDirectory() as d:
            path = self._write(Path(d), SAMPLE_MANIFEST)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path, "v0.8.2", "f" * 64)

    def test_rejects_invalid_tag_or_hash(self):
        with tempfile.TemporaryDirectory() as d:
            path = self._write(Path(d), SAMPLE_MANIFEST)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path, "0.8.3", "b" * 64)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path, "v0.8.3-rc1", "b" * 64)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path, "v0.8.3", "not-a-hash")

    def test_rejects_broken_manifest_layout(self):
        with tempfile.TemporaryDirectory() as d:
            broken = json.loads(json.dumps(SAMPLE_MANIFEST))
            del broken["architecture"]["64bit"]["extract_dir"]
            path = self._write(Path(d), broken)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path, "v0.8.3", "b" * 64)

            broken_bin = json.loads(json.dumps(SAMPLE_MANIFEST))
            broken_bin["bin"] = ["bash.exe"]
            path2 = self._write(Path(d), broken_bin)
            with self.assertRaises(ValueError):
                UPDATE_SNIFFER.update(path2, "v0.8.3", "b" * 64)


if __name__ == "__main__":
    unittest.main()
