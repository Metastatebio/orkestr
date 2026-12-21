#!/usr/bin/env python3
"""Build, repeat and probe the enrolled capability packages of a landed Product source."""
import argparse
import ast
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import tomllib

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE.parent / 'service')]
import build_debs
import deb

FORMAT = 'orkestr-release-capability-enrollment-v1'
ENROLLMENT = HERE / 'capability-enrollment.json'
SHA256 = re.compile(r'[0-9a-f]{64}')
COMMIT = re.compile(r'[0-9a-f]{40}')
PREFIX = 'orkestr-cap-'
# Package documentation and provenance records stay in the source tree.
SOURCE_ONLY = {'README.md', 'source-pins.json', 'debian-review.json'}
DISPATCHABLE = {'host_tool', 'watcher'}
# Files the packager adds next to the payload. Core and the broker skip them
# when they hash the installed payload descriptor.
PACKAGER_FILES = {'copyright', 'dispatch-evidence.json'}
IMPORT_GUARDS = {'ImportError', 'ModuleNotFoundError', 'Exception', 'BaseException'}
PROBE_TIMEOUT = 60
# Each release stamps its packages <major>.<minor>.<patch * RELEASE_SPAN + sequence>.
RELEASE_SPAN = 1_000_000
SOURCE_VERSION = re.compile(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)')
MANIFEST_VERSION = re.compile(rb'^version:[ \t]*([^\s#]+)[ \t]*$', re.M)

# Runs in a separate isolated interpreter for one directory of the staged
# package: sys.path[0] is that directory, as it is for the package's scripts.
IMPORT_PROBE = r'''
import importlib, runpy, sys
directory, modules, scripts = sys.argv[1], sys.argv[2].split(), sys.argv[3].split()
sys.path.insert(0, directory)
for name in modules:
    importlib.import_module(name)
for name in scripts:
    runpy.run_path(directory + '/' + name, run_name='__orkestr_staged_probe__')
'''


def package_name(capability_id: str) -> str:
    # Debian names forbid underscores. Capability IDs forbid plus signs.
    return PREFIX + capability_id.replace('_', '+')


def release_sequence(checkout: Path, source: str) -> int:
    """The number of commits reachable from the release source.

    It is fixed for a source and higher for every commit that lands after it,
    so each release's capability versions are strictly higher than the last.
    """
    sequence = int(build_debs.git(checkout, 'rev-list', '--count', source))
    deb.require(0 < sequence < RELEASE_SPAN, 'release sequence is outside the capability version encoding')
    return sequence


def require_full_history(checkout: Path) -> None:
    """Refuse a shallow checkout, whose commit count would stamp a lower release version."""
    shallow = build_debs.git(checkout, 'rev-parse', '--is-shallow-repository').strip()
    deb.require(shallow == b'false', 'capability release versions need the full source history; '
                'fetch the complete history (for example with fetch-depth: 0)')


def release_version(version: str, sequence: int) -> str:
    match = SOURCE_VERSION.fullmatch(version)
    deb.require(match is not None and 0 < sequence < RELEASE_SPAN,
                'capability source version must be major.minor.patch')
    major, minor, patch = (int(part) for part in match.groups())
    return f'{major}.{minor}.{patch * RELEASE_SPAN + sequence}'


def stamp_release(manifest: bytes, sequence: int) -> bytes:
    """Set the release version in a packaged manifest. The source keeps its reviewed version."""
    found = MANIFEST_VERSION.findall(manifest)
    deb.require(len(found) == 1, 'capability manifest needs exactly one top-level version')
    version = release_version(found[0].decode(), sequence)
    return MANIFEST_VERSION.sub(lambda _: b'version: ' + version.encode(), manifest, count=1)


def stamp_release_version(manifest: bytes) -> str:
    return MANIFEST_VERSION.findall(manifest)[0].decode()


def approved_permissions_sha256(manifest: dict) -> str:
    """Core's canonical digest of what an owner approval covers.

    It covers permissions, operation permissions, secrets, grant scopes, the
    owner thread, the kind, hook subscriptions and state presence. A release
    version with the same digest as its running predecessor can keep the
    predecessor's T2 owner approval. Any other change needs a new approval.
    """
    kind = manifest['kind']
    operations = {}
    if kind == 'host_tool':
        operations = {operation['name']: sorted(set(operation['permissions']))
                      for operation in manifest.get('operations') or []}
    state = manifest.get('state')
    scope = {'grants': sorted(set((manifest.get('grants') or {}).get('chats') or [])), 'kind': kind,
             'operations': operations, 'owner': manifest['owner']['thread'],
             'permissions': sorted(set(manifest.get('permissions') or [])),
             'secrets': sorted(set(manifest.get('secrets') or [])),
             'state': None if state is None else {'backup': bool(state['backup'])},
             'subscribes': sorted(set(manifest.get('subscribes') or [])) if kind == 'hook' else []}
    return deb.sha(json.dumps(scope, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode())


def check_pin(capability_id: object, pin: object) -> None:
    deb.require(isinstance(capability_id, str) and len(capability_id) <= 96
                and build_debs.CAPABILITY.fullmatch(capability_id)
                and isinstance(pin, dict) and set(pin) == {'manifest', 'manifest_sha256', 'payload_sha256'}
                and isinstance(pin['manifest'], str)
                and all(isinstance(pin[key], str) and SHA256.fullmatch(pin[key])
                        for key in ('manifest_sha256', 'payload_sha256')), 'invalid capability enrollment pin')
    path = deb.relative_path(pin['manifest'])
    deb.require(path.parts[0] == 'capabilities' and path.name == 'orkestr.yaml' and len(path.parts) > 2
                and not {'fixtures', 'tests'}.intersection(path.parts), 'enrolled manifest is outside the runtime tree')


def enrollment(raw: bytes, source: str) -> dict[str, dict]:
    """Return the reviewed capability pins for one landed source. A source without an entry has none."""
    record = json.loads(raw)
    deb.require(isinstance(record, dict) and set(record) == {'format', 'sources'} and record['format'] == FORMAT
                and isinstance(record['sources'], dict), 'unexpected capability enrollment format')
    for commit, pins in record['sources'].items():
        deb.require(COMMIT.fullmatch(commit) and isinstance(pins, dict) and pins, 'invalid capability enrollment source')
        for capability_id, pin in pins.items():
            check_pin(capability_id, pin)
        manifests = [pin['manifest'] for pin in pins.values()]
        deb.require(len(set(manifests)) == len(manifests), 'duplicate enrolled manifest')
    return record['sources'].get(source, {})


def enrolled(source: str) -> dict[str, dict]:
    return enrollment(ENROLLMENT.read_bytes(), source)


def source_payload(checkout: Path, source: str, manifest: str, tree: set[str]) -> deb.Payload:
    """Select the runtime files of one capability and its pinned runtime sources from the exact tree."""
    root = PurePosixPath(manifest).parent
    nested = {PurePosixPath(name).parent for name in build_debs.runtime_manifests(tree)} - {root}
    selected = []
    for name in sorted(tree):
        path = PurePosixPath(name)
        if root not in path.parents:
            continue
        relative = path.relative_to(root)
        if (relative.as_posix() in SOURCE_ONLY or {'tests', 'fixtures'}.intersection(relative.parts)
                or nested.intersection(path.parents)):
            continue
        selected.append(name)
    pins_path = (root / 'source-pins.json').as_posix()
    runtime = []
    if pins_path in tree:
        runtime = json.loads(build_debs.from_tree(checkout, source, [pins_path])[pins_path][0]).get(
            'runtime_sources', [])
        deb.require(isinstance(runtime, list) and all(
            isinstance(item, dict) and set(item) == {'source_path', 'path', 'sha256'} for item in runtime),
            'invalid capability runtime source pins')
    files = build_debs.from_tree(checkout, source, sorted(
        set(selected) | {deb.relative_path(item['source_path']).as_posix() for item in runtime}))
    payload = {PurePosixPath(name).relative_to(root).as_posix(): files[name] for name in selected}
    for item in runtime:
        data, mode = files[item['source_path']]
        target = deb.relative_path(item['path']).as_posix()
        deb.require(deb.sha(data) == item['sha256'], 'capability runtime source differs from its pin')
        deb.require(target not in payload, 'Debian package file ownership conflict')
        payload[target] = (data, mode)
    deb.require('orkestr.yaml' in payload, 'enrolled manifest is missing from the landed source')
    return payload


def assemble(checkout: Path, source: str, capability_id: str, manifest: str, tree: set[str],
             validator: Path, scanner: Path, sequence: int) -> tuple[deb.Payload, dict]:
    """Validate one capability's exact source payload and derive its release dispatch evidence."""
    payload = source_payload(checkout, source, manifest, tree)
    content, mode = payload['orkestr.yaml']
    payload['orkestr.yaml'] = (stamp_release(content, sequence), mode)
    with tempfile.TemporaryDirectory(prefix='orkestr-capability-release-') as temp:
        root = Path(temp)
        for name, (content, mode) in payload.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            path.chmod(mode)
        normalized = build_debs.normalized_manifest_bytes(validator, root / 'orkestr.yaml')
        validated = json.loads(normalized)
        deb.require(validated['id'] == capability_id and validated['kind'] in DISPATCHABLE
                    and validated['version'] == stamp_release_version(payload['orkestr.yaml'][0]),
                    'validated capability identity or kind differs from its enrollment')
        required = {operation['input_schema'] for operation in validated.get('operations') or []}
        for path in (validated.get('config_schema'), (validated.get('health') or {}).get('probe')):
            if path is not None:
                required.add(path)
        deb.require(required <= payload.keys(), 'validated capability references a missing payload file')
        if validated.get('health'):
            deb.require(payload[validated['health']['probe']][1] == 0o755, 'capability health probe is not executable')
        subprocess.run([scanner.resolve(), 'dir', '--no-banner', '--redact', root], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
    inventory = {name: {'sha256': deb.sha(data), 'mode': mode, 'bytes': len(data)}
                 for name, (data, mode) in payload.items()}
    evidence = {
        'capability_id': capability_id, 'capability_version': validated['version'],
        'capability_manifest_sha256': inventory['orkestr.yaml']['sha256'],
        'capability_payload_sha256': deb.sha(deb.json_bytes(inventory)),
        'capability_dispatch': build_debs.dispatch_record(validated, normalized, payload),
    }
    return payload, evidence


def build(checkout: Path, source: str, pins: dict[str, dict], validator: Path, scanner: Path,
          output: Path) -> list[dict]:
    """Build one `.deb` per enrolled capability. Every package must match its enrollment pins."""
    tree = build_debs.source_tree(checkout, source)
    sequence = release_sequence(checkout, source)
    epoch = int(build_debs.git(checkout, 'show', '-s', '--format=%ct', source))
    version = tomllib.loads(build_debs.git(checkout, 'show', f'{source}:Cargo.toml').decode())[
        'workspace']['package']['version']
    provenance = {'repository': build_debs.REPOSITORY, 'source_commit': source, 'source_date_epoch': epoch,
                  'source_version': version, 'apt_origin': build_debs.ORIGIN}
    license_file = build_debs.from_tree(checkout, source, ['LICENSE'])['LICENSE']
    deb.require(not output.exists() and not output.is_symlink(), 'fresh capability package output required')
    output.mkdir()
    rows = []
    for capability_id, pin in sorted(pins.items()):
        check_pin(capability_id, pin)
        source_manifest = build_debs.from_tree(checkout, source, [pin['manifest']])[pin['manifest']][0]
        deb.require(deb.sha(source_manifest) == pin['manifest_sha256'], 'enrolled manifest differs from the landed source')
        payload, evidence = assemble(checkout, source, capability_id, pin['manifest'], tree, validator, scanner,
                                     sequence)
        deb.require(evidence['capability_dispatch']['payload_sha256'] == pin['payload_sha256'],
                    'capability payload differs from its enrollment')
        row = build_debs.emit_capability(output, payload, {**provenance, **evidence}, license_file)
        deb.require(row['package'] == package_name(capability_id), 'unexpected capability package name')
        rows.append(row)
    deb.check_lock(rows)
    return rows


def python_sources(root: Path) -> list[Path]:
    found = []
    for path in sorted(root.rglob('*')):
        if not path.is_file():
            continue
        with path.open('rb') as stream:
            first = stream.readline(256)
        if path.suffix == '.py' or (first.startswith(b'#!') and b'python' in first):
            found.append(path)
    return found


def search_root(path: Path, top: Path) -> Path:
    """The directory a script puts first on sys.path for this file's absolute imports."""
    directory = path.parent
    while directory != top and (directory / '__init__.py').is_file():
        directory = directory.parent
    return directory


def guarded(handler: ast.ExceptHandler) -> bool:
    names = [] if handler.type is None else (
        handler.type.elts if isinstance(handler.type, ast.Tuple) else [handler.type])
    return handler.type is None or any(isinstance(name, ast.Name) and name.id in IMPORT_GUARDS for name in names)


def imports(tree: ast.AST) -> list[tuple[int, str]]:
    """Every import outside an explicit ImportError fallback, as (level, module)."""
    found = []

    def visit(node, optional):
        if isinstance(node, ast.Try):
            fallback = optional or any(guarded(handler) for handler in node.handlers)
            for child in node.body:
                visit(child, fallback)
            for child in [*node.handlers, *node.orelse, *node.finalbody]:
                visit(child, optional)
            return
        if not optional and isinstance(node, ast.Import):
            found.extend((0, alias.name) for alias in node.names)
        elif not optional and isinstance(node, ast.ImportFrom):
            if node.module:
                found.append((node.level, node.module))
            else:
                found.extend((node.level, alias.name) for alias in node.names)
        for child in ast.iter_child_nodes(node):
            visit(child, optional)

    visit(tree, False)
    return found


def resolves(base: Path, module: str) -> bool:
    current = base
    for part in module.split('.'):
        if current.is_dir() and (current / part).is_dir():
            # A regular or namespace package.
            current = current / part
        elif (current / f'{part}.py').is_file():
            current = current / f'{part}.py'
        else:
            return False
    return True


def unresolved_imports(root: Path) -> list[str]:
    """Imports that neither the standard library nor the staged package directory can satisfy."""
    missing = []
    for path in python_sources(root):
        tree = ast.parse(path.read_bytes(), filename=path.relative_to(root).as_posix())
        for level, module in imports(tree):
            if level:
                base = path.parent
                for _ in range(level - 1):
                    base = base.parent
                ok = root in (base, *base.parents) and resolves(base, module)
            else:
                ok = module.split('.')[0] in sys.stdlib_module_names or resolves(search_root(path, root), module)
            if not ok:
                missing.append(f'{path.relative_to(root).as_posix()}:{module}')
    return missing


def import_targets(root: Path) -> dict[Path, tuple[list[str], list[str]]]:
    """Group importable modules and main-guarded scripts by the directory a script runs from."""
    targets = {}
    for path in python_sources(root):
        directory = search_root(path, root)
        modules, scripts = targets.setdefault(directory, ([], []))
        relative = path.relative_to(directory)
        if path.suffix == '.py':
            parts = list(relative.with_suffix('').parts)
            if parts[-1] == '__init__':
                parts.pop()
            if parts:
                modules.append('.'.join(parts))
        elif len(relative.parts) == 1 and re.search(rb'^if __name__ == ["\']__main__["\']:', path.read_bytes(), re.M):
            scripts.append(relative.as_posix())
    return targets


def snapshot(root: Path) -> dict[str, tuple[int, str | None]]:
    return {path.relative_to(root).as_posix(): (path.lstat().st_mode, deb.file_sha(path) if path.is_file() else None)
            for path in [root, *root.rglob('*')]}


def probe_staged(archive: Path, entry: dict, work: Path) -> dict:
    """Install one package's exact bytes into a staged layout, then import and probe it read-only.

    The train runs each health probe from this layout, so a missing sibling
    module or runtime source refuses the package before it can be locked.
    """
    deb.verify(archive, entry)
    capability_id = entry['provenance']['capability_id']
    stage = work / 'stage'
    deb.require(not stage.exists(), 'fresh staged layout required')
    subprocess.run(['dpkg-deb', '-x', archive, stage], check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, env={'PATH': os.defpath, 'LC_ALL': 'C'})
    installed = {}
    for path in stage.rglob('*'):
        if path.is_file() or path.is_symlink():
            deb.require(path.is_file() and not path.is_symlink(), 'staged package contains an alias')
            installed['/' + path.relative_to(stage).as_posix()] = {
                'sha256': deb.file_sha(path), 'bytes': path.stat().st_size, 'mode': stat.S_IMODE(path.stat().st_mode)}
    deb.require(installed == entry['files'], 'staged layout differs from the package inventory')
    root = stage / deb.STAGE / 'capabilities' / capability_id
    manifest = json.loads((root / 'orkestr.json').read_bytes())
    dispatch = json.loads((root / 'dispatch-evidence.json').read_bytes())
    deb.require(dispatch == entry['provenance']['capability_dispatch']
                and manifest['id'] == capability_id and manifest['version'] == entry['provenance']['capability_version'],
                'staged dispatch evidence differs from the package catalog')
    files = {}
    for path in sorted(root.rglob('*')):
        relative = path.relative_to(root).as_posix()
        if path.is_file() and relative not in PACKAGER_FILES:
            files[relative] = {'sha256': deb.file_sha(path), 'executable': bool(path.stat().st_mode & 0o111)}
    operations = {operation['name']: {key: operation[key] for key in ('permissions', 'input_schema')}
                  for operation in manifest.get('operations') or []}
    descriptor = {'id': capability_id, 'version': manifest['version'], 'permissions': manifest['permissions'],
                  'secrets': manifest.get('secrets', []), 'state': (manifest.get('state') or {}).get('path'),
                  'operations': operations, 'files': files}
    raw = json.dumps(descriptor, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()
    deb.require(deb.sha(raw) == dispatch['payload_sha256']
                and dispatch['schema_sha256'] == {operation['input_schema']: files[operation['input_schema']]['sha256']
                                                  for operation in operations.values()},
                'staged payload differs from its dispatch evidence')
    missing = unresolved_imports(root)
    deb.require(not missing, f'staged capability {capability_id} cannot resolve imports: {" ".join(missing)}')
    targets = import_targets(root)
    # The train binds the package root read-only. Match that for every probe.
    directories = [path for path in [stage, *stage.rglob('*')] if path.is_dir()]
    for path in stage.rglob('*'):
        if path.is_file():
            path.chmod(stat.S_IMODE(path.stat().st_mode) & ~0o222)
    for path in directories:
        path.chmod(0o555)
    before = snapshot(root)
    env = {'PYTHONDONTWRITEBYTECODE': '1', 'LC_ALL': 'C.UTF-8'}
    health = (manifest.get('health') or {}).get('probe')
    try:
        for directory, (modules, scripts) in sorted(targets.items()):
            result = subprocess.run([sys.executable, '-I', '-S', '-B', '-c', IMPORT_PROBE, directory,
                                     ' '.join(sorted(modules)), ' '.join(sorted(scripts))],
                                    cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                                    timeout=PROBE_TIMEOUT)
            deb.require(result.returncode == 0,
                        f'staged capability {capability_id} import probe failed in '
                        f'{directory.relative_to(root).as_posix() or "."}')
        if health is not None:
            # The train starts the probe with a cleared environment from the package root.
            result = subprocess.run([root / health], cwd=root, env={'PYTHONDONTWRITEBYTECODE': '1'},
                                    stdin=subprocess.DEVNULL, capture_output=True, timeout=PROBE_TIMEOUT)
            deb.require(result.returncode == 0, f'staged capability {capability_id} health probe failed')
        deb.require(snapshot(root) == before, f'staged capability {capability_id} probe wrote into its package root')
    finally:
        for path in directories:
            path.chmod(0o755)
    return {'package': entry['package'], 'health_probe': health,
            'imported': sorted(f'{directory.relative_to(root).as_posix()}:{name}'
                               for directory, (modules, scripts) in targets.items() for name in modules + scripts)}


def produce(checkout: Path, source: str, pins: dict[str, dict], validator: Path, scanner: Path,
            work: Path) -> tuple[Path, list[dict], list[dict]]:
    """Build the enrolled packages twice, require identical bytes and probe every staged package."""
    first, repeat = work / 'capability-packages', work / 'capability-repeat'
    rows = build(checkout, source, pins, validator, scanner, first)
    deb.require(rows == build(checkout, source, pins, validator, scanner, repeat)
                and {path.name: deb.file_sha(path) for path in first.iterdir()}
                == {path.name: deb.file_sha(path) for path in repeat.iterdir()},
                'capability package repeat build drift')
    probes = []
    for row in rows:
        scratch = work / f'probe-{row["package"]}'
        scratch.mkdir()
        probes.append(probe_staged(first / row['filename'], row, scratch))
        shutil.rmtree(scratch)
    return first, rows, probes


def prepare_tools(checkout: Path, work: Path) -> tuple[Path, Path]:
    """Build the source's own capability validator and fetch its pinned scanner."""
    subprocess.run(['bash', checkout / 'packaging/oss/debian_inputs.sh', 'amd64', work], cwd=checkout,
                   check=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, timeout=1800)
    return work / 'capability-target/debug/examples/capability_contract', work / 'gitleaks'


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='command', required=True)
    enroll = commands.add_parser('enroll', help='print reviewed enrollment pins after a repeat build and staged probe')
    enroll.add_argument('--checkout', type=Path, default=Path.cwd())
    enroll.add_argument('--source', required=True)
    enroll.add_argument('--validator', type=Path, required=True)
    enroll.add_argument('--scanner', type=Path, required=True)
    enroll.add_argument('manifests', nargs='+', help='capabilities/<path>/orkestr.yaml')
    args = parser.parse_args()
    checkout = args.checkout.resolve()
    try:
        deb.require(COMMIT.fullmatch(args.source), 'exact Product source required')
        require_full_history(checkout)
        tree = build_debs.source_tree(checkout, args.source)
        sequence = release_sequence(checkout, args.source)
        pins = {}
        for manifest in args.manifests:
            source_manifest = build_debs.from_tree(checkout, args.source, [manifest])[manifest][0]
            capability_id = re.search(r'^id: ([^\s#]+)\s*$', source_manifest.decode(), re.M)[1]
            _, evidence = assemble(checkout, args.source, capability_id, manifest, tree,
                                   args.validator, args.scanner, sequence)
            pins[capability_id] = {'manifest': manifest, 'manifest_sha256': deb.sha(source_manifest),
                                   'payload_sha256': evidence['capability_dispatch']['payload_sha256']}
        with tempfile.TemporaryDirectory(prefix='orkestr-capability-enroll-') as temp:
            _, _, probes = produce(checkout, args.source, pins, args.validator, args.scanner, Path(temp))
    except deb.Rejected as error:
        raise SystemExit(f'Capability enrollment blocked: {error}') from None
    except (OSError, ValueError, KeyError, TypeError, IndexError, subprocess.SubprocessError):
        raise SystemExit('Capability enrollment rejected its source, manifests, validator or scanner') from None
    for probe in probes:
        print(f"probed {probe['package']} health={probe['health_probe']} imports={len(probe['imported'])}",
              file=sys.stderr)
    sys.stdout.write(json.dumps({args.source: pins}, indent=2, sort_keys=True) + '\n')


if __name__ == '__main__':
    main()
