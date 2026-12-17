"""Package boundaries shared by CI and the release lock importer."""

import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path[:0] = [str(Path(__file__).resolve().parents[1]),
               str(Path(__file__).resolve().parents[2] / 'oss')]
import build_debs
import deb
import debian_acceptance
import deb_repository


class CapabilityIntakeTest(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.checkout = self.root / 'checkout'
        self.checkout.mkdir()
        self.git('init', '-q')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.manifest = 'capabilities/example.health/orkestr.yaml'
        self.directory = self.checkout / Path(self.manifest).parent
        self.directory.mkdir(parents=True)
        self.review_path = self.directory / 'debian-review.json'
        self.plan = self.root / 'plan.json'
        self.normalized = {'id': 'example.health_probe', 'version': '2.0.0-beta.1',
                           'config_schema': 'schemas/config.json',
                           'operations': [{'input_schema': 'schemas/input.json'}],
                           'health': {'probe': 'bin/probe'}}
        self.validator = self.root / 'validator'
        self.scanner = self.root / 'gitleaks'
        self.scanner.write_text('#!/bin/sh\n[ "$1 $2 $3" = "dir --no-banner --redact" ]\n')
        self.scanner.chmod(0o755)
        files = {'orkestr.yaml': b'fixture manifest YAML\n', 'SKILL.md': b'# Fixture\n',
                 'schemas/config.json': b'{}\n', 'schemas/input.json': b'{}\n', 'bin/probe': b'#!/bin/sh\n'}
        self.receipt = {'format': 'orkestr-capability-review-v1', 'manifest': self.manifest,
                        'review': {'tier': 'T1', 'reference': 'test fixture'}, 'id': self.normalized['id'],
                        'version': self.normalized['version'], 'files': {}}
        for name, data in files.items():
            path = self.directory / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            mode = 0o755 if name == 'bin/probe' else 0o644
            path.chmod(mode)
            self.receipt['files'][name] = {'sha256': deb.sha(data), 'mode': mode, 'bytes': len(data)}
        self.source = self.commit_review()

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.checkout, *args])

    def commit_review(self):
        self.review_path.write_bytes(deb.json_bytes(self.receipt))
        self.git('add', '.')
        self.git('commit', '-qm', 'Fixture source')
        return self.git('rev-parse', 'HEAD').decode().strip()

    def validate(self, source, row=None):
        self.validator.write_text('#!/bin/sh\ncat <<\'EOF\'\n' + json.dumps(self.normalized) + '\nEOF\n')
        self.validator.chmod(0o755)
        if row is None:
            row = build_debs.make_plan(self.checkout, source)['capabilities'][0]
        return build_debs.reviewed_payload(self.checkout, source, row, self.validator, self.scanner)

    def test_exact_source_plan_packages_every_runtime_manifest(self):
        fixture = 'capabilities/fixtures/example/orkestr.yaml'
        tree = build_debs.source_tree(self.checkout, self.source) | {fixture}
        self.assertEqual(build_debs.capability_plan({fixture}, self.source, None), [])
        with self.assertRaisesRegex(deb.Rejected, 'require a reviewed packaging plan'):
            build_debs.capability_plan(tree, self.source, None)
        value = build_debs.make_plan(self.checkout, self.source)
        self.plan.write_bytes(deb.json_bytes(value))
        row, = build_debs.capability_plan(tree, self.source, self.plan)
        with self.assertRaisesRegex(deb.Rejected, 'plan source'):
            build_debs.capability_plan(tree, '1' * 40, self.plan)
        # A local edit cannot alter the tracked source passed to the validator or scanner.
        (self.directory / 'orkestr.yaml').write_text('uncommitted edit')
        payload, evidence = self.validate(self.source, row)
        self.assertEqual(payload['orkestr.yaml'][0], b'fixture manifest YAML\n')
        self.assertEqual(evidence['capability_manifest_sha256'], deb.sha(payload['orkestr.yaml'][0]))
        self.assertEqual(evidence['capability_payload_sha256'], deb.sha(deb.json_bytes(self.receipt['files'])))
        self.assertEqual(evidence['review_sha256'], deb.sha(self.review_path.read_bytes()))
        package = build_debs.emit_capability(self.root, payload, {**evidence, 'apt_origin': build_debs.ORIGIN},
                                             (b'Fixture license\n', 0o644))
        self.assertEqual((package['package'], package['version']), ('orkestr-cap-example.health+probe', '2.0.0~beta.1-1'))

    def test_refuses_stale_plan_and_reviewed_bytes(self):
        row, = build_debs.make_plan(self.checkout, self.source)['capabilities']
        for field in ('id', 'version', 'manifest_sha256', 'review_sha256'):
            with self.subTest(field=field), self.assertRaisesRegex(deb.Rejected, 'differs from the exact-source review'):
                self.validate(self.source, {**row, field: 'a' * 64})
        (self.directory / 'SKILL.md').write_text('changed tracked content')
        changed = self.commit_review()
        with self.assertRaisesRegex(deb.Rejected, 'files differ from the exact-source review'):
            self.validate(changed)

    def test_refuses_review_receipt_identity_and_missing_references(self):
        for field, altered in (('id', 'example.wrong'), ('version', '2.1.0')):
            original = self.receipt[field]
            with self.subTest(field=field), self.assertRaisesRegex(deb.Rejected, 'validated capability identity'):
                self.receipt[field] = altered
                self.validate(self.commit_review())
            self.receipt[field] = original
        for filename in ('schemas/config.json', 'schemas/input.json', 'bin/probe'):
            inventory = self.receipt['files']
            with self.subTest(filename=filename), self.assertRaisesRegex(deb.Rejected, 'references a missing payload'):
                removed = inventory.pop(filename)
                self.validate(self.commit_review())
            inventory[filename] = removed

    def test_refuses_scanner_failure_without_publishing(self):
        self.scanner.write_text('#!/bin/sh\nexit 1\n')
        with self.assertRaises(subprocess.CalledProcessError):
            self.validate(self.source)


class DebianPackageTest(unittest.TestCase):
    def test_stage_rejects_selectors_private_files_and_overlapping_ownership(self):
        for path in ('../etc/test', '/usr/bin/tool', 'current/server', 'runtime/state.sqlite3', 'keys/tls.pem'):
            with self.subTest(path=path), self.assertRaises(deb.Rejected):
                deb.relative_path(path)
        owners = {}
        deb.check_ownership(owners, str(deb.STAGE / 'core/server'), 'orkestr-core')
        for path in ('core/server', 'core', 'core/server/bin'):
            with self.subTest(path=path), self.assertRaisesRegex(deb.Rejected, 'ownership conflict'):
                deb.check_ownership(owners, str(deb.STAGE / path), 'orkestr-broker')

    def test_public_private_overlap_is_refused_before_any_dpkg_state(self):
        with TemporaryDirectory() as work:
            root = Path(work)
            archives = []
            for name in sorted(debian_acceptance.PRODUCT_PACKAGES | {debian_acceptance.REHEARSAL_CAPABILITY}):
                for version in ('1.0.0', '1.1.0'):
                    entry = deb.build(root, name, version, 'all', name, {'payload': (b'fixture', 0o644)}, {},
                                      {'apt_origin': 'Orkestr-Public'}, 0)
                    archives.append((root / entry['filename'], entry))
            public = archives[0][1]
            private = deb.build(root, 'orkestr-private-overlay', '1.0.0', 'all', public['package'],
                                {'payload': (b'overlay', 0o644)}, {}, {'apt_origin': 'Orkestr-Private'}, 0)
            private_archive = root / private['filename']
            deb.verify(private_archive, private)
            with self.assertRaisesRegex(deb.Rejected, 'ownership conflict'):
                deb.verify_install_set([archives[0], (private_archive, private)])
            with self.assertRaisesRegex(deb.Rejected, 'outside its assigned stage root'):
                deb.check_origin_paths(private)
            # Even a conflict solely in the later lock must precede the first
            # install. The mocked lock slot preserves the six required names.
            current = archives[1::2]
            current[-1][1]['files'] = current[0][1]['files']
            with self.assertRaisesRegex(deb.Rejected, 'ownership conflict'):
                debian_acceptance.install_roundtrip(root / 'install', archives[::2], current, None)
            self.assertFalse((root / 'install').exists())

    def test_signed_private_archive_refuses_payload_in_public_stage(self):
        with TemporaryDirectory() as work:
            root = Path(work)
            entry = deb.build(root, 'orkestr-private-overlay', '1.0.0', 'all', 'core',
                              {'server': (b'overlay', 0o644)}, {}, {'apt_origin': 'Orkestr-Private'}, 0)
            catalog = root / 'packages.json'
            catalog.write_bytes(deb.json_bytes({'format': deb.CATALOG, 'packages': [entry]}))
            with self.assertRaisesRegex(deb.Rejected, 'outside its assigned stage root'):
                deb_repository.assemble(root / 'archive', 'Orkestr-Private', ['amd64'], [catalog], 'A' * 40)
            self.assertFalse((root / 'archive').exists())


if __name__ == '__main__':
    unittest.main()
