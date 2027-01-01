"""Fetch only the official pinned Linux x86_64/aarch64 CLI artifacts; never log in.

The image build fetches Codex. Claude Code is not part of the image: the user's
own container fetches it, unmodified, when Claude is set up (install_claude)."""
import base64
import hashlib
import http.client
import io
from pathlib import Path
import os
import platform
import shutil
import sys
import tarfile
import tempfile
import time
from types import MappingProxyType
import urllib.error
import urllib.request

CODEX = 'https://github.com/openai/codex/releases/download/rust-v0.180.0/'
CLAUDE = 'https://registry.npmjs.org/@anthropic-ai/'
CLAUDE_VERSION = '2.1.295'
# Pins per Linux machine (uname -m inside the build container). Each entry is the
# official release asset for that architecture with its published digest.
ASSETS = {
    'x86_64': (
        ('codex', CODEX + 'codex-x86_64-unknown-linux-musl.tar.gz',
         'sha256', '5e71d014a798f154f0bf569f7b3b580b6506ddc3981fadbe8c7947c9bb8ea008'),
        ('codex-code-mode-host', CODEX + 'codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz',
         'sha256', '2de8c46ca180946201e04e0ccbdadc595c859b95a4530310ae07b9e6a9636c98'),
        ('claude', CLAUDE + 'claude-code-linux-x64/-/claude-code-linux-x64-' + CLAUDE_VERSION + '.tgz',
         'sha512', base64.b64decode('nC9RZ6ZArEavyAiFdEtGK6/XPhjfE79tP2tCh+PjmRUxSO/6W3IuXv/rmo8c6u2UzHyvgKodRj1z6UcBGlbnyA==').hex()),
    ),
    'aarch64': (
        ('codex', CODEX + 'codex-aarch64-unknown-linux-musl.tar.gz',
         'sha256', '4ed8e88d543f90fb5d695303f739f3ec50a515cf1d8cf04f6c24e3d5c9b7409c'),
        ('codex-code-mode-host', CODEX + 'codex-code-mode-host-aarch64-unknown-linux-musl.tar.gz',
         'sha256', 'e8bf862489d767f387807ddfd3b1c2c5fd51ecfba38d9fc432a35c83b92590e8'),
        ('claude', CLAUDE + 'claude-code-linux-arm64/-/claude-code-linux-arm64-' + CLAUDE_VERSION + '.tgz',
         'sha512', base64.b64decode('JgQigCZCbsTnJQMLBjzeIpx001jlw+QlSR08SsAW7p0hjUR73DczX4NpO2lq/+RPm8w48KhM8DxJqhUmAMV5+Q==').hex()),
    ),
}
# ELF e_machine of each supported architecture (little-endian, 64-bit).
ELF_MACHINE = {'x86_64': b'\x3e\x00', 'aarch64': b'\xb7\x00'}
# Exact official release assets for the unchanged URLs/digests above. The API
# route is tried first; if it fails, download() falls back to the same canonical
# URL. Both are anonymous; no token or runtime lookup is used.
GITHUB_ASSET_IDS = MappingProxyType({
    CODEX + 'codex-x86_64-unknown-linux-musl.tar.gz': 925098112,
    CODEX + 'codex-code-mode-host-x86_64-unknown-linux-musl.tar.gz': 925097737,
    CODEX + 'codex-aarch64-unknown-linux-musl.tar.gz': 925089742,
    CODEX + 'codex-code-mode-host-aarch64-unknown-linux-musl.tar.gz': 925089909,
})


def download_request(url):
    asset = GITHUB_ASSET_IDS.get(url)
    if asset is None:
        if url.startswith(CODEX):
            raise ValueError('unreviewed GitHub provider asset')
        return url
    return urllib.request.Request(
        'https://api.github.com/repos/openai/codex/releases/assets/' + str(asset),
        headers={'Accept': 'application/octet-stream',
                 'X-GitHub-Api-Version': '2022-11-28'})


def fetch(request, timeout=120):
    """Retry transient HTTP failures of one route."""
    for attempt in range(3):
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                return response.read(256 * 1024 * 1024 + 1)
        except urllib.error.HTTPError as error:
            error.close()
            if error.code not in (408, 429, 500, 502, 503, 504) or attempt == 2:
                raise
            time.sleep(attempt + 1)


def download(url):
    """API asset route first, then the same reviewed public link; main() checks the digest."""
    request = download_request(url)  # refuses unreviewed Codex assets before any request
    if url not in GITHUB_ASSET_IDS:
        return fetch(url)
    try:
        return fetch(request)
    except (OSError, http.client.HTTPException) as error:
        # Shared runner IPs get HTTP 403 from api.github.com for hours at a time.
        # The fallback is the reviewed canonical URL, also anonymous.
        print('GitHub API asset route failed (' + str(getattr(error, 'code', type(error).__name__)) +
              '); using the public release link', file=sys.stderr)
        return fetch(url)


def assets(machine=None):
    machine = platform.machine() if machine is None else machine
    if machine not in ASSETS:
        raise ValueError('unsupported build architecture: Linux x86_64 or aarch64 required')
    return ASSETS[machine]


def extract(raw, name, machine=None):
    with tarfile.open(fileobj=io.BytesIO(raw), mode='r:gz') as archive:
        # No extractall: select precisely one ELF, ignore license/package metadata.
        candidates = [m for m in archive.getmembers() if m.isfile()
                      and (Path(m.name).name == name or Path(m.name).name.startswith(name + '-'))]
        binaries = []
        for member in candidates:
            if member.size > 512 * 1024 * 1024:
                raise ValueError('provider artifact exceeds size cap')
            data = archive.extractfile(member).read()
            if data.startswith(b'\x7fELF') and (machine is None or data[18:20] == ELF_MACHINE[machine]):
                binaries.append(data)
        if len(binaries) != 1:
            raise ValueError('exactly one pinned native ELF required')
        return binaries[0]


def verified(row, machine, get=download):
    name, url, algorithm, expected = row
    raw = get(url)
    if len(raw) > 256 * 1024 * 1024 or hashlib.new(algorithm, raw).hexdigest() != expected:
        raise ValueError('pinned provider download checksum mismatch')
    return extract(raw, name, machine)


def claude_program(state):
    """Where this version's Claude Code is, or will be, in the state volume."""
    return Path(state) / 'providers' / ('claude-' + CLAUDE_VERSION) / 'claude'


def to_disk(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def install_claude(state):
    """Put the pinned program in place in one step; a failed download leaves nothing behind."""
    program = claude_program(state)
    if program.is_file():
        return program
    machine = platform.machine()
    row = next(row for row in assets(machine) if row[0] == 'claude')
    root = program.parent.parent
    temporary = Path(tempfile.mkdtemp(prefix='.claude-', dir=root))
    try:
        path = temporary / 'claude'
        # A start waits for this, so an unreachable network is given up quickly.
        path.write_bytes(verified(row, machine, lambda url: fetch(url, timeout=20)))
        path.chmod(0o555)
        temporary.chmod(0o755)
        to_disk(path)
        to_disk(temporary)
        os.rename(temporary, program.parent)
        to_disk(root)
    except OSError:
        if not program.is_file():  # another sign-in finished the same download first
            raise
    finally:
        shutil.rmtree(temporary, ignore_errors=True)
    # Older versions, and what a killed download left behind.
    for old in [*root.glob('claude-*'), *root.glob('.claude-*')]:
        if old != program.parent:
            shutil.rmtree(old, ignore_errors=True)
    return program


def main():
    output = Path('/artifacts/providers')
    output.mkdir()
    machine = platform.machine()
    for row in assets(machine):
        if row[0] == 'claude':
            continue
        path = output / row[0]
        path.write_bytes(verified(row, machine))
        path.chmod(0o555)


if __name__ == '__main__':
    main()
