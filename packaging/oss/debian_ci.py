#!/usr/bin/env python3
"""Build Debian candidate packages and verify a release round trip using pinned inputs."""

import argparse
from pathlib import Path
import subprocess
import sys
import tarfile

sys.path[:0] = [str(Path(__file__).resolve().parent),
               str(Path(__file__).resolve().parents[1] / 'service')]
import build_debs
import capability_review
import deb
import debian_acceptance

FIXTURE = Path('capabilities/fixtures/debian')


def build_rehearsal_capability(checkout: Path, source: str, output: Path, validator: Path, scanner: Path) -> Path:
    output.mkdir()
    license_file = build_debs.from_tree(checkout, source, ['LICENSE'])['LICENSE']
    packages = []
    for version in ('prior', 'updated'):
        manifest = (FIXTURE / version / 'orkestr.yaml').as_posix()
        row, _, _ = build_debs.review_row(checkout, source, manifest)
        # This synthetic proposing chat applies only to the non-runtime rehearsal fixtures.
        binding = capability_review.proposal_binding(row['review_sha256'], 'chat:fixture-debian-rehearsal')
        payload, evidence = build_debs.reviewed_payload(checkout, source, row, validator, scanner,
                                                        trusted_proposals={binding})
        packages.append(build_debs.emit_capability(output, payload, {
            **evidence, 'repository': build_debs.REPOSITORY, 'source_commit': source,
            'apt_origin': build_debs.ORIGIN,
        }, license_file))
    catalog = output / 'packages.json'
    catalog.write_bytes(deb.json_bytes({'format': deb.CATALOG, 'packages': packages}))
    return catalog


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--checkout', type=Path, default=Path('.'))
    parser.add_argument('--source', required=True)
    parser.add_argument('--prior-source', required=True)
    parser.add_argument('--work', required=True, type=Path)
    parser.add_argument('--architecture', required=True, choices=deb.ARCHITECTURES)
    parser.add_argument('--dpkg-image', help='Existing local image to use for isolated installation')
    args = parser.parse_args()
    work = args.work
    validator = work / 'capability-target/debug/examples/capability_contract'
    scanner = work / 'gitleaks'
    plan = work / 'capability-plan.json'
    try:
        prior = work / 'debian-prior/packages.json'
        deb.require(all(entry['provenance']['source_commit'] == args.prior_source
                        and entry['provenance']['repository'] == build_debs.REPOSITORY
                        for entry in debian_acceptance.catalog_entries(prior)),
                    'retained Debian catalog does not match the pinned prior source')
        plan.write_bytes(deb.json_bytes(build_debs.make_plan(args.checkout, args.source, validator)))
        for directory in ('debian', 'debian-repeat'):
            build_debs.build(args.checkout, args.source, work / 'bundle', work / directory, plan, validator, scanner)
        fixture = build_rehearsal_capability(args.checkout, args.source, work / 'debian-rehearsal-capability',
                                            validator, scanner)
    except deb.Rejected as error:
        raise SystemExit(f'Debian build blocked: {error}') from None
    except (OSError, ValueError, RuntimeError, KeyError, TypeError, subprocess.CalledProcessError, tarfile.TarError):
        raise SystemExit('Debian build rejected its pinned source, bundle, receipt, validator or scanner') from None
    catalog = work / 'debian/packages.json'
    deb.require(catalog.read_bytes() == (work / 'debian-repeat/packages.json').read_bytes(),
                'repeat product build digest drift')
    report = debian_acceptance.acceptance(catalog, prior, fixture,
                                          args.architecture, args.dpkg_image)
    report['prior_source_commit'] = args.prior_source
    report['repeat_product_digest_match'] = True
    (work / 'debian/apt-acceptance.json').write_bytes(deb.json_bytes(report))


if __name__ == '__main__':
    main()
