"""Write the licence files of what we build into the image or fetch for it.

Runs in the image build, offline for Rust: Cargo names every crate linked into
the server or the web UI, and the texts come from the packages themselves.
The same for the browser's encryption library; the file viewer's texts are
already part of the web UI, the Debian packages' are in /usr/share/doc. A package without licence information stops the build."""
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fetch_providers

SHIPPED = ('orkestr-v2-server', 'orkestr-v2-ui')
TEXT = re.compile(r'(licen[cs]e|copying|notice|copyright|unlicense)', re.IGNORECASE)
CODEX = 'https://raw.githubusercontent.com/openai/codex/rust-v0.180.0/'
CODEX_TEXTS = (('LICENSE', 'd17f227e4df5da1600391338865ce0f3055211760a36688f816941d58232d8dc'),
               ('NOTICE', '9d71575ecfd9a843fc1677b0efb08053c6ba9fd686a0de1a6f5382fd3c220915'))


def linked(metadata):
    """Third-party packages reached from the shipped programs over normal dependencies."""
    packages = {package['id']: package for package in metadata['packages']}
    nodes = {node['id']: node for node in metadata['resolve']['nodes']}
    ours = set(metadata['workspace_members'])
    waiting = [key for key in ours if packages[key]['name'] in SHIPPED]
    if len(waiting) != len(SHIPPED):
        raise ValueError('shipped program missing from the workspace')
    seen = set()
    while waiting:
        key = waiting.pop()
        if key not in seen:
            seen.add(key)
            waiting += [dep['pkg'] for dep in nodes[key]['deps']
                        if any(kind['kind'] is None for kind in dep['dep_kinds'])]
    return sorted((packages[key] for key in seen - ours), key=lambda p: (p['name'], p['version']))


def texts(package):
    root = Path(package['manifest_path']).parent
    files = {path for path in root.iterdir() if path.is_file() and TEXT.match(path.name)}
    if package.get('license_file'):
        files.add((root / package['license_file']).resolve())
    return [path.read_text(errors='replace').strip() for path in sorted(files)]


def browser(modules, name):
    """One npm package and everything it needs, found the way Node finds them."""
    found, waiting = {}, [(modules.parent, name)]
    while waiting:
        place, name = waiting.pop()
        while not (place / 'node_modules' / name / 'package.json').is_file():
            if place == modules.parent:
                raise ValueError('browser package missing: ' + name)
            place = place.parent
        root = place / 'node_modules' / name
        if root not in found:
            value = json.loads((root / 'package.json').read_text())
            found[root] = dict(name=value['name'], version=value['version'], license=value.get('license'),
                               repository=value.get('homepage'), manifest_path=str(root / 'package.json'))
            waiting += [(root, needed) for needed in value.get('dependencies', {})]
    return sorted(found.values(), key=lambda p: (p['name'], p['version']))


def document(title, packages):
    """A list of all crates, then every different text once with the crates it belongs to."""
    listing, groups = [], {}
    for package in packages:
        name, found = package['name'] + ' ' + package['version'], texts(package)
        if not package.get('license') and not found:
            raise ValueError('no licence information: ' + name)
        listing.append('%s: %s%s' % (name, package.get('license') or 'see its text below',
                                     '' if found else ' (no text in the package; ' + (package.get('repository') or 'crates.io') + ')'))
        for text in found:
            groups.setdefault(text, []).append(name)
    parts = [title + '\n\n' + '\n'.join(listing)]
    parts += [', '.join(names) + '\n\n' + text for text, names in groups.items()]
    return ('\n\n' + '-' * 78 + '\n\n').join(parts) + '\n'


def main():
    source, output = Path(sys.argv[1]), Path(sys.argv[2])
    output.mkdir()
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--offline', '--locked', '--format-version', '1'], cwd=source))
    packages = linked(metadata)
    (output / 'rust-packages.txt').write_text(document('Rust packages in the server and the web UI', packages))
    (output / 'browser-packages.txt').write_text(document('Browser packages for encrypted uploads', browser(source / 'node_modules', 'age-encryption')))
    for name, expected in CODEX_TEXTS:
        raw = fetch_providers.fetch(CODEX + name)
        if hashlib.sha256(raw).hexdigest() != expected:
            raise ValueError('pinned Codex licence checksum mismatch')
        (output / ('codex-' + name)).write_bytes(raw)
    (output / 'orkestr-LICENSE').write_bytes((source / 'LICENSE').read_bytes())
    print('licence files written for %d Rust packages and Codex' % len(packages))


if __name__ == '__main__':
    main()
