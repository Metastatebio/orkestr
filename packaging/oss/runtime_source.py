"""Prepare the exact-source tree copied into the OCI runtime image."""

import argparse
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'service'))
import build_debs
import deb


def retain_manager_git(checkout: Path, source: str) -> None:
    """Keep the original ancestry and the current provider-broker Git objects."""
    commits = build_debs.git(checkout, 'rev-list', source)
    root_tree = build_debs.git(checkout, 'rev-parse', source + '^{tree}')
    entries = build_debs.git(checkout, 'ls-tree', '-rtz', source, '--', 'provider-broker')
    objects = [entry.split(b'\t', 1)[0].split()[2] for entry in entries.split(b'\0') if entry]
    with TemporaryDirectory(prefix='orkestr-manager-git-', dir=checkout.parent) as temp:
        git_dir = Path(temp) / '.git'
        subprocess.run(['git', 'init', '--quiet', '--template=', temp], check=True, capture_output=True)
        # Packing explicit object IDs omits all other trees and blobs, including
        # capability source in both the current commit and its history.
        subprocess.run(['git', '--no-replace-objects', '-C', checkout, 'pack-objects', '--no-reuse-delta',
                        git_dir / 'objects/pack/pack'],
                       input=commits + root_tree + b'\n'.join(objects) + b'\n',
                       check=True, capture_output=True)
        subprocess.run(['git', '-C', temp, 'update-ref', '--no-deref', 'HEAD', source],
                       check=True, capture_output=True)
        shutil.rmtree(checkout / '.git')
        git_dir.rename(checkout / '.git')


def prune(checkout: Path, source: str, validator: Path, scanner: Path) -> None:
    checkout = checkout.resolve()
    plan, proposed = build_debs.plan_capabilities(checkout, source, validator)
    reviewed = {row['manifest']: row for row in plan['capabilities']}
    directories = {name: checkout / deb.relative_path(name).parent for name in proposed.keys() | reviewed.keys()}
    roots = set(directories.values())
    for directory in roots:
        deb.require(directory.resolve() == directory and not roots.intersection(directory.parents),
                    'runtime capability directories must be disjoint Git source directories')
    payloads = {name: build_debs.reviewed_payload(checkout, source, row, validator, scanner)[0]
                for name, row in reviewed.items()}
    for directory in directories.values():
        shutil.rmtree(directory)
    for name, payload in payloads.items():
        for relative, (content, mode) in payload.items():
            path = directories[name] / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            path.chmod(mode)
    retain_manager_git(checkout, source)
    for entry in proposed.values():
        print(f"OCI runtime excluded {entry['id']}: {entry['status']}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('checkout', type=Path)
    parser.add_argument('source')
    parser.add_argument('validator', type=Path)
    parser.add_argument('scanner', type=Path)
    args = parser.parse_args()
    try:
        prune(args.checkout, args.source, args.validator, args.scanner)
    except deb.Rejected as error:
        raise SystemExit(f'OCI runtime source blocked: {error}') from None
    except (OSError, subprocess.SubprocessError):
        raise SystemExit('OCI runtime source selection failed') from None


if __name__ == '__main__':
    main()
