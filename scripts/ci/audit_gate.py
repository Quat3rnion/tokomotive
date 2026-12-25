#!/usr/bin/env python3
"""Run cargo-audit. Fail on each vulnerability that has no valid exception."""
import datetime
import json
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIELDS = ("id", "package", "finding", "scope", "rationale", "mitigation", "owner", "expires")


def problems(report, exceptions, today):
    found = []
    if not report["database"]["advisory-count"] or not report["lockfile"]["dependency-count"]:
        found.append("cargo-audit read no advisories or no dependencies")
    vulnerabilities = {
        (v["advisory"]["id"], v["package"]["name"]): v for v in report["vulnerabilities"]["list"]
    }
    allowed = set()
    for exception in exceptions:
        missing = [field for field in FIELDS if not exception.get(field)]
        name = f"exception {exception.get('id')} ({exception.get('package')})"
        if missing:
            found.append(f"{name} has no {', '.join(missing)}")
            continue
        key = (exception["id"], exception["package"])
        allowed.add(key)
        if key not in vulnerabilities:
            found.append(f"{name} is not needed; remove it")
        elif exception["expires"] < today:
            found.append(f"{name} expired on {exception['expires']}")
    for key, item in vulnerabilities.items():
        if key not in allowed:
            found.append(f"{key[0]}: {key[1]} {item['package']['version']}: "
                         f"{item['advisory']['title']}")
    return found


def main():
    if not shutil.which("cargo-audit"):
        print("audit gate: cargo-audit is not installed", file=sys.stderr)
        return 1
    run = subprocess.run(
        ["cargo-audit", "audit", "--json"], cwd=ROOT, stdout=subprocess.PIPE, check=False)
    # cargo-audit also exits with 1 when it finds vulnerabilities.
    if run.returncode not in (0, 1) or not run.stdout:
        print(f"audit gate: cargo-audit failed with exit code {run.returncode}", file=sys.stderr)
        return 1
    report = json.loads(run.stdout)
    for kind, items in report.get("warnings", {}).items():
        for item in items:
            title = (item.get("advisory") or {}).get("title", "")
            package = item["package"]
            print(f"warning: {kind}: {package['name']} {package['version']} {title}")
    exceptions = tomllib.loads((ROOT / "ci/security-exceptions.toml").read_text())
    found = problems(report, exceptions.get("exception", []), datetime.date.today())
    for problem in found:
        print(f"audit gate: {problem}", file=sys.stderr)
    return bool(found)


if __name__ == "__main__":
    sys.exit(main())
