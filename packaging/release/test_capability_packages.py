"""Enrolled capability packages: exact source pins, repeat builds and staged-layout probes."""
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import capability_packages as capabilities
import produce_product_debs as producer

deb = capabilities.deb
build_debs = capabilities.build_debs
ROOT = HERE.parents[1]
HARD_SWITCH = ('platform.delivery-slo', 'platform.latency-report', 'platform.owner-notify',
               'platform.owner-notify-delivery', 'platform.timer-stall-watch', 'platform.window-queue-watch')
SHA = 'a' * 64

# Normalizes the manifest subset these packages use when the Rust validator is
# unavailable. CI image jobs set CAPABILITY_TEST_VALIDATOR to the real one.
STUB_VALIDATOR = r'''#!/usr/bin/python3 -ISB
import json, sys

def scalar(text):
    text = text.strip()
    if text.startswith('[') and text.endswith(']'):
        return [scalar(item) for item in text[1:-1].split(',')] if text[1:-1].strip() else []
    if len(text) > 1 and text[0] == text[-1] == '"':
        return text[1:-1]
    return {'null': None, 'true': True, 'false': False}.get(text, int(text) if text.isdigit() else text)

value, key, item = {}, None, None
for raw in open(sys.argv[2], encoding='utf-8').read().splitlines():
    line = raw.strip()
    if not line or line.startswith('#'):
        continue
    indent = len(raw) - len(raw.lstrip())
    if indent == 0:
        key, _, rest = line.partition(':')
        value[key], item = (scalar(rest) if rest.strip() else None), None
    elif line.startswith('- '):
        item = {}
        value[key] = (value[key] if isinstance(value[key], list) else []) + [item]
        name, _, rest = line[2:].partition(':')
        item[name.strip()] = scalar(rest)
    elif item is not None and indent >= 4:
        name, _, rest = line.partition(':')
        item[name.strip()] = scalar(rest)
    else:
        value[key] = value[key] if isinstance(value[key], dict) else {}
        name, _, rest = line.partition(':')
        value[key][name.strip()] = scalar(rest)
value.setdefault('secrets', [])
print(json.dumps(value, separators=(',', ':')))
'''
SCANNER = '#!/bin/sh\n[ "$1 $2 $3" = "dir --no-banner --redact" ]\n'
MANIFEST = '''schema_version: 1
id: example.watch
kind: watcher
version: 1.2.0
lifecycle: proposed
owner:
  thread: thread:orkestr-rust
grants:
  default: deny
  chats: []
permissions: [core:read:all-timers]
state:
  path: /var/lib/orkestr/cap/example.watch
  backup: true
trigger:
  schedule: "*:0/5"
  overlap: skip
  deadline: 60s
subscribes: []
alert_route:
  default: info
  to: owner_thread
  escalate: owner_digest
health:
  probe: bin/health
  interval: 10m
  stale_after: 30m
'''
FILES = {
    'README.md': ('# Example\n', 0o644),
    'source-pins.json': (None, 0o644),
    'orkestr.yaml': (MANIFEST, 0o644),
    'bin/watch': ('#!/usr/bin/python3 -ISB\nimport sys\nfrom pathlib import Path\n'
                  'sys.path.insert(0, str(Path(__file__).resolve().parent))\nfrom helper import VALUE\n\n'
                  'if __name__ == "__main__":\n    raise SystemExit(VALUE)\n', 0o755),
    'bin/helper.py': ('VALUE = 0\ntry:\n    import yaml\nexcept ImportError:\n    yaml = None\n\n\n'
                      'def evidence():\n    from vendored.lib import READER\n    return READER\n', 0o644),
    'bin/vendored/__init__.py': ('', 0o644),
    'bin/health': ('#!/usr/bin/python3 -ISB\nimport ast\nfrom pathlib import Path\n'
                   'here = Path(__file__).resolve().parent\nast.parse((here / "watch").read_text())\n', 0o755),
    'tests/test_example.py': ('import unittest\n', 0o644),
}


def validator_file(directory):
    if real := os.environ.get('CAPABILITY_TEST_VALIDATOR'):
        return Path(real)
    path = directory / 'validator'
    path.write_text(STUB_VALIDATOR)
    path.chmod(0o755)
    return path


def scanner_file(directory):
    path = directory / 'gitleaks'
    path.write_text(SCANNER)
    path.chmod(0o755)
    return path


def head_pins(checkout, source, names, validator, scanner):
    tree = build_debs.source_tree(checkout, source)
    sequence = capabilities.release_sequence(checkout, source)
    pins = {}
    for name in names:
        manifest = f'capabilities/{name}/orkestr.yaml'
        _, evidence = capabilities.assemble(checkout, source, name, manifest, tree, validator, scanner, sequence)
        source_manifest = build_debs.from_tree(checkout, source, [manifest])[manifest][0]
        pins[name] = {'manifest': manifest, 'manifest_sha256': deb.sha(source_manifest),
                      'payload_sha256': evidence['capability_dispatch']['payload_sha256']}
    return pins


class EnrollmentTest(unittest.TestCase):
    pin = {'manifest': 'capabilities/example.watch/orkestr.yaml', 'manifest_sha256': SHA, 'payload_sha256': SHA}

    def record(self, **sources):
        return json.dumps({'format': capabilities.FORMAT, 'sources': sources}).encode()

    def test_checked_in_enrollment_is_valid(self):
        self.assertIsInstance(capabilities.enrolled('0' * 40), dict)

    def test_source_without_an_entry_has_no_capability_packages(self):
        raw = self.record(**{'b' * 40: {'example.watch': self.pin}})
        self.assertEqual(capabilities.enrollment(raw, 'c' * 40), {})
        self.assertEqual(capabilities.enrollment(raw, 'b' * 40), {'example.watch': self.pin})

    def test_pins_are_exact(self):
        for pins in ({'example.watch': {**self.pin, 'extra': 1}},
                     {'example.watch': {**self.pin, 'payload_sha256': SHA.upper()}},
                     {'example.watch': {**self.pin, 'manifest': 'capabilities/fixtures/x/orkestr.yaml'}},
                     {'example.watch': {**self.pin, 'manifest': 'packaging/x/orkestr.yaml'}},
                     {'example.watch': {**self.pin, 'manifest': 'capabilities/../x/orkestr.yaml'}},
                     {'Example': self.pin},
                     {'example.watch': self.pin, 'example.other': self.pin},
                     {}):
            with self.subTest(pins=pins), self.assertRaises(ValueError):
                capabilities.enrollment(self.record(**{'b' * 40: pins}), 'b' * 40)
        for raw in (b'{"format": "other", "sources": {}}', self.record(**{'B' * 40: {'example.watch': self.pin}})):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                capabilities.enrollment(raw, 'b' * 40)

    def test_only_integration_push_candidates_carry_capabilities(self):
        pins = {'example.watch': self.pin}
        push = {'event': 'push', 'run_branch': 'integration', 'debian': {}}
        producer.verify_enrollment_policy(push, pins)
        for policy in ({**push, 'rollback_baseline': True}, {'event': 'merge_group', 'debian': {}},
                       {'event': 'merge_group'}, {'event': 'push'}):
            producer.verify_enrollment_policy(policy, {})
            with self.subTest(policy=policy), self.assertRaisesRegex(ValueError, 'push candidate'):
                producer.verify_enrollment_policy(policy, pins)


class ReleaseVersionTest(unittest.TestCase):
    def test_release_component_is_part_of_the_patch_number(self):
        self.assertEqual(capabilities.release_version('1.0.0', 6161), '1.0.6161')
        self.assertEqual(capabilities.release_version('1.2.3', 5), '1.2.3000005')
        for version, sequence in (('1.2.0-beta.1', 5), ('1.2.0+build', 5), ('1.0.0', 0), ('1.0.0', 1_000_000)):
            with self.subTest(version=version, sequence=sequence), self.assertRaises(ValueError):
                capabilities.release_version(version, sequence)
        stamped = capabilities.stamp_release(MANIFEST.encode(), 7)
        self.assertEqual(stamped, MANIFEST.replace('version: 1.2.0', 'version: 1.2.7').encode())
        with self.assertRaises(ValueError):
            capabilities.stamp_release(MANIFEST.replace('version: 1.2.0\n', '').encode(), 7)

    def test_approved_permission_digest_matches_core(self):
        manifest = {
            'kind': 'host_tool', 'owner': {'thread': 'thread:sample-maintainer'},
            'grants': {'default': 'deny', 'chats': ['chat:fixture-b', 'chat:fixture-a']},
            'permissions': ['fs:read:fixture', 'credential:read:granted', 'core:read:fixture'],
            'secrets': ['fixture-login'],
            'operations': [{'name': 'lookup', 'permissions': ['core:read:fixture']},
                           {'name': 'fetch', 'permissions': ['fs:read:fixture', 'credential:read:granted']}],
        }
        hook = {'kind': 'hook', 'owner': {'thread': 'thread:sample-maintainer'},
                'grants': {'default': 'deny', 'chats': []}, 'permissions': ['core:read:fixture'],
                'state': {'path': '/var/lib/orkestr/cap/example.hook', 'backup': True},
                'subscribes': ['fixture.received']}
        # Core's test `approved_permission_digest_is_canonical` pins the same values.
        self.assertEqual(capabilities.approved_permissions_sha256(manifest),
                         '6398418d3ec1d5cb9163319b8128812d531ee67b27d590961e113643502a665c')
        self.assertEqual(capabilities.approved_permissions_sha256(hook),
                         '00b42c5eb72c9bad1e89bf832a526741f17266b619d3daa80fd5cfcb8ebf7887')
        base = capabilities.approved_permissions_sha256(hook)
        for change in ({'owner': {'thread': 'thread:some-other-group'}}, {'kind': 'watcher'},
                       {'subscribes': ['fixture.other']}, {'state': None},
                       {'state': {'path': '/var/lib/orkestr/cap/example.hook', 'backup': False}}):
            with self.subTest(change=change):
                self.assertNotEqual(capabilities.approved_permissions_sha256({**hook, **change}), base)


class ProducerTest(unittest.TestCase):
    def test_no_enrollment_builds_nothing(self):
        with patch.object(capabilities, 'prepare_tools') as tools:
            self.assertEqual(producer.add_capabilities(Path('.'), 'a' * 40, {}, None, Path('.')), (None, [], []))
        tools.assert_not_called()

    def test_enrolled_capability_cannot_also_come_from_the_image(self):
        with TemporaryDirectory() as temp:
            native = Path(temp)
            (native / 'packages.json').write_text(json.dumps({'packages': [{'package': 'orkestr-cap-example.watch'}]}))
            with self.assertRaisesRegex(ValueError, 'also an image package'):
                producer.add_capabilities(Path('.'), 'a' * 40, {'example.watch': EnrollmentTest.pin}, native,
                                          native, tools=(Path('v'), Path('s')))


class FixturePackageTest(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.checkout = self.root / 'checkout'
        self.checkout.mkdir()
        self.git('init', '-q')
        self.git('config', 'user.name', 'Fixture')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.validator = validator_file(self.root)
        self.scanner = scanner_file(self.root)
        self.runtime = b'READER = "read-only"\n'
        self.files = dict(FILES)

    def git(self, *args):
        return subprocess.check_output(['git', '-C', self.checkout, *args])

    def commit(self, runtime_sha=None, pinned=True):
        (self.checkout / 'compat').mkdir(exist_ok=True)
        (self.checkout / 'compat/lib.py').write_bytes(self.runtime)
        (self.checkout / 'LICENSE').write_text('Fixture license\n')
        (self.checkout / 'Cargo.toml').write_text('[workspace.package]\nversion = "2.0.0-beta.6"\n')
        directory = self.checkout / 'capabilities/example.watch'
        if directory.exists():
            subprocess.run(['rm', '-rf', directory], check=True)
        pins = {'runtime_sources': [{'source_path': 'compat/lib.py', 'path': 'bin/vendored/lib.py',
                                     'sha256': runtime_sha or deb.sha(self.runtime)}] if pinned else []}
        for name, (content, mode) in self.files.items():
            path = directory / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(pins) if name == 'source-pins.json' else content)
            path.chmod(mode)
        self.git('add', '-A')
        self.git('commit', '-qm', 'Fixture source')
        return self.git('rev-parse', 'HEAD').decode().strip()

    def produce(self, source, pins=None):
        pins = pins or head_pins(self.checkout, source, ['example.watch'], self.validator, self.scanner)
        work = self.root / 'work'
        subprocess.run(['rm', '-rf', work], check=True)
        work.mkdir()
        return capabilities.produce(self.checkout, source, pins, self.validator, self.scanner, work)

    def test_runtime_payload_is_exact_and_probed_from_the_staged_layout(self):
        _, (row,), (probe,) = self.produce(self.commit())
        stage = '/' + str(deb.STAGE / 'capabilities/example.watch') + '/'
        self.assertEqual({path.removeprefix(stage) for path in row['files']},
                         {'orkestr.yaml', 'orkestr.json', 'bin/watch', 'bin/helper.py', 'bin/health',
                          'bin/vendored/__init__.py', 'bin/vendored/lib.py', 'copyright', 'dispatch-evidence.json'})
        # The fixture source is the repository's first commit: release sequence 1.
        self.assertEqual((row['package'], row['version'], row['architecture']),
                         ('orkestr-cap-example.watch', '1.2.1-1', 'all'))
        dispatch = row['provenance']['capability_dispatch']
        self.assertEqual(row['files'][stage + 'dispatch-evidence.json']['sha256'], deb.sha(deb.json_bytes(dispatch)))
        self.assertEqual(row['files'][stage + 'bin/vendored/lib.py']['sha256'], deb.sha(self.runtime))
        self.assertEqual(probe['health_probe'], 'bin/health')
        self.assertIn('bin:watch', probe['imported'])
        self.assertIn('bin:vendored.lib', probe['imported'])

    def test_enrollment_pins_refuse_drift(self):
        source = self.commit()
        pins = head_pins(self.checkout, source, ['example.watch'], self.validator, self.scanner)
        for field, message in (('manifest_sha256', 'manifest differs'), ('payload_sha256', 'payload differs')):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, message):
                self.produce(source, {'example.watch': {**pins['example.watch'], field: SHA}})

    def test_runtime_source_must_match_its_pin(self):
        with self.assertRaisesRegex(ValueError, 'runtime source differs'):
            self.produce(self.commit(runtime_sha=SHA))

    def test_unresolved_sibling_or_runtime_import_refuses_the_package(self):
        with self.assertRaisesRegex(ValueError, r'cannot resolve imports: bin/helper.py:vendored.lib'):
            self.produce(self.commit(pinned=False))
        self.files['bin/watch'] = (FILES['bin/watch'][0].replace('from helper', 'from missing_helper'), 0o755)
        with self.assertRaisesRegex(ValueError, 'bin/watch:missing_helper'):
            self.produce(self.commit())

    def test_import_failure_in_the_staged_layout_refuses_the_package(self):
        self.files['bin/helper.py'] = ('raise RuntimeError("module needs a missing runtime file")\n', 0o644)
        with self.assertRaisesRegex(ValueError, 'import probe failed in bin'):
            self.produce(self.commit())

    def test_failed_or_writing_health_probe_refuses_the_package(self):
        for body in ('raise SystemExit(1)\n', '(here / "probe-output").write_text("written")\n'):
            self.files['bin/health'] = (FILES['bin/health'][0] + body, 0o755)
            with self.subTest(body=body), self.assertRaisesRegex(ValueError, 'health probe failed'):
                self.produce(self.commit())

    def test_repeat_build_drift_refuses_the_packages(self):
        source = self.commit()
        original = capabilities.build
        calls = []

        def drifting(*args):
            rows = original(*args)
            calls.append(rows)
            if len(calls) == 2:
                rows[0]['sha256'] = SHA
            return rows

        with patch.object(capabilities, 'build', drifting), self.assertRaisesRegex(ValueError, 'repeat build drift'):
            self.produce(source)

    def test_consecutive_releases_get_strictly_higher_versions(self):
        first = self.commit()
        self.runtime = b'READER = "read-only, next release"\n'
        second = self.commit()
        rows = []
        for source in (first, second):
            _, (row,), _ = self.produce(source)
            rows.append(row)
        versions = [row['provenance']['capability_version'] for row in rows]
        self.assertEqual(versions, ['1.2.1', '1.2.2'])
        self.assertLess(*(tuple(int(part) for part in version.split('.')) for version in versions))
        result = subprocess.run(['dpkg', '--compare-versions', rows[1]['version'], 'gt', rows[0]['version']])
        self.assertEqual(result.returncode, 0)
        pins = [head_pins(self.checkout, source, ['example.watch'], self.validator, self.scanner)['example.watch']
                for source in (first, second)]
        # The source manifest keeps its reviewed bytes; each release payload differs.
        self.assertEqual(pins[0]['manifest_sha256'], pins[1]['manifest_sha256'])
        self.assertNotEqual(pins[0]['payload_sha256'], pins[1]['payload_sha256'])
        stage = '/' + str(deb.STAGE / 'capabilities/example.watch') + '/'
        packaged = MANIFEST.replace('version: 1.2.0', 'version: 1.2.2').encode()
        self.assertEqual(rows[1]['files'][stage + 'orkestr.yaml']['sha256'], deb.sha(packaged))

    def test_release_versions_refuse_a_shallow_checkout(self):
        self.commit()
        self.runtime = b'READER = "second"\n'
        self.commit()
        capabilities.require_full_history(self.checkout)
        shallow = self.root / 'shallow'
        subprocess.run(['git', 'clone', '-q', '--depth', '1', self.checkout.as_uri(), shallow], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        with self.assertRaisesRegex(ValueError, 'full source history'):
            capabilities.require_full_history(shallow)

    def test_staged_dispatch_evidence_must_match_the_catalog(self):
        built, (row,), _ = self.produce(self.commit())
        row['provenance']['capability_dispatch'] = {**row['provenance']['capability_dispatch'], 'payload_sha256': SHA}
        scratch = self.root / 'tampered'
        scratch.mkdir()
        with self.assertRaisesRegex(ValueError, 'staged dispatch evidence differs'):
            capabilities.probe_staged(built / row['filename'], row, scratch)


class HardSwitchPackagesTest(unittest.TestCase):
    """Build and probe every hard-switch capability package from this checkout's exact HEAD."""

    @classmethod
    def setUpClass(cls):
        temporary = TemporaryDirectory()
        cls.addClassCleanup(temporary.cleanup)
        root = Path(temporary.name)
        try:
            cls.source = subprocess.check_output(['git', '-C', ROOT, 'rev-parse', 'HEAD'],
                                                 stderr=subprocess.DEVNULL).decode().strip()
        except (OSError, subprocess.CalledProcessError):
            raise unittest.SkipTest('requires the Product Git checkout') from None
        validator, scanner = validator_file(root), scanner_file(root)
        cls.pins = head_pins(ROOT, cls.source, HARD_SWITCH, validator, scanner)
        (root / 'work').mkdir()
        cls.built, cls.rows, cls.probes = capabilities.produce(ROOT, cls.source, cls.pins, validator, scanner,
                                                               root / 'work')

    def test_every_package_is_built_from_the_landed_tree(self):
        self.assertEqual([row['package'] for row in self.rows],
                         sorted(capabilities.package_name(name) for name in HARD_SWITCH))
        for row in self.rows:
            provenance = row['provenance']
            name = provenance['capability_id']
            manifest = (ROOT / 'capabilities' / name / 'orkestr.yaml').read_bytes()
            version = build_debs.deb_version(provenance['capability_version']) + '-1'
            stage = '/' + str(deb.STAGE / 'capabilities' / name) + '/'
            with self.subTest(package=row['package']):
                self.assertEqual((row['version'], row['architecture']), (version, 'all'))
                self.assertEqual((provenance['source_commit'], provenance['repository'], provenance['apt_origin']),
                                 (self.source, build_debs.REPOSITORY, build_debs.ORIGIN))
                sequence = capabilities.release_sequence(ROOT, self.source)
                self.assertEqual(provenance['capability_manifest_sha256'],
                                 deb.sha(capabilities.stamp_release(manifest, sequence)))
                self.assertEqual(provenance['capability_dispatch']['payload_sha256'], self.pins[name]['payload_sha256'])
                self.assertEqual(row['files'][stage + 'dispatch-evidence.json']['sha256'],
                                 deb.sha(deb.json_bytes(provenance['capability_dispatch'])))
                self.assertEqual(row['compatibility_paths'], {'capability_manifest': stage + 'orkestr.yaml'})

    def test_every_package_passes_the_staged_import_and_health_probe(self):
        probes = {probe['package']: probe for probe in self.probes}
        self.assertEqual(probes.keys(), {row['package'] for row in self.rows})
        for package, probe in probes.items():
            with self.subTest(package=package):
                self.assertEqual(probe['health_probe'], 'bin/health')
                self.assertIn('bin:watch' if not package.endswith('owner-notify') else 'bin:notice-ingress',
                              probe['imported'])
        for package in ('orkestr-cap-platform.delivery-slo', 'orkestr-cap-platform.latency-report'):
            self.assertIn('bin:delivery_input', probes[package]['imported'])
            self.assertNotIn('bin:v1_runtime.read_receipt_proofs', probes[package]['imported'])


if __name__ == '__main__':
    unittest.main()
