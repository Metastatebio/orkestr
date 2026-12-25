"""W1-06: provenance, privacy and entry-point checks for the capabilities moved from the host.

Run from the repository root: python3 -I -S -B -m unittest discover -s capabilities/tests -v
"""
import ast
import hashlib
import json
import os
import re
import stat
import unittest

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), '..'))
# SHA-256 of lower-case words that must never appear in public payloads (customer, owner and account names).
PRIVATE_WORD_HASHES = {
    '0c8523c2a8ed5b26f1fbaf1175a5bdb046bc72d8a9005938413e2e5aa0b24260', '2491d801b6388c00fb29484bf4dd28cc71930fb224c0c707e2292d64b219d3a4',
    '6ba679c10ee580effe18c74a89eb6429bd42acf38784ad06a957edc68e7f595d', '6f33d89f3ead0654d7091a6aa710f5a0e7d348bc3c4a7e7915691a5f7e6bb1ce',
    '75124d16d392e92ec80a246d7115d5c8f22a657d67e354ac3a0b4a274d9cc1eb', '7ce63732ea523be7b3af106f93cd9df32d573828e54d69ea3a9075431bc881ae',
    '7fa97700e8682d34f53704e6301ec1e7fe51a23f91b7fbf15bb3188fb5553f67', '8c9b3371a4cae382bad1d752000902f871f8f78b1a2b62e4fe3ac47f40a2b742',
    '96683f496ebe1872887db744b7ffa081b05424805fa763c20e665ac40996ad94', '987c1f00a348db0fbb8cb5a040dbc138cf4f8315d65ad09d6729a83803f150c8',
    'c28c4523001dfb9191aff5354dc8e02b0a23a58be17e98aad089c7e621a07fe4', 'e01b9a9c443a348e82c41a557d9eaf739ae19f68bf4c6f0eccb31d974add8561',
    'e9a1bccc373da3df8ac38be5bb3b7ee651b41e09aff050e6b770dc5c2f9c1567',
}
UUID = re.compile(r'\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b')
# A random namespace constant that defines peer-note ids; not an identifier of any chat or person.
UUID_ALLOWED = {'6f1f4c1e-7c55-4d0e-9a51-2b2f3f0c9e11'}
EMAIL = re.compile(r'[A-Za-z0-9._%+-]+@(?!example\.|github\.com|[0-9]+\.service)[A-Za-z0-9-]+\.[A-Za-z]{2,}')
WORD = re.compile(r'[a-z0-9äöüß]+')
PLACEHOLDER = re.compile(r'@@[A-Z0-9_]+@@')


def sha(data):
    return hashlib.sha256(data).hexdigest()


def rows():
    out = []
    for name in sorted(os.listdir(ROOT)):
        prov = os.path.join(ROOT, name, 'PROVENANCE.json')
        if os.path.isfile(prov):
            with open(prov, encoding='utf-8') as handle:
                out.append((name, json.load(handle)))
    return out


def walk(base):
    for dirpath, _, files in os.walk(base):
        for name in files:
            yield os.path.join(dirpath, name)


class MovedRows(unittest.TestCase):
    def test_moved_rows_present_with_source_identity(self):
        found = rows()
        self.assertEqual(len(found), 6)
        self.assertEqual(len({prov['row'] for _, prov in found}), 6)
        for name, prov in found:
            self.assertEqual(prov['capability'], name)
            self.assertRegex(prov['source_commit'], r'^[0-9a-f]{40}$')
            self.assertRegex(prov['source_tree'], r'^[0-9a-f]{40}$')
            self.assertEqual(prov['source_repo'], 'Metastatebio/orkestr-personal')
            self.assertIn(prov['review_tier'], {'T1', 'T2'})
            self.assertTrue(prov['permission_diff']['declared'])
            self.assertTrue(prov['entry_points'])
            self.assertTrue(prov['files'])

    def test_payload_hashes_and_modes_match_provenance(self):
        for name, prov in rows():
            listed = set()
            for item in prov['files']:
                path = os.path.join(ROOT, name, item['path'])
                listed.add(item['path'])
                with open(path, 'rb') as handle:
                    self.assertEqual(sha(handle.read()), item['payload_sha256'], path)
                executable = bool(os.stat(path).st_mode & stat.S_IXUSR)
                self.assertEqual(executable, item['git_mode'] == '100755', path)
                with open(path, encoding='utf-8') as handle:
                    found = set(PLACEHOLDER.findall(handle.read()))
                if item['class'] == 'byte_identical':
                    self.assertEqual(item['payload_sha256'], item['source_sha256'])
                    self.assertFalse(found, path)
                else:
                    self.assertTrue(item['placeholders'], path)
            shipped = {os.path.relpath(p, os.path.join(ROOT, name)) for p in walk(os.path.join(ROOT, name, 'src'))}
            self.assertEqual(shipped, listed, name)

    def test_python_payloads_parse_and_probes_are_executable(self):
        for name, _ in rows():
            probe = os.path.join(ROOT, name, 'bin', 'health')
            self.assertTrue(os.stat(probe).st_mode & stat.S_IXUSR)
            for path in walk(os.path.join(ROOT, name, 'src')):
                with open(path, encoding='utf-8') as handle:
                    text = handle.read()
                first = text.split('\n', 1)[0]
                if path.endswith('.py') or ('python' in first and first.startswith('#!')):
                    ast.parse(text, path)

    def test_no_private_words_accounts_or_real_ids_in_public_files(self):
        for name, _ in rows():
            for path in walk(os.path.join(ROOT, name)):
                with open(path, encoding='utf-8') as handle:
                    text = handle.read()
                for word in set(WORD.findall(text.lower())):
                    self.assertNotIn(sha(word.encode()), PRIVATE_WORD_HASHES, path)
                self.assertEqual(EMAIL.findall(text), [], path)
                for uuid in UUID.findall(text):
                    distinct = len(set(uuid.replace('-', '')))
                    self.assertTrue(distinct <= 6 or uuid in UUID_ALLOWED, '%s: %s' % (path, uuid[:8]))

    def test_manifest_permissions_match_reviewed_provenance(self):
        for name, prov in rows():
            with open(os.path.join(ROOT, name, 'orkestr.yaml'), encoding='utf-8') as handle:
                line = next(l for l in handle if l.startswith('permissions:'))
            declared = [p.strip() for p in line.split('[', 1)[1].rstrip('\n').rstrip(']').split(',')]
            self.assertEqual(sorted(declared), sorted(prov['permission_diff']['declared']), name)
            self.assertIn('chats: []', open(os.path.join(ROOT, name, 'orkestr.yaml'), encoding='utf-8').read())

    def test_host_kept_entries_are_counted_not_named(self):
        for name, prov in rows():
            for kept in prov['host_kept']:
                self.assertEqual(set(kept), {'rule', 'reason', 'files', 'listing_sha256'}, name)
                self.assertGreater(kept['files'], 0)


if __name__ == '__main__':
    unittest.main()
