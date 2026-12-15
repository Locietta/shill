"""Fails when brush's compat suite on Windows got worse than the committed baseline.

The runner (run_golden.py --json) compares shill on Windows directly against recorded GNU
Bash 5.3 golden expectations (bash-5.3-golden.json) and lists cases with an unexpected
result: failures (beyond cases marked `known_failure`) and unexpected successes. The
baseline (baseline-windows.txt) holds accepted failures today, one `file.yaml: case name`
per line, a `HUNG file.yaml: case name` line for a case allowed to hang, and
`succeeded >= N`. A failure or hang not in it, or fewer successes, is a regression. A
baseline failure that now passes is reported, so the baseline can shrink.

Usage: python check_baseline.py RESULTS.json BASELINE.txt
"""
import json
import re
import sys
from collections import Counter


def main():
    sys.stdout.reconfigure(encoding="utf-8")
    results = json.load(open(sys.argv[1], encoding="utf-8"))
    allowed, hung_ok, min_ok = set(), set(), 0
    categories: dict[str, str] = {}
    current_cat = "uncategorized"
    for line in open(sys.argv[2], encoding="utf-8"):
        line = line.strip()
        if not line:
            continue
        if line.startswith("#"):
            m = re.match(r"^#\s*\[([a-z0-9_-]+)\]", line)
            if m:
                current_cat = m.group(1)
            continue
        if line.startswith("succeeded >= "):
            min_ok = int(line.removeprefix("succeeded >= "))
        elif line.startswith("HUNG "):
            hung_ok.add(line.removeprefix("HUNG "))
        else:
            allowed.add(line)
            categories[line] = current_cat

    # Names are compared trimmed, as the baseline's lines are.
    failures = [u.strip() for u in results["unexpected"] if not u.endswith("(unexpected success)")]
    new = [f for f in failures if f not in allowed]
    new_hung = [h for h in results["hung"] if h not in hung_ok]
    fixed = sorted(allowed - set(failures))

    cat_counts = Counter(categories.get(f, "uncategorized") for f in allowed)
    cat_summary = ", ".join(f"{k}: {v}" for k, v in cat_counts.items())
    print(f"compat: {results['succeeded']} of {results['ran']} passed (baseline: at least {min_ok}); "
          f"{len(failures)} failures, {len(allowed)} accepted ({cat_summary})")
    if fixed:
        print(f"\nNow passing ({len(fixed)}); take them out of the baseline:")
        print("\n".join(f"  {f}" for f in fixed))
    problems = []
    if new:
        problems.append(f"New failures ({len(new)}):\n" + "\n".join(f"  {f}" for f in new))
    if new_hung:
        problems.append("Files that hung: " + ", ".join(new_hung))
    if results["succeeded"] < min_ok:
        problems.append(f"Fewer cases passed than the baseline: {results['succeeded']} < {min_ok}")
    if problems:
        print("\nREGRESSION\n" + "\n\n".join(problems))
        sys.exit(1)


if __name__ == "__main__":
    main()
