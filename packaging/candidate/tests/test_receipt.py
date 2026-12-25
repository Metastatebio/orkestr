"""Real local Git provenance and synthetic artifacts; no build or executable run."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import receipt


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix='v2-beta-receipt-')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.checkout = self.root / 'source'
        self.checkout.mkdir()
        migrations = self.checkout / 'crates/store-sqlite/migrations'
        migrations.mkdir(parents=True)
        self.migration_hashes = {}
        for version in (1, 129, 131, 132, 133, 134, 135):
            name = f'{version:04}_fixture.sql'
            sql = f'CREATE TABLE fixture_{version} (id INTEGER);\n'.encode()
            (migrations / name).write_bytes(sql)
            self.migration_hashes[name] = hashlib.sha256(sql).hexdigest()
        (self.checkout / 'rust-toolchain.toml').write_text('[toolchain]\nchannel = "stable"\n')
        environment = {'PATH': os.defpath, 'HOME': str(self.root),
                       'GIT_CONFIG_NOSYSTEM': '1', 'GIT_CONFIG_GLOBAL': '/dev/null'}

        def git(*arguments):
            return subprocess.run(['git', '-C', str(self.checkout), *arguments],
                                  env=environment, capture_output=True, text=True,
                                  check=True, timeout=5).stdout.strip()

        git('init', '--quiet', '--template=')
        git('add', '.')
        git('-c', 'user.name=Synthetic Fixture', '-c', 'user.email=fixture@example.invalid',
            '-c', 'commit.gpgsign=false', 'commit', '--quiet', '-m', 'Synthetic source')
        self.source = git('rev-parse', 'HEAD')
        self.binary = self.root / 'server'
        self.binary.write_bytes(b'\x7fELF\x02\x01' + b'\0' * 12 + b'\x3e\0never executed')
        self.binary.chmod(0o755)
        self.ui = self.root / 'web'
        self.ui.mkdir()
        (self.ui / 'index.html').write_text('Synthetic packaging fixture')
        (self.ui / 'app.wasm').write_bytes(b'Synthetic WASM; never loaded')

    def seal(self, version='2.0.0-beta.1'):
        return receipt.seal(self.checkout, self.binary, self.ui, self.source,
                            version, 'release', [], '2.34', execution_controls=True)

    def verify(self, value):
        return receipt.verify(value, self.binary, self.ui)

    def test_beta_and_existing_rc_versions_seal_without_relabeling(self):
        for version in ('2.0.0-beta.1', '2.0.0-beta.2', '2.0.0-beta.3', '2.0.0-beta.4', '2.0.0-beta.5', '2.0.0-beta.6', '2.0.0-rc.1', '2.0.0-rc.42'):
            with self.subTest(version=version):
                value = self.seal(version)
                self.assertEqual(receipt.verify(value, self.binary, self.ui)['version'], version)
                self.assertEqual(value['source_commit'], self.source)
                self.assertEqual(value['web']['server_candidate'], self.source)
                self.assertEqual(value['web']['features'], ['web', 'execution-controls'])
                self.assertEqual(value['server']['features'], [])

    def test_receipt_target_follows_the_server_elf_machine(self):
        self.assertEqual(self.seal()['target'], 'linux-x86_64')
        self.binary.write_bytes(b'\x7fELF\x02\x01' + b'\0' * 12 + b'\xb7\0never executed')
        value = self.seal()
        self.assertEqual(value['target'], 'linux-aarch64')
        self.assertEqual(receipt.verify(value, self.binary, self.ui)['target'], 'linux-aarch64')
        self.binary.write_bytes(b'\x7fELF\x02\x01' + b'\0' * 12 + b'\x28\0never executed')
        with self.assertRaises(Exception):
            self.seal()
        value['target'] = 'linux-armv7'
        with self.assertRaises(Exception):
            receipt.verify(value, self.binary, self.ui)

    def test_only_explicit_betas_and_existing_positive_rc_numbers_are_supported(self):
        for version in ('2.0.0-beta.0', '2.0.0-beta.7', '2.0.0-beta.01', '2.0.0-beta',
                        '2.0.0-rc.0', '2.0.0-rc.01', '2.0.0', '2.0.1-beta.1',
                        'v2.0.0-beta.1', '2.0.0-beta.1+build', '2.0.0-rc.1+build',
                        '2.0.0-beta.1\n', '', None, 1, True):
            with self.subTest(version=version):
                with self.assertRaisesRegex(RuntimeError, 'version required'):
                    self.seal(version)

    def test_receipt_records_files_and_migrations_without_local_paths(self):
        value = self.seal()
        self.assertEqual(value['schema']['migrations'], self.migration_hashes)
        self.assertEqual(list(value['schema']['migrations']), list(self.migration_hashes))
        self.assertEqual({name: row['bytes'] for name, row in value['web']['files'].items()},
                         {path.name: path.stat().st_size for path in self.ui.iterdir()})
        self.assertNotIn(str(self.root), json.dumps(value))

    def test_wrong_byte_counts_are_refused_with_unchanged_files(self):
        for part, error in (('server', 'server identity'), ('web', 'web identity')):
            with self.subTest(part=part):
                value = self.seal()
                row = value['server'] if part == 'server' else value['web']['files']['index.html']
                row['bytes'] += 1
                value['web']['inventory_sha256'] = receipt.digest(value['web']['files'])
                with self.assertRaisesRegex(RuntimeError, error):
                    self.verify(value)

    def test_web_symlink_is_refused(self):
        (self.ui / 'alias').symlink_to(self.ui / 'index.html')
        with self.assertRaisesRegex(RuntimeError, 'symlinks'):
            self.seal()

    def test_execution_controls_are_opt_in(self):
        value = receipt.seal(self.checkout, self.binary, self.ui, self.source,
                             '2.0.0-beta.1', 'release', [], '2.34')
        self.assertEqual(value['web']['features'], ['web'])
        self.assertNotIn('server_candidate', value['web'])
        self.verify(value)

    def test_unsupported_receipt_relabel_is_refused(self):
        value = self.seal('2.0.0-rc.1')
        for version in ('2.0.0-beta.7', '2.0.0', None):
            with self.subTest(version=version):
                value['version'] = version
                with self.assertRaisesRegex(RuntimeError, 'version required'):
                    self.verify(value)

    def test_beta_preserves_clean_and_exact_source_requirements(self):
        with self.assertRaisesRegex(RuntimeError, 'exact source'):
            receipt.seal(self.checkout, self.binary, self.ui, 'f' * 40,
                         '2.0.0-beta.1', 'release', [], '2.34')
        (self.checkout / 'untracked.rs').write_text('new source')
        with self.assertRaisesRegex(RuntimeError, 'clean tracked'):
            self.seal()
        (self.checkout / 'untracked.rs').unlink()
        (self.checkout / 'rust-toolchain.toml').write_text('changed source')
        with self.assertRaisesRegex(RuntimeError, 'clean tracked'):
            self.seal()

    def test_server_and_web_hashes_are_checked(self):
        for path, error in ((self.binary, 'server identity'), (self.ui / 'app.wasm', 'web identity')):
            with self.subTest(artifact=path.name):
                value = self.seal()
                original = path.read_bytes()
                path.write_bytes(b'tampered')
                with self.assertRaisesRegex(RuntimeError, error):
                    self.verify(value)
                path.write_bytes(original)

    def test_beta_controls_cannot_bind_a_different_server_revision(self):
        value = self.seal()
        value['web']['server_candidate'] = 'f' * 40
        with self.assertRaisesRegex(RuntimeError, 'binding mismatch'):
            self.verify(value)


if __name__ == '__main__':
    unittest.main()
