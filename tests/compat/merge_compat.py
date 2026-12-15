"""Merge sharded run_compat.py JSON outputs into a single summary and JSON report.

Usage: python merge_compat.py --summary compat.md --json compat.json SHARD_1.json SHARD_2.json ...
"""

import argparse
import json
import sys
from pathlib import Path

from run_compat import write_summary


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    ap.add_argument("--summary", required=True)
    ap.add_argument("--json", required=True)
    ap.add_argument("shards", nargs="+", type=Path)
    a = ap.parse_args()

    totals = [0] * 5
    hung = []
    unexpected = []
    rows = []
    timeout = 120

    for shard_path in sorted(a.shards):
        data = json.loads(shard_path.read_text(encoding="utf-8"))
        totals[0] += data.get("ran", 0)
        totals[1] += data.get("succeeded", 0)
        totals[2] += data.get("failed", 0)
        totals[3] += data.get("known_to_fail", 0)
        totals[4] += data.get("skipped", 0)
        hung.extend(data.get("hung", []))
        unexpected.extend(data.get("unexpected", []))
        if "timeout" in data:
            timeout = data["timeout"]
        for r in data.get("rows", []):
            counts = tuple(r[3]) if r[3] is not None else None
            rows.append((r[0], r[1], r[2], counts, r[4], r[5], r[6]))

    rows.sort(key=lambda r: r[0])
    hung.sort()
    unexpected.sort()

    md = write_summary(a.summary, rows, totals, unexpected, timeout)
    print("\n".join(md[:4]))

    with open(a.json, "w", encoding="utf-8") as fh:
        json.dump(
            {
                "ran": totals[0],
                "succeeded": totals[1],
                "failed": totals[2],
                "known_to_fail": totals[3],
                "skipped": totals[4],
                "hung": hung,
                "unexpected": unexpected,
            },
            fh,
            ensure_ascii=False,
            indent=1,
        )


if __name__ == "__main__":
    main()
