#!/usr/bin/env python3
"""Limit the number of Rust source files directly in each first-party directory."""

import argparse
from collections import Counter
import json
import subprocess
import sys


LIMIT = 25
ROOTS = ("apps/", "core/", "crates/", "ui/")
SCANNER = "tools/ci_rust_module_size.py"
ALLOWLIST = "tools/rust-module-sizes.json"


def git(*args):
    return subprocess.check_output(["git", *args])


def oversized(ref):
    files = git("ls-tree", "-r", "--name-only", "-z", ref).decode().split("\0")
    counts = Counter(path.rsplit("/", 1)[0] for path in files
                     if path.startswith(ROOTS) and path.endswith(".rs"))
    return {path: count for path, count in counts.items() if count > LIMIT}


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
    actual = oversized(head)
    recorded = read_allowlist(head)
    grew = {path: count for path, count in actual.items() if count > before.get(path, LIMIT)}
    for path, count in sorted(grew.items()):
        print(f"{path}: {count} Rust sources, maximum {before.get(path, LIMIT)}", file=sys.stderr)
    if actual != recorded:
        print(f"{ALLOWLIST} must match the remaining oversized directories:", file=sys.stderr)
        print(json.dumps(actual, indent=2, sort_keys=True), file=sys.stderr)
    if grew or actual != recorded:
        return 1
    print(f"Rust module directory limit: {LIMIT}; exceptions {len(before)} -> {len(actual)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
