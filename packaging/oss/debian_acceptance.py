#!/usr/bin/env python3
"""Exercise Debian snapshots with fresh apt state, fixture keys and an isolated dpkg root."""

import argparse
import json
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parent),
               str(Path(__file__).resolve().parents[1] / 'service')]
import deb
import deb_repository

EPOCH = 1735689600


def run(*command: str | Path, cwd: Path | None = None, env: dict | None = None,
        success: bool = True) -> bytes:
    process = subprocess.run(command, cwd=cwd, env=env, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
    if (process.returncode == 0) != success:
        print(process.stdout.decode(errors='replace'), file=sys.stderr)
        raise RuntimeError(f'{Path(command[0]).name} returned unexpected status {process.returncode}')
    return process.stdout


def fixture_signer(home: Path, label: str) -> tuple[str, Path]:
    run('gpg', '--no-options', '--batch', '--pinentry-mode', 'loopback', '--passphrase-fd', '0',
        '--quick-generate-key', label, 'ed25519', 'sign', '1d')
    data = run('gpg', '--batch', '--with-colons', '--list-keys', label).decode()
    fingerprint, = [line.split(':')[9] for line in data.splitlines() if line.startswith('fpr:')]
    keyring = home / (fingerprint + '.gpg')
    keyring.write_bytes(run('gpg', '--batch', '--export', fingerprint))
    return fingerprint, keyring


def fixture_catalog(directory: Path, origin: str, package: str) -> Path:
    directory.mkdir()
    stage = 'capabilities/' + package
    entries = []
    for version in ('1.0.0', '1.1.0'):
        payload = {'orkestr.yaml': (f'id: fixture.health\nversion: {version}\n'.encode(), 0o644),
                   'SKILL.md': (b'# Packaging fixture\n', 0o644)}
        entries.append(deb.build(directory, package, version, 'all', stage, payload,
                                 {'capability_manifest': 'orkestr.yaml'}, {'apt_origin': origin}, EPOCH))
    catalog = directory / 'packages.json'
    catalog.write_bytes(deb.json_bytes({'format': deb.CATALOG, 'packages': entries}))
    return catalog


def client(path: Path, sources: list[tuple[Path, Path]], architecture: str) -> dict:
    path.mkdir()
    for folder in ('etc', 'state', 'cache'):
        (path / folder).mkdir()
    (path / 'etc/empty').mkdir()
    (path / 'state/status').touch()
    (path / 'etc/apt.conf').write_text(f'''
Dir::Etc "{path}/etc";
Dir::Etc::parts "empty";
Dir::Etc::main "-";
Dir::Etc::sourcelist "sources.list";
Dir::Etc::sourceparts "-";
Dir::Etc::trusted "-";
Dir::Etc::trustedparts "-";
Dir::State "{path}/state";
Dir::State::status "status";
Dir::Cache "{path}/cache";
APT::Architecture "{architecture}";
APT::Sandbox::User "{pwd.getpwuid(os.getuid()).pw_name}";
APT::Update::Error-Mode "any";
Acquire::Languages "none";
Acquire::AllowInsecureRepositories "false";
Acquire::AllowDowngradeToInsecureRepositories "false";
'''.lstrip())
    (path / 'etc/sources.list').write_text(''.join(
        f'deb [arch={architecture} signed-by={keyring}] file:{repo} orkestr-v2 main\n'
        for repo, keyring in sources))
    return {**os.environ, 'APT_CONFIG': str(path / 'etc/apt.conf'), 'LC_ALL': 'C'}


def checked_download(entry: dict, directory: Path, env: dict) -> Path:
    arch = '' if entry['architecture'] == 'all' else ':' + entry['architecture']
    selector = f'{entry["package"]}{arch}={entry["version"]}'
    run('apt-get', 'download', selector, cwd=directory, env=env)
    path = directory / entry['filename']
    deb.verify(path, entry)
    contents = run('dpkg-deb', '--contents', path).decode().splitlines()
    files = {line.split(maxsplit=5)[5].removeprefix('.') for line in contents if line.startswith('-')}
    deb.require(files == entry['files'].keys(), 'dpkg-deb --contents does not match package catalog')
    return path


def install_roundtrip(path: Path, archives: list[Path], image: str | None) -> None:
    path.mkdir()
    state = path / 'root/var/lib/dpkg'
    state.mkdir(parents=True)
    (state / 'status').touch()
    (path / 'root/etc').mkdir()
    (path / 'root/etc/schema-version').write_text('135\n')
    (path / 'root/opt').mkdir()
    selector = path / 'root/opt/current'
    selector.symlink_to('accepted-release')
    if image:
        runner = ['docker', 'run', '--rm', '--network', 'none', '--read-only', '--tmpfs', '/run',
                  '--user', f'{os.getuid()}:{os.getgid()}', '--volume', f'{path}:/fixture:rw',
                  '--entrypoint', '/usr/bin/dpkg', image]
        mount = Path('/fixture')
    else:
        empty_config = path / 'empty-dpkg.cfg'
        empty_config.touch()
        runner = ['bwrap', '--unshare-user', '--uid', '0', '--gid', '0', '--unshare-net',
                  '--die-with-parent', '--ro-bind', '/', '/', '--tmpfs', '/run',
                  '--ro-bind', empty_config, '/etc/dpkg/dpkg.cfg',
                  '--tmpfs', '/etc/dpkg/dpkg.cfg.d', '--bind', path, path, '/usr/bin/dpkg']
        mount = path
    expected_versions = ('1.0.0', '1.1.0', '1.0.0')
    for archive, version in zip(archives, expected_versions, strict=True):
        shutil.copyfile(archive, path / archive.name)
        run(*runner, '--force-not-root', f'--root={mount}/root', f'--log={mount}/dpkg.log',
            '--install', mount / archive.name)
        status = (state / 'status').read_text()
        installed = path / 'root' / deb.STAGE / 'capabilities/orkestr-cap-fixture.health/orkestr.yaml'
        deb.require(f'\nVersion: {version}\n' in status and '\nStatus: install ok installed\n' in status
                    and f'version: {version}\n' in installed.read_text(), 'installed version mismatch')
        deb.require(selector.readlink() == Path('accepted-release') and
                    (path / 'root/etc/schema-version').read_text() == '135\n', 'selector or schema was changed')


def acceptance(catalog: Path, architecture: str, image: str | None) -> dict:
    with TemporaryDirectory(prefix='orkestr-deb-acceptance-') as temp:
        root = Path(temp)
        keys = root / 'keys'
        keys.mkdir(mode=0o700)
        public_repo, private_repo = root / 'public', root / 'private'
        public_catalog = fixture_catalog(root / 'public-fixture', 'Orkestr-Public', 'orkestr-cap-fixture.health')
        private_catalog = fixture_catalog(root / 'private-fixture', 'Orkestr-Private', 'orkestr-private-fixture')
        duplicate_build = fixture_catalog(root / 'repeat-fixture', 'Orkestr-Public', 'orkestr-cap-fixture.health')
        deb.require(public_catalog.read_bytes() == duplicate_build.read_bytes(), 'fixture rebuild digest drift')
        with patch.dict(os.environ, {'GNUPGHOME': str(keys)}):
            try:
                public_signer, public_key = fixture_signer(keys, 'Fixture Public Archive')
                private_signer, private_key = fixture_signer(keys, 'Fixture Private Archive')
                deb_repository.assemble(public_repo, 'Orkestr-Public', [architecture],
                                        [catalog, public_catalog], public_signer)
                deb_repository.assemble(private_repo, 'Orkestr-Private', [architecture],
                                        [private_catalog], private_signer)
            finally:
                run('gpgconf', '--kill', 'gpg-agent')
        env = client(root / 'client', [(public_repo, public_key), (private_repo, private_key)], architecture)
        run('apt-get', 'update', env=env)
        downloads = root / 'downloads'
        downloads.mkdir()
        product = json.loads(catalog.read_bytes())['packages']
        public = json.loads(public_catalog.read_bytes())['packages']
        private = json.loads(private_catalog.read_bytes())['packages']
        for entry in [*product, *private]:
            checked_download(entry, downloads, env)
        older, newer = [checked_download(entry, downloads, env) for entry in public]
        install_roundtrip(root / 'install', [older, newer, older], image)

        wrong_key = client(root / 'wrong-key', [(public_repo, private_key)], architecture)
        deb.require(b'NO_PUBKEY' in run('apt-get', 'update', env=wrong_key, success=False),
                    'apt did not report the wrong signing key')
        signed = public_repo / 'dists' / deb_repository.SUITE / 'InRelease'
        original = signed.read_bytes()
        signed.write_bytes(original.replace(b'Origin: Orkestr-Public', b'Origin: Orkestr-Altered', 1))
        tampered = client(root / 'tampered', [(public_repo, public_key)], architecture)
        deb.require(b'BADSIG' in run('apt-get', 'update', env=tampered, success=False),
                    'apt did not reject modified signed metadata')
        signed.unlink()
        release = signed.with_name('Release')
        release.write_bytes(original.split(b'\n\n', 1)[1].split(b'-----BEGIN PGP SIGNATURE-----', 1)[0])
        unsigned = client(root / 'unsigned', [(public_repo, public_key)], architecture)
        deb.require(b'is not signed' in run('apt-get', 'update', env=unsigned, success=False),
                    'apt did not reject unsigned repository metadata')
    return {'verified_product_packages': len(product), 'verified_fixture_packages': len(public) + len(private),
            'signed_origins': list(deb.ORIGINS), 'negative_cases': ['wrong key', 'modified signature', 'unsigned'],
            'dpkg_versions': ['1.0.0', '1.1.0', '1.0.0'], 'repeat_fixture_digest_match': True}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--catalog', required=True, type=Path)
    parser.add_argument('--repeat', required=True, type=Path)
    parser.add_argument('--architecture', required=True, choices=deb.ARCHITECTURES)
    parser.add_argument('--dpkg-image', help='Existing local image to use for isolated installation')
    parser.add_argument('--report', required=True, type=Path)
    args = parser.parse_args()
    deb.require(args.catalog.read_bytes() == args.repeat.read_bytes(), 'repeat product build digest drift')
    report = acceptance(args.catalog, args.architecture, args.dpkg_image)
    report['repeat_product_digest_match'] = True
    with args.report.open('xb') as stream:
        stream.write(deb.json_bytes(report))
    print(json.dumps(report, sort_keys=True))


if __name__ == '__main__':
    main()
