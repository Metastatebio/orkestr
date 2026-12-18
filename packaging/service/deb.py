"""Build and verify inert Debian package payloads for the release lock."""

import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
from tempfile import TemporaryDirectory
from typing import BinaryIO

STAGE = PurePosixPath('usr/lib/orkestr/deb-stage')
PRIVATE_STAGE = STAGE / 'private-packages'
CATALOG = 'orkestr-debian-packages-v1'
ORIGINS = ('Orkestr-Public', 'Orkestr-Private')
ARCHITECTURES = ('amd64', 'arm64')
PACKAGE = re.compile(r'orkestr-[a-z0-9][a-z0-9.+-]*')
VERSION = re.compile(r'[0-9][0-9A-Za-z.+~:-]*')
PATH_PART = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_.+-]*')
DENIED_PARTS = {'current', 'etc', 'state', 'credentials', 'secrets', 'private', 'node_modules',
                '__pycache__', 'dist', 'login-data', 'cookies'}
DENIED_SUFFIXES = {'.db', '.sqlite', '.sqlite3', '.pem', '.key', '.p12', '.pfx', '.pyc', '.env'}
Payload = dict[str, tuple[bytes, int]]


class Rejected(ValueError):
    """An invariant with a diagnostic that excludes input values."""


def require(condition: object, message: str) -> None:
    if not condition:
        raise Rejected(message)


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def stream_sha(stream: BinaryIO) -> str:
    digest = hashlib.sha256()
    for block in iter(lambda: stream.read(1024 * 1024), b''):
        digest.update(block)
    return digest.hexdigest()


def file_sha(path: Path) -> str:
    with path.open('rb') as stream:
        return stream_sha(stream)


def json_bytes(value: object) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + '\n').encode()


def relative_path(value: str) -> PurePosixPath:
    path = PurePosixPath(value)
    require(path.parts and path.as_posix() == value and all(
        PATH_PART.fullmatch(part) and part.lower() not in DENIED_PARTS
        and PurePosixPath(part.lower()).suffix not in DENIED_SUFFIXES
        for part in path.parts), 'unsafe Debian payload path')
    return path


def package_filename(name: str, version: str, arch: str) -> str:
    require(PACKAGE.fullmatch(name) and VERSION.fullmatch(version)
            and ':' not in version and arch in (*ARCHITECTURES, 'all'), 'invalid Debian coordinates')
    return f'{name}_{version}_{arch}.deb'


def check_ownership(owners: dict[str, str], path: str, package: str) -> None:
    # Directories may be shared. A file cannot also be another payload's parent directory.
    conflict = any(other == path or other.startswith(path + '/') or path.startswith(other + '/')
                   for other in owners)
    require(not conflict, 'Debian package file ownership conflict')
    owners[path] = package


def check_lock(entries: list[dict]) -> None:
    """Check all packages selected by one lock, regardless of archive or architecture."""
    owners: dict[str, str] = {}
    names: set[str] = set()
    for entry in entries:
        name = entry['package']
        require(name not in names, 'duplicate package in Debian lock')
        names.add(name)
        for path in entry['files']:
            check_ownership(owners, path, name)


def check_origin_paths(entry: dict) -> None:
    """Keep the archives disjoint even when their signers never see the other catalog."""
    name = entry['package']
    origin = entry['provenance']['apt_origin']
    require(origin in ORIGINS and name.startswith('orkestr-private-') == (origin == 'Orkestr-Private'),
            'package namespace does not match the apt origin')
    private_root = PurePosixPath('/') / PRIVATE_STAGE
    for filename in entry['files']:
        path = PurePosixPath(filename)
        if origin == 'Orkestr-Private':
            require(private_root / name in path.parents, 'private package is outside its assigned stage root')
        else:
            require(private_root != path and private_root not in path.parents and path not in private_root.parents,
                    'public package overlaps the private stage root')


def verify_install_set(archives: list[tuple[Path, dict]]) -> None:
    """Refuse the complete lock before the installer writes to dpkg state."""
    check_lock([entry for _, entry in archives])
    for archive, entry in archives:
        check_origin_paths(entry)
        verify(archive, entry)


def build(output: Path, name: str, version: str, arch: str, component: str, payload: Payload,
          compatibility: dict[str, str], provenance: dict[str, object], epoch: int,
          *, depends: str = '') -> dict:
    filename = package_filename(name, version, arch)
    root = STAGE / relative_path(component)
    require(payload and all(path in payload for path in compatibility.values()),
            'compatibility paths must reference package files')
    dest = output / filename
    require(not dest.exists() and not dest.is_symlink(), 'Debian coordinate already built')
    with TemporaryDirectory(prefix='.deb-', dir=output) as temp:
        work = Path(temp)
        tree = work / 'tree'
        control = tree / 'DEBIAN'
        control.mkdir(parents=True)
        fields = [f'Package: {name}', f'Version: {version}', f'Architecture: {arch}',
                  'Maintainer: Orkestr Release Engineering <release@orkestr.ai>',
                  'Section: admin', 'Priority: optional',
                  f'Description: Orkestr {name.removeprefix("orkestr-")} release staging files']
        if depends:
            fields.append(f'Depends: {depends}')
        (control / 'control').write_text('\n'.join(fields) + '\n', encoding='utf-8')
        files = {}
        for path, (data, mode) in sorted(payload.items()):
            rel = root / relative_path(path)
            require(mode in (0o644, 0o755), 'unsafe Debian payload mode')
            output_file = tree / rel
            output_file.parent.mkdir(parents=True, exist_ok=True)
            output_file.write_bytes(data)
            output_file.chmod(mode)
            files['/' + rel.as_posix()] = {'sha256': sha(data), 'bytes': len(data), 'mode': mode}
        for path in [tree, *tree.rglob('*')]:
            if path.is_dir():
                path.chmod(0o755)
            os.utime(path, (epoch, epoch))
        (control / 'control').chmod(0o644)
        archive = work / filename
        subprocess.run(['dpkg-deb', '--root-owner-group', '--threads-max=1', '-Zxz', '-z6',
                        '--build', tree, archive], check=True, stdout=subprocess.DEVNULL,
                       env={'PATH': os.defpath, 'LC_ALL': 'C', 'SOURCE_DATE_EPOCH': str(epoch)})
        result = {
            'package': name, 'version': version, 'architecture': arch, 'filename': filename,
            'sha256': file_sha(archive), 'bytes': archive.stat().st_size, 'files': files,
            'compatibility_paths': {key: '/' + (root / path).as_posix() for key, path in compatibility.items()},
            'provenance': provenance,
        }
        verify(archive, result)
        os.link(archive, dest)
    return result


def deb_fields(path: Path) -> bytes:
    return subprocess.check_output(['dpkg-deb', '--field', path])


def verify(path: Path, entry: dict) -> None:
    name, version, arch = (entry[key] for key in ('package', 'version', 'architecture'))
    require(path.is_file() and not path.is_symlink() and path.name == entry['filename']
            == package_filename(name, version, arch), 'Debian package filename mismatch')
    require(path.stat().st_size == entry['bytes'] and file_sha(path) == entry['sha256'],
            'Debian package digest mismatch')
    fields = dict(line.split(': ', 1) for line in deb_fields(path).decode().splitlines())
    require((fields['Package'], fields['Version'], fields['Architecture']) == (name, version, arch),
            'Debian control coordinates mismatch')
    with subprocess.Popen(['dpkg-deb', '--ctrl-tarfile', path], stdout=subprocess.PIPE) as process:
        assert process.stdout is not None
        with tarfile.open(fileobj=process.stdout, mode='r|') as control:
            members = [(member.name, member.isfile()) for member in control if member.name != '.']
        require(process.wait() == 0 and members == [('./control', True)],
                'Debian maintainer script, trigger or unexpected control member')
    require(set(fields) <= {'Package', 'Version', 'Architecture', 'Maintainer', 'Section',
                            'Priority', 'Description', 'Depends'}, 'unexpected Debian control field')
    actual = {}
    seen_dirs = set()
    with subprocess.Popen(['dpkg-deb', '--fsys-tarfile', path], stdout=subprocess.PIPE) as process:
        assert process.stdout is not None
        with tarfile.open(fileobj=process.stdout, mode='r|') as data:
            for member in data:
                require(member.uid == 0 and member.gid == 0, 'Debian member must be root-owned')
                if member.name == '.':
                    require(member.isdir() and member.mode == 0o755, 'unexpected Debian archive root')
                    continue
                require(member.name.startswith('./'), 'Debian member must be relative')
                rel = relative_path(member.name.removeprefix('./'))
                absolute = '/' + rel.as_posix()
                if member.isdir():
                    require(member.mode == 0o755 and absolute not in seen_dirs, 'unexpected Debian directory')
                    seen_dirs.add(absolute)
                    continue
                require(member.isfile() and STAGE in rel.parents and member.mode in (0o644, 0o755)
                        and absolute not in actual, 'unsafe Debian payload member')
                stream = data.extractfile(member)
                assert stream is not None
                with stream:
                    actual[absolute] = {'sha256': stream_sha(stream), 'bytes': member.size, 'mode': member.mode}
        require(process.wait() == 0, 'Debian data archive read failed')
    expected_dirs = {str(parent) for filename in actual for parent in PurePosixPath(filename).parents} - {'/'}
    require(actual == entry['files'] and seen_dirs == expected_dirs
            and set(entry['compatibility_paths'].values()) <= actual.keys(), 'Debian file inventory mismatch')
