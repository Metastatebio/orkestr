"""Package boundaries shared by CI and the release lock importer."""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build_debs
import deb


class DebianPackageTest(unittest.TestCase):
    def test_inventory_must_come_from_every_reviewed_manifest(self):
        source = '1' * 40
        base = 'capabilities/example.health/'
        manifest = base + 'orkestr.yaml'
        fixture = 'capabilities/fixtures/example/orkestr.yaml'
        tracked = {manifest, base + 'SKILL.md', base + 'tests/sample.yaml', fixture}
        with TemporaryDirectory() as work:
            plan = Path(work) / 'plan.json'
            with self.assertRaisesRegex(deb.Rejected, 'require a reviewed packaging plan'):
                build_debs.capability_plan(tracked, source, None)
            self.assertEqual(build_debs.capability_plan({fixture}, source, None), [])
            row = {'manifest': manifest, 'manifest_sha256': '2' * 64, 'review_sha256': '3' * 64,
                   'id': 'example.health_probe', 'version': '2.0.0-beta.1', 'files': ['orkestr.yaml', 'SKILL.md']}
            value = {'format': 'orkestr-capability-debs-v1', 'source_commit': source, 'capabilities': [row]}
            plan.write_bytes(deb.json_bytes(value))
            self.assertEqual(build_debs.capability_plan(tracked, source, plan), [row])
            row['files'].append('tests/sample.yaml')
            plan.write_bytes(deb.json_bytes(value))
            with self.assertRaisesRegex(deb.Rejected, 'reviewed tracked runtime files'):
                build_debs.capability_plan(tracked, source, plan)

    def test_stage_rejects_selectors_private_files_and_overlapping_ownership(self):
        for path in ('../etc/test', '/usr/bin/tool', 'current/server', 'runtime/state.sqlite3', 'keys/tls.pem'):
            with self.subTest(path=path), self.assertRaises(deb.Rejected):
                deb.relative_path(path)
        owners = {}
        deb.check_ownership(owners, str(deb.STAGE / 'core/server'), 'orkestr-core')
        for path in ('core/server', 'core', 'core/server/bin'):
            with self.subTest(path=path), self.assertRaisesRegex(deb.Rejected, 'ownership conflict'):
                deb.check_ownership(owners, str(deb.STAGE / path), 'orkestr-broker')


if __name__ == '__main__':
    unittest.main()
