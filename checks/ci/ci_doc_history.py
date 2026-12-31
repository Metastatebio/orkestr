#!/usr/bin/env python3
"""Check that file header blocks describe what a file does now, not its history.

Only the leading comment or docstring block of tracked source files is read.
A header may mention a retiring file's past only on a line that starts with
`Retires: W<n>-<nn>`. Existing exceptions live in
checks/ci/hygiene/doc-history-allowlist.json as sorted [path, header sha256] pairs and
may only shrink: an entry whose header no longer matches the rule, or whose
header text changed, fails until it is removed.
"""

import hashlib
import json
import re
import subprocess
import sys
from pathlib import PurePosixPath

ALLOWLIST = "checks/ci/hygiene/doc-history-allowlist.json"
SUFFIXES = {".rs", ".py", ".pyi", ".mjs", ".js", ".cjs", ".ts", ".tsx", ".sh"}
SKIPPED_DIRS = {"vendor", "docs", "test", "tests", "fixtures", "acceptance"}
RETIRES = re.compile(r"^Retires: W[0-9]-[0-9]{2}(?:/W[0-9]-[0-9]{2})*\b")
FORBIDDEN = re.compile(
    r"\bPOC\b|proof[- ]of[- ]concept|parallel run|for now|\btemporar(?:y|ily)\b"
    r"|\binterim\b|\bshim\b|\bphase [0-9]|\bwave\b|\bTODO\b"
    r"|\b(?:ORK|TASK|PORTF)-[0-9]+\b|(?<![\w&])#[0-9]{2,5}\b"
    r"|\b20[0-9]{2}-[0-9]{2}-[0-9]{2}\b|\b2026[0-9]{4}\b"
    r"|\bV[12]\b|\blegacy\b",
    re.IGNORECASE,
)
FORBIDDEN_CASE = re.compile(r"\bV[12]\b|\bTODO\b|\bPOC\b")


def in_scope(path):
    parts = PurePosixPath(path).parts
    name = parts[-1]
    stem = PurePosixPath(path).stem
    if PurePosixPath(path).suffix.lower() not in SUFFIXES:
        return False
    if any(part in SKIPPED_DIRS for part in parts[:-1]):
        return False
    return not (re.search(r"(?:^|_)tests?(?:_|$)", stem) or ".test." in name
                or name.startswith("test_"))


def header_span(lines, suffix):
    """Return (first, last) line indexes of the header block, or None."""
    i, n = 0, len(lines)
    if i < n and lines[i].startswith("#!") and suffix != ".rs":
        i += 1
    if suffix == ".rs":
        while i < n and (not lines[i].strip() or lines[i].lstrip().startswith("#![")):
            i += 1
        start = i
        while (i < n and lines[i].lstrip().startswith("//")
               and not lines[i].lstrip().startswith("///")):
            i += 1
        return (start, i - 1) if i > start else None
    while i < n and not lines[i].strip():
        i += 1
    if i >= n:
        return None
    first = lines[i].lstrip()
    if suffix in {".py", ".pyi"}:
        m = re.match(r'(?:[rRuU]{0,2})("""|\'\'\')', first)
        if m:
            start, quote = i, m.group(1)
            rest = first[m.end():]
            if quote in rest:
                return (start, start)
            i += 1
            while i < n and quote not in lines[i]:
                i += 1
            return (start, min(i, n - 1))
    if suffix not in {".py", ".pyi", ".sh"} and first.startswith("/*"):
        start = i
        while i < n and "*/" not in lines[i]:
            i += 1
        return (start, min(i, n - 1))
    marker = "#" if suffix in {".py", ".pyi", ".sh"} else "//"
    start = i
    while i < n and lines[i].lstrip().startswith(marker):
        i += 1
    return (start, i - 1) if i > start else None


def header_text(lines, span, suffix):
    if span is None:
        return ""
    out = []
    for line in lines[span[0]:span[1] + 1]:
        s = line.strip()
        s = re.sub(r"^(?:[rRuU]{0,2}(?:\"\"\"|''')|/\*+|\*/|\*|//[/!]?|#)\s?", "", s)
        s = re.sub(r"(?:\"\"\"|''')\s*$|\*/\s*$", "", s).rstrip()
        out.append(s)
    return "\n".join(out).strip("\n")


def findings(path, data):
    suffix = PurePosixPath(path).suffix.lower()
    lines = data.splitlines()
    span = header_span(lines, suffix)
    text = header_text(lines, span, suffix)
    body = "\n".join(line for line in text.splitlines() if not RETIRES.match(line))
    hit = FORBIDDEN.search(body)
    return text, (hit.group(0) if hit else None)


def tracked_files():
    out = subprocess.check_output(["git", "ls-files", "-z"])
    return [p.decode() for p in out.split(b"\0") if p and in_scope(p.decode())]


def main():
    entries = json.load(open(ALLOWLIST))
    if entries != sorted(entries) or any(len(e) != 2 for e in entries):
        print("doc-history allowlist must be sorted [path, sha256] pairs", file=sys.stderr)
        return 1
    allowed = {path: digest for path, digest in entries}
    failed = False
    matching = set()
    for path in tracked_files():
        try:
            data = open(path, encoding="utf-8").read()
        except (OSError, UnicodeDecodeError):
            continue
        text, hit = findings(path, data)
        if hit is None:
            continue
        matching.add(path)
        digest = hashlib.sha256(text.encode()).hexdigest()
        if allowed.get(path) != digest:
            print(f"doc-history: {path}: header mentions history ({hit!r}); "
                  "describe the current purpose only", file=sys.stderr)
            failed = True
    for path in sorted(set(allowed) - matching):
        print(f"doc-history: remove resolved allowlist entry {path}", file=sys.stderr)
        failed = True
    print(f"doc-history: {len(matching)} allowlisted header(s), {len(allowed)} entries")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
