"""Prepare the exact-source tree copied into the OCI runtime image."""

import argparse
from pathlib import Path
import shutil
import subprocess
from tempfile import TemporaryDirectory


def git(checkout: Path, *args: str) -> bytes:
    return subprocess.check_output(['git', '--no-replace-objects', '-C', checkout, *args],
                                   stderr=subprocess.DEVNULL)


def retain_manager_git(checkout: Path, source: str) -> None:
    """Keep the original ancestry and the current provider-broker Git objects."""
    commits = git(checkout, 'rev-list', source)
    root_tree = git(checkout, 'rev-parse', source + '^{tree}')
    entries = git(checkout, 'ls-tree', '-rtz', source, '--', 'provider-broker')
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


def prune(checkout: Path, source: str) -> None:
    """The image runs none of the host tools under `capabilities/`."""
    checkout = checkout.resolve()
    shutil.rmtree(checkout / 'capabilities')
    retain_manager_git(checkout, source)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('checkout', type=Path)
    parser.add_argument('source')
    args = parser.parse_args()
    try:
        prune(args.checkout, args.source)
    except (OSError, subprocess.SubprocessError):
        raise SystemExit('OCI runtime source selection failed') from None


if __name__ == '__main__':
    main()
