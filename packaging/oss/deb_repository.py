#!/usr/bin/env python3
"""Assemble a signed, local apt snapshot from verified Debian package catalogs."""

import argparse
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime
import gzip
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'service'))
import deb

SUITE = 'orkestr-v2'
COMPONENT = 'main'


def assemble(output: Path, origin: str, architectures: list[str], catalogs: list[Path],
             signer: str) -> None:
    deb.require(origin in deb.ORIGINS and architectures and set(architectures) <= set(deb.ARCHITECTURES)
                and re.fullmatch(r'[A-F0-9]{40}|[A-F0-9]{64}', signer), 'invalid apt archive configuration')
    deb.require(not output.exists() and not output.is_symlink() and catalogs, 'fresh apt snapshot required')
    archives = {}
    path_owners: dict[str, str] = {}
    for catalog_path in catalogs:
        value = json.loads(catalog_path.read_bytes())
        deb.require(value['format'] == deb.CATALOG and value['packages'], 'expected Debian package catalog')
        for entry in value['packages']:
            name = entry['package']
            arch = entry['architecture']
            filename = deb.package_filename(name, entry['version'], arch)
            deb.require(entry['provenance']['apt_origin'] == origin
                        and arch in (*architectures, 'all'), 'archive origin or architecture mismatch')
            deb.require(name.startswith('orkestr-private-') == (origin == 'Orkestr-Private'),
                        'package namespace does not match the apt origin')
            package = catalog_path.parent / filename
            deb.verify(package, entry)
            for path in entry['files']:
                if path_owners.get(path) == name:
                    continue  # Another version or architecture of the same package owns this path.
                deb.check_ownership(path_owners, path, name)
            if filename in archives:
                deb.require(archives[filename][1]['sha256'] == entry['sha256'],
                            'conflicting digests for one Debian coordinate')
                continue
            archives[filename] = (package, entry)

    with TemporaryDirectory(prefix='.apt-snapshot-', dir=output.parent) as temp:
        root = Path(temp) / 'repository'
        release = root / 'dists' / SUITE
        pool = root / 'pool' / COMPONENT
        pool.mkdir(parents=True)
        indexes: dict[str, list[bytes]] = {arch: [] for arch in sorted(set(architectures))}
        for filename, (package, entry) in sorted(archives.items()):
            relative = f'pool/{COMPONENT}/{filename}'
            destination = root / relative
            shutil.copyfile(package, destination)
            deb.require(deb.file_sha(destination) == entry['sha256'], 'Debian package copy digest mismatch')
            fields = deb.deb_fields(destination).rstrip(b'\n')
            index_entry = fields + (f'\nFilename: {relative}\nSize: {entry["bytes"]}\n'
                                    f'SHA256: {entry["sha256"]}\n\n').encode()
            for arch, index in indexes.items():
                if entry['architecture'] in (arch, 'all'):
                    index.append(index_entry)
        checksums = []
        for arch, entries in indexes.items():
            deb.require(entries, 'apt index has no packages for an advertised architecture')
            name = f'{COMPONENT}/binary-{arch}/Packages'
            raw = b''.join(entries)
            (release / name).parent.mkdir(parents=True)
            for path, data in ((name, raw), (name + '.gz', gzip.compress(raw, mtime=0))):
                (release / path).write_bytes(data)
                checksums.append(f' {deb.sha(data)} {len(data)} {path}')
        now = datetime.now(timezone.utc)
        release_file = release / 'Release'
        release_file.write_text('\n'.join([
            f'Origin: {origin}', f'Label: {origin}', f'Suite: {SUITE}', f'Codename: {SUITE}',
            f'Architectures: {" ".join(indexes)}', f'Components: {COMPONENT}',
            f'Date: {format_datetime(now, usegmt=True)}',
            f'Valid-Until: {format_datetime(now + timedelta(days=7), usegmt=True)}',
            'NotAutomatic: yes', 'SHA256:', *checksums, '',
        ]), encoding='ascii')
        signed = release / 'InRelease'
        subprocess.run(['gpg', '--no-options', '--batch', '--pinentry-mode', 'error', '--local-user',
                        signer + '!', '--digest-algo', 'SHA256', '--output', signed, '--clearsign', release_file],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        status = subprocess.check_output(['gpg', '--no-options', '--batch', '--status-fd', '1',
                                          '--verify', signed], stderr=subprocess.DEVNULL)
        signatures = [line.split()[2].decode() for line in status.splitlines()
                      if line.startswith(b'[GNUPG:] VALIDSIG ')]
        deb.require(signatures == [signer], 'apt snapshot signature mismatch')
        release_file.unlink()
        root.rename(output)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--origin', choices=deb.ORIGINS, required=True)
    parser.add_argument('--architecture', action='append', choices=deb.ARCHITECTURES, required=True)
    parser.add_argument('--catalog', action='append', type=Path, required=True)
    parser.add_argument('--signer-fingerprint', required=True)
    args = parser.parse_args()
    try:
        assemble(args.output, args.origin, args.architecture, args.catalog, args.signer_fingerprint)
    except deb.Rejected as error:
        raise SystemExit(f'apt snapshot blocked: {error}') from None
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError):
        raise SystemExit('apt snapshot rejected its catalog, package or signing key') from None
    print('Signed apt snapshot assembled locally')


if __name__ == '__main__':
    main()
