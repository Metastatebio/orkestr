#!/usr/bin/env python3
"""Build Debian stage packages from the public product tree and its paired CI bundle."""

import argparse
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory
import tomllib

sys.path[:0] = [str(Path(__file__).resolve().parent),
               str(Path(__file__).resolve().parents[1] / 'candidate')]
import capability_review
import deb
import receipt

REPOSITORY = capability_review.REPOSITORY
ORIGIN = 'Orkestr-Public'
TARGETS = {
    'linux-x86_64': ('amd64', 'x86_64-unknown-linux-gnu', b'\x3e\x00'),
    'linux-aarch64': ('arm64', 'aarch64-unknown-linux-gnu', b'\xb7\x00'),
}
SEMVER = re.compile(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
                    r'(?:-[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)?(?:\+[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)?')
CAPABILITY = re.compile(r'[a-z][a-z0-9_-]*(?:\.[a-z][a-z0-9_-]*)*')
PROPOSED_STATUS = 'proposed (not packaged)'
# Broker source directory, then the layout of sources from before it moved to
# broker/ (image-inputs.json pins such sources). The installed path is the same.
BROKER_LAYOUTS = ('broker', 'provider-broker')
BROKER_INSTALLED = 'provider-broker'
SERVICE_AREAS = ('packaging/service', 'compat/v1_runtime')
PUBLIC_ORIGIN_SOURCE = 'packaging/oss/public_origin.py'
# The accepted pre-W2-05 rollback source has legacy manifests without receipts.
LEGACY_BASELINE = '44d4ee72c97c3a8c4479d2b931fb1c68afbfde23'
LEGACY_MANIFEST_INVENTORY = '9a646efe5cf217cfeb3209db905c38671e9dee89c0d4e922aa6a8ca05979cef3'


def git(checkout: Path, *args: str) -> bytes:
    return subprocess.check_output(['git', '--no-replace-objects', '-C', checkout, *args],
                                   stderr=subprocess.DEVNULL)


def require_source(checkout: Path, source: str) -> None:
    deb.require(re.fullmatch(r'[0-9a-f]{40}', source) and git(checkout, 'rev-parse', 'HEAD').decode().strip() == source,
                'exact checked-out product source required')


def read_regular(path: Path) -> bytes:
    deb.require(path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1,
                'expected a regular build artifact')
    return path.read_bytes()


def deb_version(version: str) -> str:
    deb.require(SEMVER.fullmatch(version), 'expected a semantic version')
    return version.replace('-', '~', 1) if '-' in version.split('+', 1)[0] else version


def workspace_version(checkout: Path, source: str) -> str:
    """Version of the source's Cargo workspace: `core/Cargo.toml`, or the root manifest
    for sources from before the workspace moved into `core/`."""
    for name in ('core/Cargo.toml', 'Cargo.toml'):
        if git(checkout, 'ls-tree', '--name-only', source, '--', name).strip():
            return tomllib.loads(git(checkout, 'show', f'{source}:{name}').decode())['workspace']['package']['version']
    raise deb.Rejected('source has no Cargo workspace manifest')


def broker_area(tree: set[str]) -> str:
    """The source tree's broker directory: `broker/`, or `provider-broker/` before the move."""
    found = [area for area in BROKER_LAYOUTS if any(name.startswith(area + '/') for name in tree)]
    deb.require(len(found) == 1, 'product source needs exactly one broker directory')
    return found[0]


def broker_payload(source_files: deb.Payload, area: str) -> deb.Payload:
    """Broker files at their installed path, which is `provider-broker/` for either source layout."""
    return {BROKER_INSTALLED + name.removeprefix(area): data
            for name, data in source_files.items() if name.startswith(area + '/')}


def from_tree(checkout: Path, source: str, selected: list[str]) -> deb.Payload:
    raw = git(checkout, 'archive', '--format=tar', source, '--', *selected)
    files = {}
    with tarfile.open(fileobj=io.BytesIO(raw)) as archive:
        for member in archive:
            if member.isdir():
                continue
            deb.require(member.isfile() and member.name in selected and member.name not in files,
                        'unexpected Git source member')
            archive_file = archive.extractfile(member)
            assert archive_file is not None
            files[member.name] = (archive_file.read(), 0o755 if member.mode & 0o111 else 0o644)
    deb.require(files.keys() == set(selected), 'Git source inventory mismatch')
    return files


def verify_pair(checkout: Path, bundle: Path, target: Path, source: str, version: str) -> tuple[dict, str]:
    """Use exactly the server and UI bytes sealed by the existing image job."""
    pair_bytes = read_regular(bundle / 'paired-artifacts.json')
    pair = json.loads(pair_bytes)
    deb.require(pair['source_commit'] == source and pair['version'] == version,
                'paired artifact source/version mismatch')
    arch, rust_target, machine = TARGETS[pair['target']]
    stem = f'orkestr-v2-{version}-{rust_target}'
    tarball = bundle / (stem + '.tar.gz')
    checksums = read_regular(bundle / 'SHA256SUMS').decode().splitlines()
    deb.require(tarball.is_file() and not tarball.is_symlink() and tarball.stat().st_nlink == 1
                and checksums == [f'{deb.file_sha(tarball)}  {tarball.name}'], 'bundle digest mismatch')
    expected = {'LICENSE', 'manifest.json', 'bin/orkestr-v2-server'} | {
        f'ui/{deb.relative_path(name)}' for name in pair['web']['files']}
    files = set()
    with tarfile.open(tarball, 'r:gz') as archive:
        for member in archive:
            if member.isdir():
                continue
            name = member.name.removeprefix(stem + '/')
            deb.require(member.isfile() and member.name == f'{stem}/{name}'
                        and name in expected and name not in files, 'unexpected paired archive member')
            files.add(name)
            path = target / name
            path.parent.mkdir(parents=True, exist_ok=True)
            archive_file = archive.extractfile(member)
            assert archive_file is not None
            path.write_bytes(archive_file.read())
    deb.require(files == expected, 'paired archive file inventory mismatch')
    binary = target / 'bin/orkestr-v2-server'
    expected_pair = receipt.seal(checkout, binary, target / 'ui', source, version, 'release', [],
                                 pair['build_contract']['required_glibc'], execution_controls=True)
    deb.require(pair_bytes == (json.dumps(expected_pair, indent=2) + '\n').encode(),
                'paired receipt differs from sealed source and artifact metadata')
    wasm = list((target / 'ui').rglob('*.wasm'))
    deb.require(len(wasm) == 1, 'one web WASM required')
    prefix = b'ORKESTR_V2_BUILD_IDENTITY_V1|'
    for component, path in (('server', binary), ('web', wasm[0])):
        data = path.read_bytes()
        identity = prefix + f'{component}|{version}|{source}|END'.encode()
        deb.require(0 < data.count(prefix) == data.count(identity), 'embedded build identity mismatch')
    with binary.open('rb') as stream:
        header = stream.read(20)
    deb.require(header[:6] == b'\x7fELF\x02\x01' and header[18:20] == machine,
                'paired server architecture mismatch')
    (target / 'paired-artifacts.json').write_bytes(pair_bytes)
    return pair, arch


def runtime_manifests(tree: set[str]) -> set[str]:
    return {name for name in tree if name.startswith('capabilities/') and name.endswith('/orkestr.yaml')
            and not {'fixtures', 'tests'}.intersection(PurePosixPath(name).parts[1:-1])}


def source_tree(checkout: Path, source: str) -> set[str]:
    return set(git(checkout, 'ls-tree', '-r', '-z', '--name-only', source).decode().split('\0')) - {''}


def intake_error(code: str, manifest: PurePosixPath, detail: str, capability_id: str | None = None) -> deb.Rejected:
    # Even a well-formed path can contain private text.
    path_digest = deb.sha(manifest.as_posix().encode())
    return deb.Rejected(f'{code} {capability_id or "<unvalidated-capability>"} (path sha256:{path_digest}): {detail}')


def normalized_manifest_bytes(validator: Path, manifest_file: Path) -> bytes:
    return subprocess.check_output([validator.resolve(), '--json', manifest_file],
                                   stderr=subprocess.DEVNULL, timeout=30)


def capability_selection(checkout: Path, source: str, tree: set[str],
                         validator: Path | None) -> tuple[set[str], dict[str, dict[str, str]]]:
    eligible = set()
    proposed = {}
    manifests = runtime_manifests(tree)
    if not manifests:
        return eligible, proposed
    deb.require(validator is not None, 'capability validator required for runtime manifests')
    with TemporaryDirectory(prefix='orkestr-capability-manifest-') as temp:
        manifest_file = Path(temp) / 'orkestr.yaml'
        for manifest in sorted(manifests):
            try:
                manifest_file.write_bytes(from_tree(checkout, source, [manifest])[manifest][0])
                validated = json.loads(normalized_manifest_bytes(validator, manifest_file))
                if validated['lifecycle'] == 'proposed':
                    proposed[manifest] = {'id': validated['id'], 'status': PROPOSED_STATUS}
                else:
                    eligible.add(manifest)
            except (deb.Rejected, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError, tarfile.TarError):
                raise intake_error('CAPABILITY_INVALID_MANIFEST', PurePosixPath(manifest),
                                   'manifest validation failed') from None
    return eligible, proposed


def review_row(checkout: Path, source: str, manifest: str) -> tuple[dict, dict, dict]:
    path = deb.relative_path(manifest)
    receipt_path = (path.parent / 'debian-review.json').as_posix()
    try:
        raw, _ = from_tree(checkout, source, [receipt_path])[receipt_path]
    except (deb.Rejected, subprocess.CalledProcessError):
        raise intake_error('CAPABILITY_MISSING_RECEIPT', path, 'expected a tracked review receipt') from None
    try:
        review = json.loads(raw)
        deb.require(set(review) == {'format', 'manifest', 'review', 'id', 'version', 'files'}
                    and review['format'] == 'orkestr-capability-review-v1' and review['manifest'] == manifest,
                    'capability review receipt format or manifest mismatch')
        files = review['files']
        deb.require(isinstance(files, dict) and {'orkestr.yaml', 'SKILL.md'} <= files.keys(),
                    'capability payload list incomplete')
        row = {
            'manifest': manifest, 'manifest_sha256': files['orkestr.yaml']['sha256'],
            'review_sha256': deb.sha(raw), 'id': review['id'], 'version': review['version'],
            'files': sorted(files),
        }
    except (ValueError, KeyError, TypeError):
        raise intake_error('CAPABILITY_INVALID_RECEIPT', path, 'invalid review receipt') from None
    return row, files, review['review']


def plan_capabilities(checkout: Path, source: str, validator: Path | None) -> tuple[dict, dict[str, dict[str, str]]]:
    require_source(checkout, source)
    eligible, proposed = capability_selection(checkout, source, source_tree(checkout, source), validator)
    plan = {'format': 'orkestr-capability-debs-v1', 'source_commit': source,
            'capabilities': [review_row(checkout, source, manifest)[0] for manifest in sorted(eligible)]}
    return plan, proposed


def make_plan(checkout: Path, source: str, validator: Path | None = None) -> dict:
    plan, _ = plan_capabilities(checkout, source, validator)
    return plan


def capability_plan(eligible: set[str], source: str, plan_file: Path | None) -> list[dict]:
    if plan_file is None:
        deb.require(not eligible, 'eligible capability manifests require a reviewed packaging plan')
        return []
    plan = json.loads(read_regular(plan_file))
    deb.require(set(plan) == {'format', 'source_commit', 'capabilities'}
                and plan['format'] == 'orkestr-capability-debs-v1' and plan['source_commit'] == source,
                'capability packaging plan source or format mismatch')
    reviewed = plan['capabilities']
    deb.require(len(reviewed) == len(eligible) and {row['manifest'] for row in reviewed} == eligible,
                'capability packaging plan must account for every eligible runtime manifest')
    return reviewed


def reviewed_payload(checkout: Path, source: str, row: dict, validator: Path,
                     gitleaks: Path, *, trusted_proposals: set[str] | None = None) -> tuple[deb.Payload, dict]:
    manifest = deb.relative_path(row['manifest'])
    expected_row, expected_files, approval = review_row(checkout, source, manifest.as_posix())
    deb.require(row == expected_row, 'capability plan differs from the exact-source review receipt')
    selected = []
    for name in expected_files:
        path = deb.relative_path(name)
        deb.require(not {'fixtures', 'tests'}.intersection(path.parts)
                    and (name == 'orkestr.yaml' or path.name != 'orkestr.yaml')
                    and path.name != 'debian-review.json', 'capability file is outside the runtime payload')
        selected.append((manifest.parent / path).as_posix())
    files = from_tree(checkout, source, selected)
    payload = {PurePosixPath(name).relative_to(manifest.parent).as_posix(): data for name, data in files.items()}
    inventory = {name: {'sha256': deb.sha(data), 'mode': mode, 'bytes': len(data)}
                 for name, (data, mode) in payload.items()}
    deb.require(inventory == expected_files, 'capability files differ from the exact-source review receipt')
    if trusted_proposals is None:
        trusted_proposals = set(os.environ.get('ORKESTR_CAPABILITY_PROPOSAL_SHA256S', '').split())
    with TemporaryDirectory(prefix='orkestr-capability-review-') as temp:
        root = Path(temp)
        for name, (content, mode) in payload.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            path.chmod(mode)
        capability_id = None
        try:
            normalized = normalized_manifest_bytes(validator, root / 'orkestr.yaml')
            validated = json.loads(normalized)
            deb.require(validated['lifecycle'] != 'proposed', 'proposed capability is ineligible for packaging')
            validated_id, version = validated['id'], validated['version']
            deb.require(len(validated_id) <= 96 and CAPABILITY.fullmatch(validated_id)
                        and SEMVER.fullmatch(version) and (validated_id, version) == (row['id'], row['version']),
                        'validated capability identity differs from the review receipt')
            capability_id = validated_id
            required = {operation['input_schema'] for operation in validated.get('operations', [])}
            for path in (validated.get('config_schema'), (validated.get('health') or {}).get('probe')):
                if path is not None:
                    required.add(path)
            deb.require(required <= payload.keys(), 'validated capability references a missing payload file')
            if validated.get('health'):
                deb.require(payload[validated['health']['probe']][1] == 0o755,
                            'capability health probe is not executable')
            tier = capability_review.required_tier(validated, expected_row['review_sha256'], trusted_proposals)
            if tier == 0 and validated['kind'] == 'skill' and payload.keys() != {'orkestr.yaml', 'SKILL.md'}:
                tier = 1
        except deb.Rejected as error:
            raise intake_error('CAPABILITY_INVALID_MANIFEST', manifest, str(error), capability_id) from None
        except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError):
            raise intake_error('CAPABILITY_INVALID_MANIFEST', manifest, 'manifest validation failed',
                               capability_id) from None
        try:
            verify_approval(checkout, source, manifest, selected, files, tier, approval)
        except deb.Rejected as error:
            raise intake_error('CAPABILITY_TIER_REFUSED', manifest, str(error), capability_id) from None
        except (OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError, tarfile.TarError):
            raise intake_error('CAPABILITY_TIER_REFUSED', manifest, 'could not verify review evidence',
                               capability_id) from None
        try:
            subprocess.run([gitleaks.resolve(), 'dir', '--no-banner', '--redact', root], check=True,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        except (OSError, subprocess.SubprocessError):
            raise intake_error('CAPABILITY_SCANNER_ERROR', manifest, 'redacted secret scan failed',
                               capability_id) from None

    evidence = {
        'capability_id': capability_id, 'capability_version': version,
        'capability_manifest_sha256': inventory['orkestr.yaml']['sha256'],
        'capability_payload_sha256': deb.sha(deb.json_bytes(inventory)),
        'review_sha256': expected_row['review_sha256'],
    }
    if validated['kind'] in {'host_tool', 'watcher'}:
        evidence['capability_dispatch'] = dispatch_record(validated, normalized, payload)
    return payload, evidence


def dispatch_record(validated: dict, normalized: bytes, payload: deb.Payload) -> dict:
    """Add Core's normalized manifest to a dispatchable payload and return its dispatch evidence."""
    deb.require('orkestr.json' not in payload, 'Debian package file ownership conflict')
    # Core hashes the validator's compact serialization of the manifest.
    payload['orkestr.json'] = (normalized, 0o644)
    operations = {}
    if validated['kind'] == 'host_tool':
        operations = {operation['name']: {key: operation[key] for key in ('permissions', 'input_schema')}
                      for operation in validated['operations']}
    descriptor = {'id': validated['id'], 'version': validated['version'], 'permissions': validated['permissions'],
                  'secrets': validated.get('secrets', []), 'state': (validated.get('state') or {}).get('path'),
                  'operations': operations,
                  'files': {name: {'sha256': deb.sha(content), 'executable': mode == 0o755}
                            for name, (content, mode) in payload.items()}}
    # Match the broker's canonical installed-payload descriptor. The
    # packaging receipt retains its separate reviewed-file inventory hash.
    raw = json.dumps(descriptor, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode()
    return {
        'payload_sha256': deb.sha(raw),
        'schema_sha256': {operation['input_schema']: deb.sha(payload[operation['input_schema']][0])
                          for operation in operations.values()},
    }


def verify_approval(checkout: Path, source: str, manifest: PurePosixPath, selected: list[str],
                    payload: deb.Payload, tier: int, approval: dict) -> None:
    tiers = capability_review.TIERS
    deb.require(isinstance(approval, dict) and set(approval) == {'tier', 'reference'}
                and approval['tier'] in tiers and isinstance(approval['reference'], str)
                and approval['reference'].strip(), 'missing or malformed approval evidence')
    claimed = tiers.index(approval['tier'])
    deb.require(claimed >= tier, f'{tiers[tier]} required by the manifest')
    deb.require(max(tier, claimed) < 2, 'T2 owner approval records are unsupported')
    if claimed == 0:
        return
    reviewed = capability_review.approval_commit(approval['reference'], source)
    try:
        git(checkout, 'cat-file', '-e', f'{reviewed}^{{commit}}')
    except subprocess.CalledProcessError:
        subprocess.run(['git', '--no-replace-objects', '-C', checkout, '-c', 'credential.helper=',
                        'fetch', '--no-tags', '--no-write-fetch-head', '--depth=1',
                        f'https://github.com/{REPOSITORY}.git', reviewed], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
    receipt_path = (manifest.parent / 'debian-review.json').as_posix()
    paths = [*selected, receipt_path]
    deb.require(from_tree(checkout, reviewed, paths) == {
        **payload, **from_tree(checkout, source, [receipt_path]),
    }, 'GitHub-approved receipt or payload differs from the candidate')


def emit_capability(output: Path, payload: deb.Payload, evidence: dict, license_file: tuple[bytes, int]) -> dict:
    # Debian names forbid underscores. Capability IDs forbid plus signs.
    capability_id = evidence['capability_id']
    name = 'orkestr-cap-' + capability_id.replace('_', '+')
    deb.require(not {'copyright', 'dispatch-evidence.json'}.intersection(payload),
                'Debian package file ownership conflict')
    installed = {**payload, 'copyright': license_file}
    if 'capability_dispatch' in evidence:
        installed['dispatch-evidence.json'] = (deb.json_bytes(evidence['capability_dispatch']), 0o644)
    return deb.build(output, name, deb_version(evidence['capability_version']) + '-1', 'all',
                     'capabilities/' + capability_id, installed,
                     {'capability_manifest': 'orkestr.yaml'}, evidence, 0)


def build(checkout: Path, source: str, bundle: Path, output: Path, plan_file: Path | None = None,
          validator: Path | None = None, gitleaks: Path | None = None, *,
          legacy_baseline: bool = False) -> dict:
    require_source(checkout, source)
    version = workspace_version(checkout, source)
    epoch = int(git(checkout, 'show', '-s', '--format=%ct', source))
    package_version = f'{deb_version(version)}+git.{epoch}.{source}-1'
    tree = source_tree(checkout, source)
    if legacy_baseline:
        inventory = ''.join(name + '\n' for name in sorted(runtime_manifests(tree)))
        deb.require(source == LEGACY_BASELINE and plan_file is None
                    and deb.sha(inventory.encode()) == LEGACY_MANIFEST_INVENTORY,
                    'legacy bootstrap requires the reviewed rollback source and manifest inventory')
        proposed, reviewed = {}, []
    else:
        eligible, proposed = capability_selection(checkout, source, tree, validator)
        reviewed = capability_plan(eligible, source, plan_file)
    broker = broker_area(tree)
    areas = (broker, *SERVICE_AREAS)
    sources = [name for name in sorted(tree) if name.startswith(tuple(area + '/' for area in areas))
               and name.endswith('.py') and not {'tests', 'fixtures'}.intersection(PurePosixPath(name).parts)
               and not PurePosixPath(name).name.startswith('test_')
               and not name.endswith('_fixture.py') and not name.endswith(('/deb.py', '/build_debs.py', '/capability_review.py'))]
    deb.require(all(any(name.startswith(area + '/') for name in sources) for area in areas),
                'product Python source inventory is incomplete')
    if not legacy_baseline and 'packaging/service/prepare.py' in sources:
        sources.append(PUBLIC_ORIGIN_SOURCE)
    license_name = 'copyright'
    source_files = from_tree(checkout, source, ['LICENSE', *sources])
    provenance = {'repository': REPOSITORY, 'source_commit': source, 'source_date_epoch': epoch,
                  'source_version': version, 'apt_origin': ORIGIN}
    deb.require(not output.exists() and not output.is_symlink(), 'fresh Debian output directory required')
    with TemporaryDirectory(prefix='.deb-build-', dir=output.parent) as temp:
        work = Path(temp)
        pair, arch = verify_pair(checkout, bundle, work / 'pair', source, version)
        packages = work / 'packages'
        packages.mkdir()
        paired = {**provenance, 'paired_artifacts_sha256': deb.file_sha(work / 'pair/paired-artifacts.json')}
        catalog: dict = {'format': deb.CATALOG, 'packages': [], 'proposed_capabilities': list(proposed.values())}

        def emit(suffix: str, debian_version: str, architecture: str, component: str, payload: deb.Payload,
                 compatibility: dict[str, str], evidence: dict[str, object], depends: str = '') -> None:
            name = 'orkestr-' + suffix
            deb.require(license_name not in payload, 'Debian package file ownership conflict')
            payload = {**payload, license_name: source_files['LICENSE']}
            package = deb.build(packages, name, debian_version, architecture, component, payload,
                                compatibility, evidence, epoch, depends=depends)
            catalog['packages'].append(package)

        emit('core', package_version, arch, 'core', {
            'server': ((work / 'pair/bin/orkestr-v2-server').read_bytes(), 0o755),
            'paired-artifacts.json': ((work / 'pair/paired-artifacts.json').read_bytes(), 0o644),
        }, {'service_server': 'server', 'paired_receipt': 'paired-artifacts.json'}, paired,
             f"libc6 (>= {pair['build_contract']['required_glibc']})")
        emit('ui', package_version, arch, 'web', {
            name: ((work / 'pair/ui' / name).read_bytes(), 0o644) for name in pair['web']['files']
        }, {'web_index': 'index.html'}, paired)
        emit('broker', package_version, 'all', 'broker', broker_payload(source_files, broker),
             {'broker_entry': BROKER_INSTALLED + '/server.py'}, provenance,
             'python3 (>= 3.12), bubblewrap, util-linux, ca-certificates')
        emit('service-tools', package_version, 'all', 'tools', {
            name: data for name, data in source_files.items()
            if name.startswith('packaging/service/') or name == PUBLIC_ORIGIN_SOURCE
        }, {'service_preparer': 'packaging/service/selected.py'}, provenance, 'python3 (>= 3.12)')
        emit('wa-adapter', package_version, 'all', 'adapter', {
            **{'v2/' + name: data for name, data in source_files.items() if name.startswith('compat/v1_runtime/')},
            'REVISION': ((source + '\n').encode(), 0o644),
        }, {'python_namespace': 'v2/compat/v1_runtime/__init__.py', 'adapter_revision': 'REVISION'},
             provenance, 'python3 (>= 3.12)')
        for row in reviewed:
            deb.require(validator is not None and gitleaks is not None,
                        'approved capability validator and redacted secret scanner required')
            assert validator is not None and gitleaks is not None
            payload, evidence = reviewed_payload(checkout, source, row, validator, gitleaks)
            catalog['packages'].append(emit_capability(packages, payload, {**provenance, **evidence},
                                                      source_files['LICENSE']))
        deb.check_lock(catalog['packages'])
        (packages / 'packages.json').write_bytes(deb.json_bytes(catalog))
        packages.rename(output)
    for capability in proposed.values():
        print(f"{capability['id']} {capability['status']}")
    return catalog


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--checkout', type=Path, required=True)
    parser.add_argument('--source', required=True)
    parser.add_argument('--bundle', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--capabilities-plan', type=Path)
    parser.add_argument('--capability-validator', type=Path)
    parser.add_argument('--gitleaks', type=Path)
    args = parser.parse_args()
    try:
        catalog = build(args.checkout, args.source, args.bundle, args.output, args.capabilities_plan,
                        args.capability_validator, args.gitleaks)
    except deb.Rejected as error:
        raise SystemExit(f'Debian build blocked: {error}') from None
    except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.CalledProcessError, tarfile.TarError):
        # Inputs can contain private text. Keep detailed diagnostic values out of the CLI log.
        raise SystemExit('Debian build rejected its source, paired bundle or packaging plan') from None
    print(f"Built {len(catalog['packages'])} Debian staging packages")


if __name__ == '__main__':
    main()
