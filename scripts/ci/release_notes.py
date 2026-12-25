#!/usr/bin/env python3
"""Print the changelog section of a tag. Fail if the tag is not ready for release."""
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def notes(tag, cargo, changelog):
    version = tomllib.loads(cargo)["package"]["version"]
    if tag != f"v{version}":
        raise ValueError(f"tag {tag} does not match version {version} in Cargo.toml")
    section = re.search(
        rf"^## {re.escape(version)}(?: [^\n]*)?\n(.*?)(?=^## |\Z)", changelog, re.M | re.S)
    if not section or not section[1].strip():
        raise ValueError(f"CHANGELOG.md has no text for version {version}")
    return section[1].strip() + "\n"


if __name__ == "__main__":
    try:
        print(notes(sys.argv[1], (ROOT / "Cargo.toml").read_text(),
                    (ROOT / "CHANGELOG.md").read_text()), end="")
    except ValueError as error:
        sys.exit(f"release: {error}")
