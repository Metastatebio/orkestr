#!/usr/bin/env python3
"""Exercise Debian snapshots with fresh apt state, fixture keys and an isolated dpkg root."""

import argparse
import json
import os
from pathlib import Path
import pwd
import shutil
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parent),
               str(Path(__file__).resolve().parents[1] / 'service')]
import deb
import deb_repository

EPOCH = 1735689600
PRODUCT_PACKAGES = {'orkestr-core', 'orkestr-ui', 'orkestr-broker', 'orkestr-service-tools', 'orkestr-wa-adapter'}
REHEARSAL_CAPABILITY = 'orkestr-cap-fixture.debian-rehearsal'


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
    stage = ('private-packages/' if origin == 'Orkestr-Private' else 'capabilities/') + package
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


def installed_inventory(root: Path, entries: list[dict]) -> None:
    state = root / 'var/lib/dpkg'
    status = {}
    for stanza in (state / 'status').read_text().split('\n\n'):
        fields = dict(line.split(': ', 1) for line in stanza.splitlines() if ': ' in line and not line.startswith(' '))
        if fields.get('Package', '').startswith('orkestr-'):
            status[fields['Package']] = (fields['Version'], fields['Status'])
    deb.require(status == {entry['package']: (entry['version'], 'install ok installed') for entry in entries},
                'installed package identities differ from the selected Debian lock')
    expected = {}
    for entry in entries:
        name = entry['package']
        lists = list((state / 'info').glob(f'{name}.list')) + list((state / 'info').glob(f'{name}:*.list'))
        deb.require(len(lists) == 1, 'expected one installed dpkg inventory for each package')
        files = {path for path in lists[0].read_text().splitlines() if (root / path.lstrip('/')).is_file()}
        deb.require(files == entry['files'].keys(), 'installed dpkg ownership differs from the package catalog')
        expected.update(entry['files'])
    actual = {}
    for path in (root / deb.STAGE).rglob('*'):
        info = path.lstat()
        if stat.S_ISDIR(info.st_mode):
            continue
        deb.require(stat.S_ISREG(info.st_mode), 'unexpected installed Debian file type')
        actual['/' + path.relative_to(root).as_posix()] = {
            'sha256': deb.file_sha(path), 'bytes': info.st_size, 'mode': stat.S_IMODE(info.st_mode)}
    deb.require(expected == actual, 'installed Debian payload differs from the package catalog')


def install_roundtrip(path: Path, prior: list[tuple[Path, dict]],
                      current: list[tuple[Path, dict]], image: str | None) -> list[dict]:
    required = PRODUCT_PACKAGES | {REHEARSAL_CAPABILITY}
    locks = [{entry['package']: entry for _, entry in release} for release in (prior, current)]
    deb.require(all(required <= lock.keys() for lock in locks),
                'rehearsal requires all five product packages and a capability')
    for release in (prior, current):
        deb.verify_install_set(release)
    for name in sorted(locks[0].keys() & locks[1].keys()):
        before, after = (lock[name] for lock in locks)
        if name not in required and before['version'] == after['version']:
            deb.require(before['sha256'] == after['sha256'], 'unchanged Debian coordinate has different bytes')
        else:
            run('dpkg', '--compare-versions', before['version'], 'lt', after['version'])

    path.mkdir()
    root = path / 'root'
    state = root / 'var/lib/dpkg'
    state.mkdir(parents=True)
    (root / 'etc').mkdir()
    schema = root / 'etc/schema-version'
    schema.write_text('135\n')
    (root / 'opt').mkdir()
    selector = root / 'opt/current'
    selector.symlink_to('accepted-release')
    if image:
        sandbox = ['docker', 'run', '--rm', '--network', 'none', '--read-only', '--tmpfs', '/run',
                   '--user', f'{os.getuid()}:{os.getgid()}', '--volume', f'{path}:/fixture:rw']
        runner = [*sandbox, '--entrypoint', '/usr/bin/dpkg', image]
        os_status = run(*sandbox, '--entrypoint', '/bin/cat', image, '/var/lib/dpkg/status')
        mount = Path('/fixture')
    else:
        empty_config = path / 'empty-dpkg.cfg'
        empty_config.touch()
        runner = ['bwrap', '--unshare-user', '--uid', '0', '--gid', '0', '--unshare-net',
                  '--die-with-parent', '--ro-bind', '/', '/', '--tmpfs', '/run',
                  '--ro-bind', empty_config, '/etc/dpkg/dpkg.cfg',
                  '--tmpfs', '/etc/dpkg/dpkg.cfg.d', '--bind', path, path, '/usr/bin/dpkg']
        os_status = Path('/var/lib/dpkg/status').read_bytes()
        mount = path

    # Seed OS dependency metadata from the matching base system. dpkg still
    # resolves and checks Depends normally against the disposable status file.
    os_packages = [stanza for stanza in os_status.split(b'\n\n')
                   if stanza and not stanza.startswith(b'Package: orkestr-')]
    (state / 'status').write_bytes(b'\n\n'.join(os_packages) + b'\n\n')
    for archive, _ in [*prior, *current]:
        shutil.copyfile(archive, path / archive.name)
    phases = []
    installed: set[str] = set()
    dpkg = [*runner, '--force-not-root', f'--root={mount}/root', f'--log={mount}/dpkg.log']
    for phase, release in (('install', prior), ('upgrade', current), ('downgrade', prior)):
        selected = {entry['package'] for _, entry in release}
        removed = installed - selected
        if removed:
            run(*dpkg, '--purge', *sorted(removed))
        run(*dpkg, '--install', *(mount / archive.name for archive, _ in release))
        installed = selected
        entries = [entry for _, entry in release]
        installed_inventory(root, entries)
        deb.require(selector.readlink() == Path('accepted-release') and schema.read_bytes() == b'135\n',
                    'selector or schema was changed')
        phases.append({'phase': phase, 'versions': {entry['package']: entry['version'] for entry in entries}})
    return phases


def catalog_entries(path: Path) -> list[dict]:
    value = json.loads(path.read_bytes())
    deb.require(value['format'] == deb.CATALOG and value['packages'], 'expected Debian package catalog')
    return value['packages']


def acceptance(catalog: Path, prior_catalog: Path, capabilities: Path, architecture: str, image: str | None) -> dict:
    with TemporaryDirectory(prefix='orkestr-deb-acceptance-') as temp:
        root = Path(temp)
        keys = root / 'keys'
        keys.mkdir(mode=0o700)
        public_repo, private_repo = root / 'public', root / 'private'
        private_catalog = fixture_catalog(root / 'private-fixture', 'Orkestr-Private', 'orkestr-private-fixture')
        with patch.dict(os.environ, {'GNUPGHOME': str(keys)}):
            try:
                public_signer, public_key = fixture_signer(keys, 'Fixture Public Archive')
                private_signer, private_key = fixture_signer(keys, 'Fixture Private Archive')
                deb_repository.assemble(public_repo, 'Orkestr-Public', [architecture],
                                        [catalog, prior_catalog, capabilities], public_signer)
                deb_repository.assemble(private_repo, 'Orkestr-Private', [architecture],
                                        [private_catalog], private_signer)
            finally:
                run('gpgconf', '--kill', 'gpg-agent')
        env = client(root / 'client', [(public_repo, public_key), (private_repo, private_key)], architecture)
        run('apt-get', 'update', env=env)
        downloads = root / 'downloads'
        downloads.mkdir()
        product, prior, capability, private = map(catalog_entries, (catalog, prior_catalog, capabilities, private_catalog))
        deb.require(len(capability) == 2 and all(row['package'] == REHEARSAL_CAPABILITY
                                                and row['provenance'].get('review_sha256') for row in capability),
                    'expected two versions of the reviewed rehearsal capability')

        def download(entries: list[dict]) -> list[tuple[Path, dict]]:
            return [(checked_download(entry, downloads, env), entry) for entry in entries]

        current_archives = download(product)
        prior_archives = download(prior)
        capability_archives = download(capability)
        private_archives = download(private)
        phases = install_roundtrip(root / 'install',
                                   [*prior_archives, capability_archives[0], private_archives[0]],
                                   [*current_archives, capability_archives[1], private_archives[1]], image)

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
    return {'verified_product_packages': len(product), 'verified_prior_product_packages': len(prior),
            'verified_fixture_packages': len(capability) + len(private), 'dpkg_phases': phases,
            'signed_origins': list(deb.ORIGINS), 'negative_cases': ['wrong key', 'modified signature', 'unsigned']}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--catalog', required=True, type=Path)
    parser.add_argument('--repeat', required=True, type=Path)
    parser.add_argument('--prior', required=True, type=Path)
    parser.add_argument('--rehearsal-capabilities', required=True, type=Path)
    parser.add_argument('--architecture', required=True, choices=deb.ARCHITECTURES)
    parser.add_argument('--dpkg-image', help='Existing local image to use for isolated installation')
    parser.add_argument('--report', required=True, type=Path)
    args = parser.parse_args()
    deb.require(args.catalog.read_bytes() == args.repeat.read_bytes(), 'repeat product build digest drift')
    report = acceptance(args.catalog, args.prior, args.rehearsal_capabilities, args.architecture, args.dpkg_image)
    report['repeat_product_digest_match'] = True
    with args.report.open('xb') as stream:
        stream.write(deb.json_bytes(report))
    print(json.dumps(report, sort_keys=True))


if __name__ == '__main__':
    main()
