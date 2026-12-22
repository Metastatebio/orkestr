"""Package boundaries shared by CI and the release lock importer."""

from contextlib import redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path[:0] = [str(Path(__file__).resolve().parents[1]),
               str(Path(__file__).resolve().parents[2] / 'oss')]
import build_debs
import capability_review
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
        self.normalized = {'id': 'example.health_probe', 'version': '2.0.0-beta.1', 'lifecycle': 'reviewed',
                           'config_schema': 'schemas/config.json', 'kind': 'watcher',
                           'operations': [{'input_schema': 'schemas/input.json'}],
                           'health': {'probe': 'bin/probe'}, 'permissions': ['chat:read:current'],
                           'secrets': [], 'grants': {'chats': ['chat:fixture']},
                           'alert_route': {'default': 'info'}}
        self.validator = self.root / 'validator'
        self.scanner = self.root / 'gitleaks'
        self.scanner.write_text('#!/bin/sh\n[ "$1 $2 $3" = "dir --no-banner --redact" ]\n')
        self.scanner.chmod(0o755)
        files = {'orkestr.yaml': b'fixture manifest YAML\n', 'SKILL.md': b'# Fixture\n',
                 'schemas/config.json': b'{}\n', 'schemas/input.json': b'{}\n', 'bin/probe': b'#!/bin/sh\n'}
        self.receipt = {'format': 'orkestr-capability-review-v1', 'manifest': self.manifest,
                        'review': {'tier': 'T0', 'reference': 'test fixture'}, 'id': self.normalized['id'],
                        'version': self.normalized['version'], 'files': {}}
        for name, data in files.items():
            path = self.directory / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            mode = 0o755 if name == 'bin/probe' else 0o644
            path.chmod(mode)
            self.receipt['files'][name] = {'sha256': deb.sha(data), 'mode': mode, 'bytes': len(data)}
        self.source = self.commit_review()
        binding = capability_review.proposal_binding(deb.file_sha(self.review_path), 'chat:fixture')
        proposals = patch.dict(os.environ, {'ORKESTR_CAPABILITY_PROPOSAL_SHA256S': binding})
        proposals.start()
        self.addCleanup(proposals.stop)

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.checkout, *args])

    def commit_review(self):
        self.review_path.write_bytes(deb.json_bytes(self.receipt))
        return self.commit_source()

    def commit_source(self):
        self.git('add', '.')
        self.git('commit', '-qm', 'Fixture source')
        return self.git('rev-parse', 'HEAD').decode().strip()

    def fixture_validator(self):
        self.validator.write_text('#!/bin/sh\ncat <<\'EOF\'\n' + json.dumps(self.normalized) + '\nEOF\n')
        self.validator.chmod(0o755)
        return self.validator

    def make_plan(self, source):
        return build_debs.make_plan(self.checkout, source, self.fixture_validator())

    def validate(self, source, row=None, *, validator=None):
        validator = validator or self.fixture_validator()
        if row is None:
            row = build_debs.make_plan(self.checkout, source, validator)['capabilities'][0]
        return build_debs.reviewed_payload(self.checkout, source, row, validator, self.scanner)

    def test_workspace_version_reads_core_and_earlier_root_layouts(self):
        with self.assertRaisesRegex(deb.Rejected, 'no Cargo workspace manifest'):
            build_debs.workspace_version(self.checkout, self.source)
        (self.checkout / 'Cargo.toml').write_text('[workspace.package]\nversion = "1.0.0"\n')
        root_layout = self.commit_source()
        (self.checkout / 'core').mkdir()
        self.git('mv', 'Cargo.toml', 'core/Cargo.toml')
        (self.checkout / 'core/Cargo.toml').write_text('[workspace.package]\nversion = "1.0.1"\n')
        core_layout = self.commit_source()
        self.assertEqual(build_debs.workspace_version(self.checkout, root_layout), '1.0.0')
        self.assertEqual(build_debs.workspace_version(self.checkout, core_layout), '1.0.1')

    def test_exact_source_plan_packages_every_runtime_manifest(self):
        fixture = 'capabilities/fixtures/example/orkestr.yaml'
        tree = build_debs.source_tree(self.checkout, self.source) | {fixture}
        eligible, proposed = build_debs.capability_selection(self.checkout, self.source, tree, self.fixture_validator())
        self.assertEqual(eligible, {self.manifest})
        self.assertEqual(proposed, {})
        self.assertEqual(build_debs.capability_plan(set(), self.source, None), [])
        with self.assertRaisesRegex(deb.Rejected, 'require a reviewed packaging plan'):
            build_debs.capability_plan(eligible, self.source, None)
        value = self.make_plan(self.source)
        self.plan.write_bytes(deb.json_bytes(value))
        row, = build_debs.capability_plan(eligible, self.source, self.plan)
        with self.assertRaisesRegex(deb.Rejected, 'plan source'):
            build_debs.capability_plan(eligible, '1' * 40, self.plan)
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
        self.assertEqual(evidence['capability_dispatch']['schema_sha256'], {})

    def test_artifact_binds_host_tool_input_schema_to_reviewed_bytes(self):
        self.normalized.update(kind='host_tool', operations=[
            {'name': 'lookup', 'permissions': ['chat:read:current'], 'input_schema': 'schemas/input.json'},
        ])
        with patch.object(build_debs, 'verify_approval'):
            payload, evidence = self.validate(self.source)
        package = build_debs.emit_capability(self.root, payload, {**evidence, 'apt_origin': build_debs.ORIGIN},
                                             (b'Fixture license\n', 0o644))
        dispatch = evidence['capability_dispatch']
        self.assertEqual(dispatch['schema_sha256'], {'schemas/input.json': deb.sha(payload['schemas/input.json'][0])})
        path = str(deb.STAGE / 'capabilities/example.health_probe/dispatch-evidence.json')
        self.assertEqual(package['files']['/' + path]['sha256'], deb.sha(deb.json_bytes(dispatch)))
        self.assertNotEqual(dispatch['payload_sha256'], evidence['capability_payload_sha256'])

    def test_lifecycle_controls_runtime_package_selection(self):
        validator = os.environ.get('CAPABILITY_TEST_VALIDATOR')
        if not validator:
            self.skipTest('requires the Rust capability validator used by image CI')
        validator = Path(validator)
        fixture = (Path(__file__).resolve().parents[3] / 'capabilities/fixtures/debian/prior/orkestr.yaml').read_text()
        reviewed = fixture.replace('fixture.debian-rehearsal', self.receipt['id'])
        reviewed = reviewed.replace('version: 1.0.0', f"version: {self.receipt['version']}")
        reviewed = reviewed.replace('chat:fixture-debian-rehearsal', 'chat:fixture') + '\nlifecycle: reviewed\n'
        raw = reviewed.encode()
        (self.directory / 'orkestr.yaml').write_bytes(raw)
        self.receipt['files'] = {name: self.receipt['files'][name] for name in ('orkestr.yaml', 'SKILL.md')}
        self.receipt['files']['orkestr.yaml'].update(sha256=deb.sha(raw), bytes=len(raw))
        proposed_path = self.checkout / 'capabilities/example.proposed/orkestr.yaml'
        proposed_path.parent.mkdir()
        proposed_path.write_text(reviewed.replace(self.receipt['id'], 'example.proposed')
                                 .replace('lifecycle: reviewed', 'lifecycle: proposed'))
        self.review_path.unlink()
        source = self.commit_source()
        reviewed_digest = deb.sha(self.manifest.encode())
        with self.assertRaisesRegex(deb.Rejected, rf'^CAPABILITY_MISSING_RECEIPT .*sha256:{reviewed_digest}'):
            build_debs.make_plan(self.checkout, source, validator)
        runtime_source = Path(__file__).resolve().parents[2] / 'oss/runtime_source.py'

        def image_source(checkout, commit):
            return subprocess.run([sys.executable, '-I', '-S', '-B', runtime_source, checkout, commit,
                                   validator, self.scanner], capture_output=True, text=True)

        refused = image_source(self.checkout, source)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('CAPABILITY_MISSING_RECEIPT', refused.stderr)
        self.assertTrue(proposed_path.exists())

        (self.checkout / 'Cargo.toml').write_text('[workspace.package]\nversion = "1.0.0"\n')
        (self.checkout / 'LICENSE').write_text('Fixture license\n')
        for filename in ('broker/server.py', 'packaging/service/selected.py', 'compat/v1_runtime/__init__.py'):
            path = self.checkout / filename
            path.parent.mkdir(parents=True)
            path.write_text('# Fixture\n')
        (self.directory / 'unreviewed.py').write_text('# Outside the receipt\n')
        source = self.commit_review()
        value = build_debs.make_plan(self.checkout, source, validator)
        self.assertEqual([row['manifest'] for row in value['capabilities']], [self.manifest])
        self.plan.write_bytes(deb.json_bytes(value))
        binding = capability_review.proposal_binding(deb.file_sha(self.review_path), 'chat:fixture')

        def verify_pair(_checkout, _bundle, target, _source, _version):
            (target / 'bin').mkdir(parents=True)
            (target / 'bin/orkestr-v2-server').write_bytes(b'Fixture server')
            (target / 'paired-artifacts.json').write_bytes(b'{}')
            (target / 'ui').mkdir()
            (target / 'ui/index.html').write_bytes(b'Fixture UI')
            return {'build_contract': {'required_glibc': '2.36'}, 'web': {'files': ['index.html']}}, 'amd64'

        output = self.root / 'debian'
        stdout = StringIO()
        with patch.object(build_debs, 'verify_pair', side_effect=verify_pair), redirect_stdout(stdout), \
                patch.dict(os.environ, {'ORKESTR_CAPABILITY_PROPOSAL_SHA256S': binding}):
            catalog = build_debs.build(self.checkout, source, self.root / 'bundle', output, self.plan,
                                       validator, self.scanner)
        self.assertEqual(stdout.getvalue(), 'example.proposed proposed (not packaged)\n')
        self.assertEqual(catalog['proposed_capabilities'],
                         [{'id': 'example.proposed', 'status': 'proposed (not packaged)'}])
        self.assertEqual(json.loads((output / 'packages.json').read_bytes()), catalog)
        packages = [row for row in catalog['packages'] if row['package'].startswith('orkestr-cap-')]
        self.assertEqual([row['package'] for row in packages], ['orkestr-cap-example.health+probe'])
        deb.verify(output / packages[0]['filename'], packages[0])

        runtime = self.root / 'image-source'
        self.git('clone', '--quiet', self.checkout, runtime)
        with patch.dict(os.environ, {'ORKESTR_CAPABILITY_PROPOSAL_SHA256S': binding}):
            selected = image_source(runtime, source)
        self.assertEqual(selected.returncode, 0, selected.stderr)
        self.assertIn('OCI runtime excluded example.proposed', selected.stdout)
        self.assertFalse((runtime / proposed_path.parent.relative_to(self.checkout)).exists())
        reviewed_runtime = runtime / self.directory.relative_to(self.checkout)
        self.assertEqual({path.name for path in reviewed_runtime.iterdir()}, {'orkestr.yaml', 'SKILL.md'})
        self.assertEqual((reviewed_runtime / 'orkestr.yaml').read_bytes(), raw)
        self.assertEqual(subprocess.check_output(['git', '-C', runtime, 'show',
                                                  f'{source}:broker/server.py']), b'# Fixture\n')
        excluded = (proposed_path.relative_to(self.checkout), self.directory.relative_to(self.checkout) / 'unreviewed.py')
        for path in excluded:
            oid = self.git('rev-parse', f'{source}:{path}').decode().strip()
            absent = subprocess.run(['git', '-C', runtime, 'cat-file', '-e', oid], capture_output=True)
            self.assertNotEqual(absent.returncode, 0)

    def test_refuses_stale_plan_and_reviewed_bytes(self):
        row, = self.make_plan(self.source)['capabilities']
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
            with self.subTest(filename=filename), self.assertRaisesRegex(
                deb.Rejected, r'^CAPABILITY_INVALID_MANIFEST example\.health_probe .*references a missing payload'
            ):
                removed = inventory.pop(filename)
                self.validate(self.commit_review())
            inventory[filename] = removed

    def test_credential_write_cannot_self_approve_at_any_tier(self):
        manifest = (Path(__file__).resolve().parents[3]
                    / 'capabilities/fixtures/debian/prior/orkestr.yaml').read_text()
        manifest = manifest.replace('permissions: []', 'permissions: [credential:write:fixture]')
        manifest = manifest.replace('id: fixture.debian-rehearsal', f"id: {self.normalized['id']}")
        manifest = manifest.replace('version: 1.0.0', f"version: {self.normalized['version']}")
        raw = manifest.encode()
        (self.directory / 'orkestr.yaml').write_bytes(raw)
        self.receipt['files']['orkestr.yaml'].update(sha256=deb.sha(raw), bytes=len(raw))
        self.normalized.update(permissions=['credential:write:fixture'], kind='skill', operations=[],
                               config_schema=None, health=None)
        for tier, reason in [('T0', 'T2 required'), ('T2', 'owner approval records are unsupported')]:
            with self.subTest(tier=tier):
                self.receipt['review']['tier'] = tier
                source = self.commit_review()
                with self.assertRaisesRegex(deb.Rejected, f'CAPABILITY_TIER_REFUSED example.health_probe.*{reason}'):
                    self.validate(source)
                if validator := os.environ.get('CAPABILITY_TEST_VALIDATOR'):
                    row, = build_debs.make_plan(self.checkout, source, Path(validator))['capabilities']
                    with self.assertRaisesRegex(deb.Rejected, f'CAPABILITY_TIER_REFUSED example.health_probe.*{reason}'):
                        build_debs.reviewed_payload(self.checkout, source, row, Path(validator), self.scanner)

    def test_read_only_watcher_requires_exact_proposing_chat_for_t0(self):
        manifest = """schema_version: 1
id: example.health_probe
kind: watcher
version: 2.0.0-beta.1
owner:
  thread: thread:fixture-origin
grants:
  default: deny
  chats: [chat:fixture-other]
permissions: [chat:read:current]
trigger:
  schedule: "*:0/15"
  overlap: skip
  deadline: "5m"
alert_route:
  default: info
  to: owner_thread
  escalate: owner_digest
health:
  probe: bin/probe
  interval: "10m"
  stale_after: "30m"
"""
        raw = manifest.encode()
        (self.directory / 'orkestr.yaml').write_bytes(raw)
        self.receipt['files']['orkestr.yaml'].update(sha256=deb.sha(raw), bytes=len(raw))
        source = self.commit_review()
        row, = self.make_plan(source)['capabilities']
        self.normalized['grants']['chats'] = ['chat:fixture-other']
        validator = os.environ.get('CAPABILITY_TEST_VALIDATOR')
        validator = Path(validator) if validator else None
        receipt_sha = row['review_sha256']
        for binding, accepted in [
            ('', False),
            (capability_review.proposal_binding(receipt_sha, 'chat:fixture-origin'), False),
            (capability_review.proposal_binding('0' * 64, 'chat:fixture-other'), False),
            (capability_review.proposal_binding(receipt_sha, 'chat:fixture-other'), True),
        ]:
            with self.subTest(accepted=accepted), patch.dict(
                os.environ, {'ORKESTR_CAPABILITY_PROPOSAL_SHA256S': binding}
            ):
                if accepted:
                    self.validate(source, row, validator=validator)
                else:
                    with self.assertRaisesRegex(deb.Rejected, r'^CAPABILITY_TIER_REFUSED .*T1 required'):
                        self.validate(source, row, validator=validator)

    def test_manifest_sets_highest_applicable_tier(self):
        receipt_sha = deb.file_sha(self.review_path)
        binding = capability_review.proposal_binding(receipt_sha, 'chat:fixture')
        for changes, expected in [
            ({}, 0),
            ({'grants': {'chats': []}}, 1),
            ({'permissions': ['core:read:fixture'], 'kind': 'host_tool'}, 1),
            ({'permissions': ['net:egress:fixture']}, 1),
            ({'permissions': ['credential:read:granted']}, 1),
            ({'grants': {'chats': ['chat:fixture', 'chat:other']}}, 1),
            ({'alert_route': {'default': 'warn'}}, 1),
            ({'permissions': ['credential:read:granted'], 'secrets': ['fixture-name']}, 2),
            ({'permissions': ['net:egress:fixture', 'host:execute:root']}, 2),
            ({'permissions': ['billing:spend:fixture']}, 2),
            ({'permissions': ['chat:send:owner']}, 2),
            ({'permissions': ['train:change:fixture']}, 2),
            ({'permissions': ['broker:change:fixture']}, 2),
            ({'permissions': ['bio:read:fixture']}, 2),
        ]:
            with self.subTest(changes=changes):
                self.assertEqual(
                    capability_review.required_tier({**self.normalized, **changes}, receipt_sha, {binding}), expected
                )

    @patch.dict(os.environ, {'ORKESTR_CAPABILITY_COORDINATOR_IDS': '1', 'ORKESTR_CAPABILITY_REVIEWER_IDS': '2'})
    def test_t1_requires_trusted_approvals_on_reviewed_commit_and_exact_payload(self):
        self.normalized['permissions'] = ['net:egress:fixture']
        with self.assertRaisesRegex(deb.Rejected, 'CAPABILITY_TIER_REFUSED.*T1 required'):
            self.validate(self.source)
        self.receipt['review'].update(tier='T1', reference='unverified')
        with self.assertRaisesRegex(deb.Rejected, 'CAPABILITY_TIER_REFUSED.*GitHub pull request review reference'):
            self.validate(self.commit_review())

        self.receipt['review']['reference'] = 'github-pr:42'
        approved_source = self.commit_review()
        pull = {'base': {'repo': {'full_name': build_debs.REPOSITORY}, 'ref': 'integration'},
                'head': {'sha': approved_source}, 'user': {'id': 3}, 'state': 'open', 'merged': False}
        coordinator = {'user': {'id': 1}, 'state': 'APPROVED', 'commit_id': approved_source}
        reviewer = {'user': {'id': 2}, 'state': 'APPROVED', 'commit_id': approved_source}
        for invalid in (
            [{**coordinator, 'user': {'id': 3}}, reviewer],
            [{**coordinator, 'commit_id': self.source}, reviewer],
            [coordinator, reviewer, {**coordinator, 'state': 'DISMISSED'}],
            [coordinator],
        ):
            with self.subTest(invalid=invalid), patch.object(capability_review, 'pull_request_reviews',
                                                             return_value=(pull, invalid)):
                with self.assertRaisesRegex(deb.Rejected, 'CAPABILITY_TIER_REFUSED.*exact pull request head'):
                    self.validate(approved_source)
        with patch.object(capability_review, 'pull_request_reviews', return_value=(pull, [coordinator, reviewer])):
            self.validate(approved_source)
            pull.update(state='closed', merged=True)
            data = b'# Materially changed after review\n'
            (self.directory / 'SKILL.md').write_bytes(data)
            self.receipt['files']['SKILL.md'].update(sha256=deb.sha(data), bytes=len(data))
            with self.assertRaisesRegex(deb.Rejected, 'CAPABILITY_TIER_REFUSED.*receipt or payload differs'):
                self.validate(self.commit_review())

    def test_intake_failures_have_safe_diagnostics(self):
        self.scanner.write_text('#!/bin/sh\necho simulated-private-output >&2\nexit 1\n')
        with self.assertRaisesRegex(deb.Rejected, r'^CAPABILITY_SCANNER_ERROR example.health_probe .*scan failed$'):
            self.validate(self.source)
        row, = self.make_plan(self.source)['capabilities']
        self.validator.write_text('#!/bin/sh\necho simulated-private-output >&2\nexit 1\n')
        with self.assertRaisesRegex(
            deb.Rejected, r'^CAPABILITY_INVALID_MANIFEST <unvalidated-capability> .*validation failed$'
        ):
            build_debs.reviewed_payload(self.checkout, self.source, row, self.validator, self.scanner)
        self.review_path.unlink()
        self.git('add', '-u')
        self.git('commit', '-qm', 'Remove fixture receipt')
        source = self.git('rev-parse', 'HEAD').decode().strip()
        path_digest = deb.sha(self.manifest.encode())
        with self.assertRaisesRegex(
            deb.Rejected, rf'^CAPABILITY_MISSING_RECEIPT <unvalidated-capability> \(path sha256:{path_digest}\):'
        ):
            self.make_plan(source)

    def test_diagnostics_omit_unvalidated_receipt_id_and_manifest_path(self):
        synthetic_id = 'gh' + 'p_' + 'a' * 36
        self.receipt['id'] = synthetic_id
        source = self.commit_review()
        with self.assertRaises(deb.Rejected) as rejected:
            self.validate(source)
        diagnostic = str(rejected.exception)
        self.assertFalse(synthetic_id in diagnostic, 'diagnostic echoed the unvalidated receipt ID')
        self.assertRegex(diagnostic, r'^CAPABILITY_INVALID_MANIFEST <unvalidated-capability> .*identity differs')

        renamed = self.directory.with_name(synthetic_id)
        self.directory.rename(renamed)
        self.review_path = renamed / self.review_path.name
        self.receipt['manifest'] = f'capabilities/{synthetic_id}/orkestr.yaml'
        self.receipt['format'] = 'invalid'
        source = self.commit_review()
        with self.assertRaises(deb.Rejected) as rejected:
            self.make_plan(source)
        diagnostic = str(rejected.exception)
        self.assertFalse(synthetic_id in diagnostic, 'diagnostic echoed the unvalidated ID or manifest path')
        self.assertRegex(diagnostic, r'^CAPABILITY_INVALID_RECEIPT <unvalidated-capability> .*invalid review receipt')


class BrokerSourceLayoutTest(unittest.TestCase):
    """The broker package installs the same files from broker/ and from the earlier provider-broker/."""

    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.checkout = self.root / 'checkout'
        self.checkout.mkdir()
        self.git('init', '-q')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        files = {'LICENSE': 'Fixture license\n', 'core/Cargo.toml': '[workspace.package]\nversion = "1.0.0"\n',
                 'provider-broker/server.py': '# Server\n', 'provider-broker/codex_service/entry.py': '# Entry\n',
                 'provider-broker/test_server.py': '# Test\n', 'provider-broker/codex_fixture.py': '# Fixture\n',
                 'provider-broker/README.md': '# Broker\n', 'packaging/service/selected.py': '# Preparer\n',
                 'compat/v1_runtime/__init__.py': '# Adapter\n'}
        for name, text in files.items():
            path = self.checkout / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.checkout, *args])

    def commit(self):
        self.git('add', '-A')
        self.git('commit', '-qm', 'Fixture source')
        return self.git('rev-parse', 'HEAD').decode().strip()

    def broker_package(self, source):
        def verify_pair(_checkout, _bundle, target, _source, _version):
            (target / 'bin').mkdir(parents=True)
            (target / 'bin/orkestr-v2-server').write_bytes(b'Fixture server')
            (target / 'paired-artifacts.json').write_bytes(b'{}')
            (target / 'ui').mkdir()
            (target / 'ui/index.html').write_bytes(b'Fixture UI')
            return {'build_contract': {'required_glibc': '2.36'}, 'web': {'files': ['index.html']}}, 'amd64'

        output = self.root / ('debian-' + source)
        with patch.object(build_debs, 'verify_pair', side_effect=verify_pair):
            catalog = build_debs.build(self.checkout, source, self.root / 'bundle', output)
        row, = (row for row in catalog['packages'] if row['package'] == 'orkestr-broker')
        deb.verify(output / row['filename'], row)
        return row

    def test_both_layouts_install_the_same_broker_files(self):
        earlier = self.broker_package(self.commit())
        self.git('mv', 'provider-broker', 'broker')
        current = self.broker_package(self.commit())
        stage = f'/{deb.STAGE}/broker'
        self.assertEqual(set(current['files']), {f'{stage}/copyright', f'{stage}/provider-broker/server.py',
                                                 f'{stage}/provider-broker/codex_service/entry.py'})
        self.assertEqual(current['compatibility_paths'], {'broker_entry': f'{stage}/provider-broker/server.py'})
        self.assertEqual((current['files'], current['compatibility_paths']),
                         (earlier['files'], earlier['compatibility_paths']))

    def test_source_needs_exactly_one_broker_directory(self):
        (self.checkout / 'broker').mkdir()
        (self.checkout / 'broker/server.py').write_text('# Second server\n')
        with self.assertRaisesRegex(deb.Rejected, 'exactly one broker directory'):
            self.broker_package(self.commit())
        self.git('rm', '-rq', 'broker', 'provider-broker')
        with self.assertRaisesRegex(deb.Rejected, 'exactly one broker directory'):
            self.broker_package(self.commit())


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

    def test_signed_rehearsal_installs_complete_runtime_catalogs(self):
        with TemporaryDirectory() as work:
            root = Path(work)

            def catalog(directory, version, runtime, *, legacy=False):
                directory.mkdir()
                entries = []
                product = [(name, version) for name in sorted(debian_acceptance.PRODUCT_PACKAGES)]
                for name, package_version in product + runtime:
                    relative = 'payload'
                    if name == 'orkestr-service-tools':
                        prefix = 'v2/' if legacy else ''
                        relative = prefix + 'packaging/service/selected.py'
                    entries.append(deb.build(directory, name, package_version, 'all', name,
                                             {relative: (b'fixture', 0o644)}, {}, {'apt_origin': 'Orkestr-Public'}, 0))
                path = directory / 'packages.json'
                path.write_bytes(deb.json_bytes({'format': deb.CATALOG, 'packages': entries}))
                return path, {entry['package']: entry['version'] for entry in entries}

            added = 'orkestr-cap-example.added'
            retired = 'orkestr-cap-example.retired'
            kept = 'orkestr-cap-example.unchanged'
            updated = 'orkestr-cap-example.updated'
            prior, old_versions = catalog(root / 'retained', '1.0.0', [(retired, '1.0.0'), (kept, '1.0.0'),
                                                                     (updated, '1.0.0')], legacy=True)
            current, new_versions = catalog(root / 'current', '1.1.0', [(added, '1.0.0'), (kept, '1.0.0'),
                                                                        (updated, '1.1.0')])
            capability = debian_acceptance.REHEARSAL_CAPABILITY
            fixture = debian_acceptance.fixture_catalog(root / 'fixture', 'Orkestr-Public', capability)
            value = json.loads(fixture.read_bytes())
            for entry in value['packages']:
                entry['provenance']['review_sha256'] = 'a' * 64
            fixture.write_bytes(deb.json_bytes(value))
            old_versions.update({capability: '1.0.0', 'orkestr-private-fixture': '1.0.0'})
            new_versions.update({capability: '1.1.0', 'orkestr-private-fixture': '1.1.0'})

            architecture = subprocess.check_output(['dpkg', '--print-architecture']).decode().strip()
            image = os.environ.get('DEBIAN_TEST_DPKG_IMAGE')
            if image:
                report = debian_acceptance.acceptance(current, prior, fixture, architecture, image)
                self.assertEqual(report['dpkg_phases'], [
                    {'phase': 'install', 'versions': old_versions},
                    {'phase': 'upgrade', 'versions': new_versions},
                    {'phase': 'downgrade', 'versions': old_versions},
                ])
            else:
                with patch.object(debian_acceptance, 'install_roundtrip', return_value=[]) as install:
                    debian_acceptance.acceptance(current, prior, fixture, architecture, None)
                _, old_lock, new_lock, _ = install.call_args.args
                self.assertEqual({entry['package']: entry['version'] for _, entry in old_lock}, old_versions)
                self.assertEqual({entry['package']: entry['version'] for _, entry in new_lock}, new_versions)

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
