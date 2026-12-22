#!/usr/bin/env python3
"""Fail when a top-level, Core, crate or app directory lacks a README with the five required headings."""
from pathlib import Path
import re
import subprocess
import sys

HEADINGS = ("Purpose", "Entry points", "Depends on / used by", "Invariants", "How to test")
# Directories whose child directories are documented areas of their own.
NESTED = ("apps", "core", "core/crates")


def documented_directories(files):
    found = set()
    for path in files:
        parts = path.split("/")
        if len(parts) < 2 or parts[0].startswith("."):
            continue
        found.add(parts[0])
        for parent in NESTED:
            depth = parent.count("/") + 1
            if "/".join(parts[:depth]) == parent and len(parts) > depth + 1:
                found.add("/".join(parts[:depth + 1]))
    return sorted(found)


def problems(root, files):
    for directory in documented_directories(files):
        readme = root / directory / "README.md"
        if not readme.is_file():
            yield f"{directory}: README.md missing"
            continue
        text = readme.read_text(encoding="utf-8")
        have = set(re.findall(r"^## (.+?)\s*$", text, re.MULTILINE))
        for heading in HEADINGS:
            if heading not in have:
                yield f"{directory}/README.md: missing '## {heading}'"


def main():
    root = Path(__file__).resolve().parents[1]
    files = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode().split("\0")
    errors = list(problems(root, [f for f in files if f]))
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
