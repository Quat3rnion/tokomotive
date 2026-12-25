#!/usr/bin/env python3
"""Compare a cargo-llvm-cov JSON report with ci/coverage-policy.json."""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FUNCTION = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+|async\s+|unsafe\s+)*fn\s", re.M)

TEST_MODULE = re.compile(r'#\[cfg\(test\)\]\s*#\[path = "([^"]+)"\]\s*mod \w+;')


def problems(report, policy, root):
    found = []
    data = report["data"][0]
    measured = {Path(entry["filename"]) for entry in data["files"]}
    sources = {path: path.read_text() for path in sorted((root / "src").rglob("*.rs"))}
    # cargo-llvm-cov leaves out files with a test name. Accept that only for a
    # module that exists only in test builds.
    test_only = {path.parent / name for path, text in sources.items()
                 for name in TEST_MODULE.findall(text)}
    for path, text in sources.items():
        if FUNCTION.search(text) and path not in measured | test_only:
            found.append(f"{path.relative_to(root)} has functions but is not in the report")
    lines = data["totals"]["lines"]
    if not lines["count"]:
        found.append("the report has no lines")
    elif lines["covered"] * 100 < policy["lines"] * lines["count"]:
        percent = 100 * lines["covered"] / lines["count"]
        found.append(f"line coverage {percent:.2f}% is below the floor of {policy['lines']}%")
    return found


def main():
    report = json.loads(Path(sys.argv[1]).read_text())
    policy = json.loads((ROOT / "ci/coverage-policy.json").read_text())
    found = problems(report, policy, ROOT)
    lines = report["data"][0]["totals"]["lines"]
    # GitLab reads this line for the coverage badge.
    print(f"Line coverage: {100 * lines['covered'] / max(lines['count'], 1):.2f}%"
          f" (floor {policy['lines']}%, target {policy['target_lines']}%)")
    for problem in found:
        print(f"coverage gate: {problem}", file=sys.stderr)
    return bool(found)


if __name__ == "__main__":
    sys.exit(main())
