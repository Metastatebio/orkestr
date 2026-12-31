#!/usr/bin/env python3
"""Check tracked files against the integration hygiene policy."""

import argparse
from collections import Counter
from datetime import date
import hashlib
import json
import os
from pathlib import PurePosixPath
import re
import subprocess
import sys


POLICY = "checks/ci/hygiene"
SCANNER = "checks/ci/ci_hygiene.py"
EXTENSIONS = {
    ".rs": "rust", ".py": "python", ".pyi": "python", ".pyw": "python",
    ".ts": "web", ".tsx": "web", ".mts": "web", ".cts": "web",
    ".js": "web", ".jsx": "web", ".mjs": "web", ".cjs": "web", ".sh": "shell",
}
GENERATED = {"build", "dist", "target", "node_modules", "__pycache__", "coverage",
             ".runtime-build-tools"}
RETIRED = (
    "apps/cli", "apps/ios", "apps/launcher", "apps/web", "charts",
    "crates/orkestr-demo", "examples", "packages", "schemas", "test", "v2",
    "angular.json", ".puppeteerrc.cjs", "README.v1.md", "tsconfig.server.json",
    "docker-entrypoint.sh", "ci", "compat", "migration", "provider-broker", "scripts",
    "skills", "tests", "tools", "transports",
)
DATE_STAMP = re.compile(r"(?<![0-9])[0-9]{8}(?![0-9])")
BACKUP = re.compile(r"\.(?:bak|orig|before(?:-[^/]*)?)$", re.IGNORECASE)
SHEBANG = re.compile(rb"^#![^\r\n]*[ /](python(?:[0-9.]+)?|node|bash|dash|sh)(?=\s|$)")
SQLITE = {
    "python": re.compile(rb"\bsqlite3\s*\.\s*connect\s*\("),
    "rust": re.compile(rb"\bConnection\s*::\s*open(?:_\w+)?\s*\("),
}
LINTERS = {"clippy", "rustfmt"}


def git(*args):
    return subprocess.check_output(["git", *args])


def under(path, roots):
    return any(path == root or path.startswith(root + "/") for root in roots)


def object_exists(ref, path):
    return subprocess.run(
        ["git", "cat-file", "-e", f"{ref}:{path}"], stderr=subprocess.DEVNULL,
        check=False,
    ).returncode == 0


def regular_blobs(ref):
    blobs = {}
    for entry in git("ls-tree", "-r", "-z", ref).split(b"\0"):
        if entry:
            metadata, path = entry.split(b"\t", 1)
            mode, _, oid = metadata.split()
            blobs[os.fsdecode(path)] = oid.decode() if mode in {b"100644", b"100755"} else None
    return blobs


def load_json(ref, name):
    path = f"{POLICY}/{name}.json"
    entry = git("ls-tree", ref, "--", path).split()
    if not entry or entry[0] not in {b"100644", b"100755"}:
        raise ValueError(f"{path} must be a tracked regular file")
    return json.loads(git("cat-file", "blob", entry[2].decode()))


def read_placement(ref):
    placement = load_json(ref, "placement")
    if (not isinstance(placement, dict) or set(placement) != {"rust", "python", "web"} or
            any(not isinstance(roots, list) or not roots or
                any(not isinstance(root, str) or
                    any(part in {"", ".", ".."} for part in root.split("/"))
                    for root in roots)
                for roots in placement.values())):
        raise ValueError("placement.json must list root-relative directories for each language")
    return placement


def dated(part):
    for match in DATE_STAMP.finditer(part):
        digits = match.group()
        try:
            date(int(digits[:4]), int(digits[4:6]), int(digits[6:]))
        except ValueError:
            continue
        return True
    return False


def test_file(parts, stem):
    return (
        any(part in {"test", "tests", "acceptance", "fixtures"} for part in parts[:-1])
        or bool(re.search(r"(?:^|_)tests?(?:_|$)", stem))
    )


def language_for_shebang(data):
    match = SHEBANG.match(data)
    if match is None:
        return None
    program = match[1]
    if program.startswith(b"python"):
        return "python"
    return "web" if program == b"node" else "shell"


def violations(path, oid, placement):
    parts = path.split("/")
    suffix = PurePosixPath(path).suffix.lower()
    if any(dated(part) for part in parts):
        yield ("dated-path", path)
    if any(BACKUP.search(part) for part in parts):
        yield ("backup", path)
    if any(part.lower() in GENERATED for part in parts) or suffix in {".pyc", ".pyo"}:
        yield ("generated", path)
    if under(path, RETIRED):
        yield ("retired-path", path)

    language = EXTENSIONS.get(suffix)
    data = b""
    if oid and (language in SQLITE or language == "shell" or not suffix):
        data = git("cat-file", "blob", oid)
    if not suffix and language is None:
        language = language_for_shebang(data)
    if language in placement and not any(path.startswith(root + "/") for root in placement[language]):
        yield (f"{language}-placement", path)
    if language == "shell" and len(data.splitlines()) > 50:
        yield ("shell-length", path)
    if (language not in SQLITE or
            test_file(parts, PurePosixPath(path).stem) or
            under(path, ("crates/store-sqlite", "core/store-sqlite", "core/crates/store-sqlite"))):
        return
    comment = b"#" if language == "python" else b"//"
    data = b"\n".join(line if not line.lstrip().startswith(comment) else b""
                      for line in data.splitlines())
    for match in SQLITE[language].finditer(data):
        start = data.rfind(b"\n", 0, match.start()) + 1
        end = data.find(b"\n", match.end())
        line = data[start:] if end == -1 else data[start:end]
        yield ("sqlite-open", path, hashlib.sha256(line.strip()).hexdigest())


def findings(blobs, paths, placement):
    return Counter(finding for path in paths if path in blobs
                   for finding in violations(path, blobs[path], placement))


def lint_baseline(ref):
    counts = load_json(ref, "lint-baseline")
    if (not isinstance(counts, dict) or set(counts) != LINTERS or
            any(type(value) is not int or value < 0 for value in counts.values())):
        raise ValueError("lint-baseline.json must contain a nonnegative integer for each linter")
    return counts


def read_allowlist(ref):
    entries = load_json(ref, "allowlist")
    if (not isinstance(entries, list) or
            any(not isinstance(entry, list) or len(entry) not in {2, 3} or
                any(not isinstance(item, str) or not item for item in entry)
                for entry in entries)):
        raise ValueError("allowlist.json must contain rule/path pairs or SQLite fingerprints")
    if entries != sorted(entries):
        raise ValueError("allowlist.json entries must be sorted")
    return Counter(map(tuple, entries))


def renamed_paths(base, head):
    """Map each path renamed between the commits to its new path."""
    fields = git("diff", "--name-status", "-z", "--find-renames", "-l0", base, head, "--").split(b"\0")
    renamed, index = {}, 0
    while index < len(fields) and fields[index]:
        status = fields[index].decode()
        if status[:1] in {"R", "C"}:
            if status[:1] == "R":
                renamed[os.fsdecode(fields[index + 1])] = os.fsdecode(fields[index + 2])
            index += 3
        else:
            index += 2
    return renamed


def follow_renames(entries, renamed):
    """An existing exception moves with its file; its rule and fingerprint stay."""
    moved = Counter()
    for (rule, path, *rest), count in entries.items():
        moved[(rule, renamed.get(path, path), *rest)] += count
    return moved


def show_findings(title, entries):
    for entry, count in sorted(entries.items()):
        rule, path, *_ = entry
        print(f"{title}: {rule} {ascii(path)} ({count})", file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="trusted base commit")
    parser.add_argument("head", nargs="?", help="candidate commit")
    args = parser.parse_args()
    base = git("rev-parse", "--verify", f"{args.base}^{{commit}}").decode().strip()
    if args.head is None:
        blobs = regular_blobs(base)
        entries = findings(blobs, blobs, read_placement(base))
        print("[")
        print(",\n".join("  " + json.dumps(entry) for entry in sorted(entries.elements())))
        print("]")
        return 0

    head = git("rev-parse", "--verify", f"{args.head}^{{commit}}").decode().strip()
    blobs = regular_blobs(head)
    using_base_policy = object_exists(base, SCANNER)
    after_placement = read_placement(head)
    placement = read_placement(base) if using_base_policy else after_placement
    after_allowlist = read_allowlist(head)
    after_lint = lint_baseline(head)
    if using_base_policy:
        before_allowlist = follow_renames(read_allowlist(base), renamed_paths(base, head))
        before_lint = lint_baseline(base)
    else:
        # On the adoption PR and its integration push, derive the allowance
        # from the pre-hygiene tree and start from the strict Rust CI baseline.
        original = regular_blobs(base)
        before_allowlist = follow_renames(findings(original, original, placement), renamed_paths(base, head))
        before_lint = dict.fromkeys(LINTERS, 0)

    changed = {os.fsdecode(path) for path in git(
        "diff", "--name-only", "--no-renames", "-z", base, head, "--",
    ).split(b"\0") if path}
    actual = findings(blobs, changed, placement)
    grown = after_allowlist - before_allowlist
    unlisted = actual - after_allowlist
    stale = Counter({entry: count for entry, count in after_allowlist.items()
                     if entry[1] in changed}) - actual
    show_findings("allowlist grew", grown)
    show_findings("hygiene violation", unlisted)
    show_findings("remove resolved allowlist entry", stale)

    raised_lint = False
    for tool in sorted(LINTERS):
        print(f"{tool} baseline: {before_lint[tool]} -> {after_lint[tool]}")
        if after_lint[tool] > before_lint[tool]:
            print(f"lint baseline grew for {tool}", file=sys.stderr)
            raised_lint = True
    print(f"Reviewed {len(changed)} changed path(s); "
          f"allowlist {before_allowlist.total()} -> {after_allowlist.total()}")
    return int(bool(grown or unlisted or stale or raised_lint))


if __name__ == "__main__":
    sys.exit(main())
