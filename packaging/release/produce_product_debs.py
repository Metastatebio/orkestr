#!/usr/bin/env python3
"""Bind a landed Product source, its image pair, five stage packages and enrolled capability packages."""
import argparse
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from urllib.error import URLError
from zipfile import BadZipFile

HERE = Path(__file__).resolve().parent
sys.path[:0] = [str(HERE), str(HERE.parent / 'service')]
import artifact_custody as custody
import build_debs
import capability_packages as capabilities
import deb

PRODUCT_PACKAGES = {
    'orkestr-core': 'amd64', 'orkestr-ui': 'amd64', 'orkestr-broker': 'all',
    'orkestr-service-tools': 'all', 'orkestr-wa-adapter': 'all',
}


def verify_image_policy(source, policy):
    legacy = source == build_debs.LEGACY_BASELINE
    native = 'debian' in policy
    rollback = policy.get('rollback_baseline', False)
    queue = (policy['event'] == 'merge_group'
             and re.fullmatch(r'gh-readonly-queue/integration/pr-[1-9][0-9]*-[0-9a-f]{40}',
                              policy['run_branch']))
    push = policy['event'] == 'push' and policy['run_branch'] == 'integration'
    deb.require(type(rollback) is bool and (
        (legacy and queue and not native and not rollback)
        or (not legacy and native and ((rollback and queue) or (not rollback and push)))
    ), 'unexpected image input policy')
    return legacy


def verify_enrollment_policy(policy, pins):
    """Only a protected integration push candidate can carry enrolled capability packages."""
    deb.require(not pins or ('debian' in policy and policy.get('rollback_baseline', False) is False
                             and policy['event'] == 'push'),
                'capability enrollment requires an integration push candidate')


def add_capabilities(checkout, source, pins, native, work, tools=None):
    """Return enrolled capability rows built from the landed source, or none."""
    if not pins:
        return None, [], []
    if native is not None:
        image = json.loads((native / 'packages.json').read_bytes())['packages']
        deb.require(not {row['package'] for row in image} & {capabilities.package_name(name) for name in pins},
                    'enrolled capability is also an image package')
    # The release sequence counts the full history, so a shallow checkout would stamp a lower version.
    deb.require(build_debs.git(checkout, 'rev-parse', '--is-shallow-repository').strip() == b'false',
                'capability release versions need the full source history')
    validator, scanner = tools or capabilities.prepare_tools(checkout, work / 'capability-tools')
    return capabilities.produce(checkout, source, pins, validator, scanner, work)


def repeat_baseline(checkout, source, bundle, work):
    first, repeat = (work / name for name in ('packages', 'repeat'))
    for dest in (first, repeat):
        build_debs.build(checkout, source, bundle, dest, legacy_baseline=True)
    deb.require({p.name: deb.file_sha(p) for p in first.iterdir()}
                == {p.name: deb.file_sha(p) for p in repeat.iterdir()}, 'rollback baseline repeat build drift')
    return first


def verify_packages(directory, checkout, source, pair, pair_dir, version):
    catalog = json.loads((directory / 'packages.json').read_bytes())
    deb.require(catalog['format'] == deb.CATALOG, 'unexpected Debian catalog version')
    rows = [row for row in catalog['packages'] if row['package'] in PRODUCT_PACKAGES]
    deb.require({row['package']: row['architecture'] for row in rows} == PRODUCT_PACKAGES,
                'incomplete Product packages')
    epoch = int(build_debs.git(checkout, 'show', '-s', '--format=%ct', source))
    expected_version = f'{build_debs.deb_version(version)}+git.{epoch}.{source}-1'
    for row in rows:
        deb.require(row['version'] == expected_version and row['provenance']['source_commit'] == source
                    and row['provenance']['repository'] == build_debs.REPOSITORY
                    and row['provenance']['apt_origin'] == build_debs.ORIGIN, 'package source mismatch')
    deb.verify_install_set([(directory / deb.package_filename(row['package'], row['version'], row['architecture']),
                             row) for row in rows])
    by_name = {row['package']: row for row in rows}
    for package, root, inputs in (
        ('orkestr-core', 'core', {'server': 'bin/orkestr-v2-server',
                                 'paired-artifacts.json': 'paired-artifacts.json'}),
        ('orkestr-ui', 'web', {name: 'ui/' + name for name in pair['web']['files']}),
    ):
        files = by_name[package]['files']
        prefix = f'/{deb.STAGE}/{root}/'
        deb.require(set(files) == {prefix + name for name in inputs.keys() | {'copyright'}}
                    and all(files[prefix + name]['sha256'] == deb.file_sha(pair_dir / input_path)
                            for name, input_path in inputs.items()), 'Debian bytes differ from retained pair')
    return sorted(rows, key=lambda row: row['package'])


def produce(repo, source, output):
    policy = json.loads((HERE / 'image-inputs.json').read_bytes())[source]
    legacy = verify_image_policy(source, policy)
    pins = capabilities.enrolled(source)
    verify_enrollment_policy(policy, pins)
    policy.update(head=source, branch='integration', job='linux-image-amd64', repository_id=1500528200,
                  workflow_id=457789284, workflow_path='.github/workflows/v2-image.yml')
    log = custody.verify_job(build_debs.REPOSITORY, repo, policy)
    deb.require(not output.exists() and not output.is_symlink(), 'fresh producer output required')
    with tempfile.TemporaryDirectory(prefix='.product-producer-', dir=output.parent) as temp:
        work = Path(temp)
        result = work / 'output'
        result.mkdir()
        inputs = {}
        for role in ('pair', 'debian'):
            if role in policy:
                archive = result / f'image-{role}.zip'
                inputs[role] = custody.download(build_debs.REPOSITORY, policy, log, policy[role], archive)
                custody.unpack(archive, work / role)
        checkout = work / 'source'
        subprocess.run(['git', '--no-replace-objects', '-C', repo, 'worktree', 'add', '--detach', checkout, source],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            bundle = work / 'pair/bundle'
            version = tomllib.loads((checkout / 'Cargo.toml').read_text())['workspace']['package']['version']
            pair_dir = work / 'sealed'
            pair, arch = build_debs.verify_pair(checkout, bundle, pair_dir, source, version)
            deb.require(arch == 'amd64', 'unexpected pair architecture')
            if legacy:
                packages = repeat_baseline(checkout, source, bundle, work)
            else:
                packages = work / 'debian'
                acceptance = json.loads((packages / 'apt-acceptance.json').read_bytes())
                deb.require(acceptance['repeat_product_digest_match'] is True, 'missing image repeat-build check')
            rows = verify_packages(packages, checkout, source, pair, pair_dir, version)
            built, capability_rows, probes = add_capabilities(checkout, source, pins,
                                                              None if legacy else packages, work)
        finally:
            subprocess.run(['git', '-C', repo, 'worktree', 'remove', '--force', checkout],
                           check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for row in rows:
            shutil.copyfile(packages / row['filename'], result / row['filename'])
        for row in capability_rows:
            shutil.copyfile(built / row['filename'], result / row['filename'])
        rows = sorted(rows + capability_rows, key=lambda row: row['package'])
        deb.verify_install_set([(result / row['filename'], row) for row in rows])
        catalog = {'format': deb.CATALOG, 'packages': rows}
        (result / 'packages.json').write_bytes(deb.json_bytes(catalog))
        receipt = {'format': 'orkestr-product-producer-inputs-v1', 'source_commit': source,
                   'image_run': {field: policy[field] for field in ('repository_id', 'workflow_id', 'workflow_path',
                                 'workflow_sha256', 'event', 'run_branch', 'head')},
                   'image_uploads': inputs, 'legacy_baseline': legacy,
                   'catalog_sha256': deb.file_sha(result / 'packages.json')}
        if pins:
            # The Host collector compares this with the enrollment at the producer head.
            receipt.update(capability_enrollment=pins, capability_probes=probes)
        (result / 'producer-inputs.json').write_bytes(custody.json_bytes(receipt))
        result.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', type=Path, default=Path.cwd())
    parser.add_argument('--source', required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    try:
        produce(args.repo.resolve(), args.source, args.output.resolve())
    except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError,
            BadZipFile, URLError, tarfile.TarError):
        parser.exit(2, 'Product producer refused the reviewed source, image job or package bytes\n')
    print('Verified five Product package archives, enrolled capability packages and retained image inputs')


if __name__ == '__main__':
    main()
