#!/usr/bin/env python3
"""Limit the number of Rust source files directly in each first-party directory."""

import argparse
from collections import Counter
import json
import subprocess
import sys


LIMIT = 25
ROOTS = ("apps/", "core/", "crates/", "ui/")
SCANNER = "checks/ci/ci_rust_module_size.py"
ALLOWLIST = "checks/ci/rust-module-sizes.json"


def git(*args):
    return subprocess.check_output(["git", *args])


def oversized(ref):
    files = git("ls-tree", "-r", "--name-only", "-z", ref).decode().split("\0")
    counts = Counter(path.rsplit("/", 1)[0] for path in files
                     if path.startswith(ROOTS) and path.endswith(".rs"))
    return {path: count for path, count in counts.items() if count > LIMIT}


def moved_directories(base, head, directories):
    """Map each new directory to the listed base directory it replaces as a whole.

    A directory qualifies only when every Rust source directly in it at the
    base was renamed into the same new directory, so a split or a partial move
    never carries the old allowance.
    """
    output = git("diff", "--name-status", "-z", "--find-renames", "-l0", base, head, "--").decode()
    fields = output.split("\0")
    renamed, index = {}, 0
    while index < len(fields) and fields[index]:
        status = fields[index]
        if status[:1] in {"R", "C"}:
            if status[:1] == "R":
                renamed[fields[index + 1]] = fields[index + 2]
            index += 3
        else:
            index += 2
    sources = git("ls-tree", "-r", "--name-only", "-z", base).decode().split("\0")
    moved = {}
    for directory in directories:
        direct = [path for path in sources
                  if path.endswith(".rs") and path.rsplit("/", 1)[0] == directory]
        targets = {renamed[path].rsplit("/", 1)[0] for path in direct if path in renamed}
        if direct and len(targets) == 1 and all(path in renamed for path in direct):
            target = targets.pop()
            if target != directory:
                moved[target] = directory
    return moved


def read_allowlist(ref):
    # Read a tracked regular file from the exact Git tree.
    entry = git("ls-tree", ref, "--", ALLOWLIST).split()
    if not entry or entry[0] not in {b"100644", b"100755"}:
        raise ValueError(f"{ALLOWLIST} must be a tracked regular file at {ref}")
    values = json.loads(git("cat-file", "blob", entry[2].decode()))
    if (not isinstance(values, dict) or
            any(not path.startswith(ROOTS) or type(count) is not int or count <= LIMIT
                for path, count in values.items())):
        raise ValueError(f"{ALLOWLIST} must map first-party paths to counts above {LIMIT}")
    return values


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", help="trusted base commit")
    parser.add_argument("head", help="candidate commit")
    args = parser.parse_args()
    base, head = (git("rev-parse", "--verify", f"{ref}^{{commit}}").decode().strip()
                  for ref in (args.base, args.head))

    # The first PR derives existing exceptions from the trusted pre-rule tree.
    # Later PRs use the approved counts and can lower or remove them.
    before = read_allowlist(base) if git("ls-tree", base, "--", SCANNER) else oversized(base)
    # A directory moved as a whole takes its allowance to the new path; the old
    # path returns to the limit.
    allowed = dict(before)
    moved = moved_directories(base, head, before)
    for target, source in moved.items():
        allowed.setdefault(target, before[source])
    for source in set(moved.values()) - set(moved):
        allowed.pop(source, None)
    actual = oversized(head)
    recorded = read_allowlist(head)
    grew = {path: count for path, count in actual.items() if count > allowed.get(path, LIMIT)}
    for path, count in sorted(grew.items()):
        print(f"{path}: {count} Rust sources, maximum {allowed.get(path, LIMIT)}", file=sys.stderr)
    if actual != recorded:
        print(f"{ALLOWLIST} must match the remaining oversized directories:", file=sys.stderr)
        print(json.dumps(actual, indent=2, sort_keys=True), file=sys.stderr)
    if grew or actual != recorded:
        return 1
    print(f"Rust module directory limit: {LIMIT}; exceptions {len(before)} -> {len(actual)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
