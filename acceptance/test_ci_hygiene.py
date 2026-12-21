"""Exercise the integration hygiene scanner on committed synthetic trees."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCANNER = ROOT / 'tools/ci_hygiene.py'


class RepositoryHygieneTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repo = Path(scratch.name)
        self.git('init', '--quiet')
        self.git('config', 'user.name', 'Fixture author')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.write('tools/ci_hygiene.py', SCANNER.read_text())
        self.write('ci/hygiene/placement.json', (ROOT / 'ci/hygiene/placement.json').read_text())
        self.write('ci/hygiene/allowlist.json', '[]')
        self.write('ci/hygiene/lint-baseline.json', '{"clippy":0,"rustfmt":0}')
        self.base = self.commit()

    def git(self, *args):
        return subprocess.check_output(['git', *args], cwd=self.repo, text=True).strip()

    def write(self, name, contents):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents)

    def commit(self):
        self.git('add', '--all')
        self.git('commit', '--quiet', '--no-gpg-sign', '--message', 'Synthetic tree')
        return self.git('rev-parse', 'HEAD')

    def check_tree(self, head):
        return subprocess.run(
            [sys.executable, '-I', '-S', '-B', str(SCANNER), self.base, head],
            cwd=self.repo, capture_output=True, text=True,
        )

    def test_each_policy_rejects_a_tracked_violation(self):
        fixtures = {
            'dated-path': ('docs/20261217/notes.md', 'dated'),
            'generated': ('tools/dist/output.txt', 'generated'),
            'backup': ('docs/report.md.bak', 'backup'),
            'retired-path': ('charts/Chart.yaml', 'retired'),
            'rust-placement': ('docs/worker.rs', 'fn example() {}'),
            'python-placement': ('docs/worker.py', 'pass'),
            'web-placement': ('docs/worker.mjs', 'export {};'),
            'sqlite-open': ('tools/main.py', 'sqlite3.connect("fixture.sqlite")'),
        }
        for rule, (path, content) in fixtures.items():
            with self.subTest(rule=rule):
                self.git('reset', '--hard', self.base)
                self.write(path, content)
                result = self.check_tree(self.commit())
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn(f'hygiene violation: {rule} {path!r} (1)', result.stderr)

    def test_renamed_destination_is_checked(self):
        self.write('docs/design.md', 'synthetic design')
        self.base = self.commit()
        self.git('mv', 'docs/design.md', 'docs/design.md.orig')
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn("hygiene violation: backup 'docs/design.md.orig'", result.stderr)

    def test_candidate_cannot_allowlist_a_new_violation(self):
        path = 'docs/report.md.bak'
        self.write(path, 'backup')
        self.write('ci/hygiene/allowlist.json', json.dumps([['backup', path]]))
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn(f'allowlist grew: backup {path!r}', result.stderr)

    def test_valid_date_lookalike_and_isolated_sqlite_fixture_pass(self):
        self.write('docs/20260230-not-a-date.md', 'documentation')
        self.write('tests/test_fixture.py', 'sqlite3.connect(":memory:")')
        self.write('crates/store-sqlite/src/synthetic.rs', 'Connection::open("fixture.sqlite");')
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == '__main__':
    unittest.main()
