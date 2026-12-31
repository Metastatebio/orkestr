"""Exercise the integration hygiene scanner on committed synthetic trees."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCANNER = ROOT / 'checks/ci/ci_hygiene.py'
MODULE_SIZE = ROOT / 'checks/ci/ci_rust_module_size.py'


class RepositoryHygieneTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repo = Path(scratch.name)
        self.git('init', '--quiet')
        self.git('config', 'user.name', 'Fixture author')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.write('checks/ci/ci_hygiene.py', SCANNER.read_text())
        self.write('checks/ci/hygiene/placement.json', (ROOT / 'checks/ci/hygiene/placement.json').read_text())
        self.write('checks/ci/hygiene/allowlist.json', '[]')
        self.write('checks/ci/hygiene/lint-baseline.json', '{"clippy":0,"rustfmt":0}')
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
            'generated': ('packaging/dist/output.txt', 'generated'),
            'backup': ('docs/report.md.bak', 'backup'),
            'retired-path': ('tools/helper.txt', 'retired'),
            'rust-placement': ('docs/worker.rs', 'fn example() {}'),
            'python-placement': ('docs/worker.py', 'pass'),
            'web-placement': ('docs/worker.mjs', 'export {};'),
            'sqlite-open': ('packaging/main.py', 'sqlite3.connect("fixture.sqlite")'),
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

    def test_existing_exception_follows_a_renamed_file(self):
        self.write('docs/report.md.bak', 'backup')
        self.write('checks/ci/hygiene/allowlist.json', json.dumps([['backup', 'docs/report.md.bak']]))
        self.base = self.commit()
        (self.repo / 'archive').mkdir()
        self.git('mv', 'docs/report.md.bak', 'archive/report.md.bak')
        self.write('checks/ci/hygiene/allowlist.json', json.dumps([['backup', 'archive/report.md.bak']]))
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_copied_file_does_not_inherit_an_exception(self):
        self.write('docs/report.md.bak', 'backup')
        self.write('checks/ci/hygiene/allowlist.json', json.dumps([['backup', 'docs/report.md.bak']]))
        self.base = self.commit()
        self.write('archive/report.md.bak', 'backup')
        self.write('checks/ci/hygiene/allowlist.json', json.dumps(
            [['backup', 'archive/report.md.bak'], ['backup', 'docs/report.md.bak']]))
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn("allowlist grew: backup 'archive/report.md.bak'", result.stderr)

    def test_candidate_cannot_allowlist_a_new_violation(self):
        path = 'docs/report.md.bak'
        self.write(path, 'backup')
        self.write('checks/ci/hygiene/allowlist.json', json.dumps([['backup', path]]))
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn(f'allowlist grew: backup {path!r}', result.stderr)

    def test_valid_date_lookalike_and_isolated_sqlite_fixture_pass(self):
        self.write('docs/20260230-not-a-date.md', 'documentation')
        self.write('checks/tests/test_fixture.py', 'sqlite3.connect(":memory:")')
        self.write('crates/store-sqlite/src/synthetic.rs', 'Connection::open("fixture.sqlite");')
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 0, result.stderr)



class RustModuleSizeTests(unittest.TestCase):
    """The directory limit follows a whole-directory move, never a split or a partial move."""

    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repo = Path(scratch.name)
        self.git('init', '--quiet')
        self.git('config', 'user.name', 'Fixture author')
        self.git('config', 'user.email', 'fixture@example.invalid')
        self.write('checks/ci/ci_rust_module_size.py', MODULE_SIZE.read_text())
        for index in range(27):
            self.write(f'crates/big/src/item_{index}.rs', f'pub fn item_{index}() {{}}\n')
        self.allow({'crates/big/src': 27})
        self.base = self.commit()

    def git(self, *args):
        return subprocess.check_output(['git', *args], cwd=self.repo, text=True).strip()

    def write(self, name, contents):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(contents)

    def allow(self, counts):
        self.write('checks/ci/rust-module-sizes.json', json.dumps(counts, indent=2) + '\n')

    def commit(self):
        self.git('add', '--all')
        self.git('commit', '--quiet', '--no-gpg-sign', '--message', 'Synthetic tree')
        return self.git('rev-parse', 'HEAD')

    def check_tree(self, head):
        return subprocess.run(
            [sys.executable, '-I', '-S', '-B', str(MODULE_SIZE), self.base, head],
            cwd=self.repo, capture_output=True, text=True,
        )

    def test_whole_directory_move_keeps_its_allowance(self):
        self.git('mv', 'crates', 'core')
        self.allow({'core/big/src': 27})
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_moved_directory_cannot_grow(self):
        self.git('mv', 'crates', 'core')
        self.write('core/big/src/extra.rs', 'pub fn extra() {}\n')
        self.allow({'core/big/src': 28})
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn('core/big/src: 28 Rust sources, maximum 27', result.stderr)

    def test_old_path_returns_to_the_limit_after_a_move(self):
        self.git('mv', 'crates', 'core')
        for index in range(27):
            self.write(f'crates/big/src/fresh_{index}.rs', f'pub fn fresh_{index}() {{}}\n')
        self.allow({'core/big/src': 27, 'crates/big/src': 27})
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn('crates/big/src: 27 Rust sources, maximum 25', result.stderr)

    def test_partial_move_gets_no_allowance(self):
        self.write('crates/big/src/item_27.rs', 'pub fn item_27() {}\n')
        self.allow({'crates/big/src': 28})
        self.base = self.commit()
        (self.repo / 'core/big/src').mkdir(parents=True)
        for index in range(26):
            self.git('mv', f'crates/big/src/item_{index}.rs', f'core/big/src/item_{index}.rs')
        self.allow({'core/big/src': 26})
        result = self.check_tree(self.commit())
        self.assertEqual(result.returncode, 1)
        self.assertIn('core/big/src: 26 Rust sources, maximum 25', result.stderr)


if __name__ == '__main__':
    unittest.main()
