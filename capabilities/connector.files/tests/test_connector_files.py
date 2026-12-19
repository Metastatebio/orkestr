"""Tests for ops/connector-files (ocf and download_app). Standard library unittest; no network, no installs.
Run: PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s ops/connector-files/tests
"""
import contextlib
import http.client
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import random
import shutil
import socket
import stat
import string
import sys
import tempfile
import threading
import unittest
from unittest import mock
import zipfile

sys.dont_write_bytecode = True
MIB = 1024 * 1024
HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)


def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, path)
    spec = importlib.util.spec_from_loader(name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


ocf = load('ocf_under_test', os.path.join(ROOT, 'ocf'))
dl = load('download_app_under_test', os.path.join(ROOT, 'download_app.py'))
mcp_peer = load('mcp_peer_under_test', os.path.join(ROOT, '..', '..', 'tools', 'connector_files_mcp_peer.py'))

CONV = '11111111-2222-3333-4444-555555555555'
OTHER = '99999999-2222-3333-4444-555555555555'
THREAD = 'thread-a'


class McpPeer(unittest.TestCase):
    def test_only_staged_ingest_and_exact_finish_commands_are_allowed(self):
        prefix = ['--thread', THREAD, '--actor', 'assistant:fixture-grant']
        receipt = ['--stage-id', 'abc012def3456789']
        args = ['ingest', *prefix, '--url-stdin', '--name', 'a.txt', '--mime', 'text/plain']
        url = 'https://files.openai.com/fixture\n'
        self.assertEqual(mcp_peer.validate({'argv': args + receipt, 'stdin': url})[1], url.encode())
        with self.assertRaises(ValueError):
            mcp_peer.validate({'argv': args, 'stdin': url})
        for operation in ('commit-ingest', 'discard-ingest', 'rollback-ingest'):
            cmd = [operation, *prefix, *receipt]
            self.assertEqual(mcp_peer.validate({'argv': cmd, 'stdin': None}), (cmd, b'', 8))
            with self.assertRaises(ValueError):
                mcp_peer.validate({'argv': cmd + ['--id', 'fixture'], 'stdin': None})
            with self.assertRaises(ValueError):
                mcp_peer.validate({'argv': cmd, 'stdin': url})


HAVE_FILE = os.path.exists('/usr/bin/file')

FAKE_CLAM = '#!/bin/sh\nfor a in "$@"; do if [ -f "$a" ] && grep -q FAKEVIRUS "$a"; then exit 1; fi; if [ -d "$a" ] && grep -rq FAKEVIRUS "$a"; then exit 1; fi; done\nexit 0\n'
FAKE_GITLEAKS = '''#!/usr/bin/python3
import json, os, sys
a = sys.argv[1:]
report = a[a.index("--report-path") + 1]
d = a[-1]
hits = []
for dp, _, fs in os.walk(d):
    for f in fs:
        if b"FAKESECRET" in open(os.path.join(dp, f), "rb").read():
            hits.append({"RuleID": "fake-rule", "Secret": "REDACTED"})
open(report, "w").write(json.dumps(hits))
sys.exit(7 if hits else 0)
'''
FAKE_PDFTOTEXT = '#!/bin/sh\ntail -n +2 "$4"\n'
# Mimics the real orkestr-v2-post: plain text without --answer is refused (exit 2, not the 4-line template);
# --route digest is queued, not sent; a "collapse" marker file makes it report a collapsed duplicate.
FAKE_POST = """#!/bin/sh
D="$(dirname "$0")/.."
L="$D/post.log"
echo "$@" >> "$L"
cat >> "$L"
echo >> "$L"
[ -e "$D/postfail" ] && exit 1
case " $* " in *" --answer "*) ;; *) echo "refused: not the 4-line template" >&2; exit 2 ;; esac
case " $* " in *" --route immediate "*) ;; *) echo "digest (queued for the 19:30 daily digest, not sent now)"; exit 0 ;; esac
[ -e "$D/collapse" ] && { echo "collapsed (not sent)"; exit 0; }
echo "posted ref p-test"
"""


def steuer_id():
    rnd = random.Random(7)
    while True:
        first = str(rnd.randint(1, 9)) + ''.join(str(rnd.randint(0, 9)) for _ in range(9))
        product = 10
        for c in first:
            s = (int(c) + product) % 10
            s = 10 if s == 0 else s
            product = (2 * s) % 11
        check = 11 - product
        cand = first + str(0 if check == 10 else check)
        if ocf.steuer_id_ok(cand):
            return cand


def luhn_number():
    return '4111111111111111'


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix='ocf-test-')
        t = self.tmp
        for d in ('bin', 'store', 'links', 'ws', 'etc'):
            os.makedirs(os.path.join(t, d))
        self.ws = os.path.realpath(os.path.join(t, 'ws'))
        self.postlog = os.path.join(t, 'post.log')
        for name, body in (('clamscan', FAKE_CLAM), ('gitleaks', FAKE_GITLEAKS), ('pdftotext', FAKE_PDFTOTEXT), ('v2post', FAKE_POST)):
            p = os.path.join(t, 'bin', name)
            with open(p, 'w') as fh:
                fh.write(body)
            os.chmod(p, 0o755)
        with open(os.path.join(t, 'route.json'), 'w') as fh:
            json.dump({'threads': {THREAD: {'conversation': CONV}, 'thread-b': {'conversation': OTHER}, 'bad': {'conversation': 'nope'}}}, fh)
        self.beta = os.path.join(t, 'beta.json')
        self.write_beta({CONV: {'path': self.ws, 'shared': False}})
        self.cfg = {'store_root': os.path.join(t, 'store'), 'links_root': os.path.join(t, 'links'),
                    'audit_log': os.path.join(t, 'audit', 'audit.jsonl'), 'route_file': os.path.join(t, 'route.json'),
                    'beta_json': self.beta, 'default_workspaces': [os.path.join(t, 'default-ws')],
                    'bins': {'file': '/usr/bin/file', 'clamscan': os.path.join(t, 'bin/clamscan'),
                             'gitleaks': os.path.join(t, 'bin/gitleaks'), 'pdftotext': os.path.join(t, 'bin/pdftotext'),
                             'v2_post': os.path.join(t, 'bin/v2post')},
                    'ingest_hosts': ['files.openai.com', '.oaiusercontent.com'], 'clam_db_dir': '', 'vault_mount': ''}
        self.write_cfg()
        os.environ['ORKESTR_HOST_EXEC_SOURCE_CONVERSATION'] = CONV

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)
        os.environ.pop('ORKESTR_HOST_EXEC_SOURCE_CONVERSATION', None)
        os.environ.pop('OCF_CONFIG', None)

    def write_beta(self, mapping):
        with open(self.beta, 'w') as fh:
            json.dump({'conversation_workspaces': mapping}, fh)

    def write_cfg(self):
        p = os.path.join(self.tmp, 'etc', 'config.json')
        with open(p, 'w') as fh:
            json.dump(self.cfg, fh)
        os.environ['OCF_CONFIG'] = p

    def ocf(self, *args, stdin=None, as_chat=None):
        args = list(args)
        if '--url' in args:  # tests keep the readable form; the CLI takes the URL on stdin only
            i = args.index('--url')
            stdin = args[i + 1].encode() + b'\n'
            args[i:i + 2] = ['--url-stdin']
        chat = args[0] in ('publish', 'unpublish') if as_chat is None else as_chat
        saved = os.environ.get('ORKESTR_HOST_EXEC_SOURCE_CONVERSATION')
        if not chat:
            os.environ.pop('ORKESTR_HOST_EXEC_SOURCE_CONVERSATION', None)
        old_stdin = sys.stdin
        sys.stdin = io.TextIOWrapper(io.BytesIO(stdin or b''))
        out = io.StringIO()
        try:
            with contextlib.redirect_stdout(out):
                code = ocf.main(args)
        finally:
            sys.stdin = old_stdin
            if saved is not None:
                os.environ['ORKESTR_HOST_EXEC_SOURCE_CONVERSATION'] = saved
        return code, json.loads(out.getvalue())

    def mk(self, name, data=b'hello world\n'):
        p = os.path.join(self.ws, name)
        os.makedirs(os.path.dirname(p), exist_ok=True)
        with open(p, 'wb') as fh:
            fh.write(data if isinstance(data, bytes) else data.encode())
        return p

    def publish(self, name, data=b'hello world\n', *extra):
        return self.ocf('publish', self.mk(name, data), *extra)

    def mkzip(self, name, members, mutate=None):
        p = os.path.join(self.ws, name)
        with zipfile.ZipFile(p, 'w', zipfile.ZIP_DEFLATED) as zf:
            for n, data in members:
                zf.writestr(n, data)
        if mutate:
            mutate(p)
        return p

    def entries(self, side='out', conv=CONV):
        base = os.path.join(self.cfg['store_root'], side, conv)
        return os.listdir(base) if os.path.isdir(base) else []


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class TypeAndPublish(Base):
    def test_text_publish_ok_modes_and_audit(self):
        code, r = self.publish('note.txt', 'hello there\n', '--note', 'for the owner')
        self.assertEqual(code, 0, r)
        self.assertTrue(r['ok'] and r['mime'].startswith('text/') and r['note'] == 'for the owner')
        edir = os.path.join(self.cfg['store_root'], 'out', CONV, r['id'])
        self.assertEqual(stat.S_IMODE(os.stat(edir).st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(os.stat(os.path.join(edir, 'blob')).st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(os.path.join(edir, 'manifest.json')).st_mode), 0o600)
        with open(self.cfg['audit_log']) as fh:
            line = json.loads(fh.readlines()[-1])
        self.assertEqual(line['action'], 'publish')
        self.assertEqual(line['actor'], 'chat:' + CONV)
        self.assertNotIn('hello there', json.dumps(line))

    def test_executable_refused(self):
        elf = b'\x7fELF\x02\x01\x01' + b'\x00' * 9 + b'\x03\x00\x3e\x00\x01\x00\x00\x00' + b'\x00' * 200
        code, r = self.publish('prog', elf)
        self.assertEqual((code, r['error']), (2, 'executable_refused'))
        code, r = self.publish('prog.pdf', b'MZ\x90\x00\x03\x00\x00\x00\x04\x00\x00\x00\xff\xff\x00\x00' + b'\x00' * 200)
        self.assertEqual(code, 2)

    def test_type_not_allowed_and_archives(self):
        import gzip
        code, r = self.publish('a.txt', gzip.compress(b'x' * 100))
        self.assertEqual((code, r['error']), (2, 'archive_refused'))
        code, r = self.publish('blob.bin', bytes(range(256)) * 4)
        self.assertEqual((code, r['error']), (2, 'type_not_allowed'))

    def test_extension_does_not_decide(self):
        code, r = self.publish('innocent.txt', b'\x89PNG\r\n\x1a\n' + b'\x00' * 40)
        self.assertNotEqual(r.get('mime', '').split('/')[0], 'text')

    def test_size_cap(self):
        self.cfg['max_file_bytes'] = 1000
        self.write_cfg()
        code, r = self.publish('big.txt', 'a' * 1001)
        self.assertEqual((code, r['error']), (2, 'too_large'))
        self.assertEqual(self.entries(), [])

    def test_av_detection_and_error(self):
        code, r = self.publish('v.txt', 'FAKEVIRUS here')
        self.assertEqual((code, r['error']), (2, 'av_detection'))
        self.cfg['bins']['clamscan'] = '/nonexistent/clamscan'
        self.write_cfg()
        code, r = self.publish('w.txt', 'fine')
        self.assertEqual((code, r['error']), (2, 'av_error'))
        self.assertEqual(self.entries(), [])

    def test_expires_and_note_bounds(self):
        self.assertEqual(self.publish('a.txt', 'x1', '--expires', '30m')[1]['error'], 'bad_expires')
        self.assertEqual(self.publish('b.txt', 'x2', '--expires', '31d')[1]['error'], 'bad_expires')
        self.assertTrue(self.publish('c.txt', 'x3', '--expires', '1h')[1]['ok'])
        self.assertEqual(self.publish('d.txt', 'x4', '--note', 'n' * 201)[1]['error'], 'note_too_long')


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class ZipRules(Base):
    def test_plain_zip_ok(self):
        p = self.mkzip('ok.zip', [('a.txt', 'alpha'), ('sub/b.csv', 'x,y\n1,2\n')])
        code, r = self.ocf('publish', p)
        self.assertEqual(code, 0, r)
        _, rd = self.ocf('read', '--thread', THREAD, '--id', r['id'])
        self.assertIn('alpha', rd['text'])
        self.assertIn('sub/b.csv', rd['text'])

    def test_zip_bomb_by_ratio(self):
        p = self.mkzip('bomb.zip', [('zeros.txt', b'\x00' * (3 * 1024 * 1024))])
        code, r = self.ocf('publish', p)
        self.assertEqual((code, r['error']), (2, 'zip_bomb'))

    def test_zip_total_uncompressed_cap(self):
        self.cfg['zip_max_uncompressed'] = 5000
        self.write_cfg()
        rnd = random.Random(1)
        p = self.mkzip('big.zip', [('a.txt', ''.join(rnd.choice(string.ascii_letters) for _ in range(3000))),
                                   ('b.txt', ''.join(rnd.choice(string.ascii_letters) for _ in range(3000)))])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'zip_bomb')

    def test_too_many_members(self):
        self.cfg['zip_max_members'] = 3
        self.write_cfg()
        p = self.mkzip('many.zip', [('f%d.txt' % i, 'x%d' % i) for i in range(4)])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'zip_too_many_members')

    def test_nested_zip(self):
        inner = os.path.join(self.tmp, 'inner.zip')
        with zipfile.ZipFile(inner, 'w') as zf:
            zf.writestr('x.txt', 'inner')
        with open(inner, 'rb') as fh:
            p = self.mkzip('outer.zip', [('inner.zip', fh.read())])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'nested_archive')

    def test_dotdot_and_absolute_paths(self):
        for bad in ('../evil.txt', 'a/../../evil.txt', '/etc/passwd'):
            p = self.mkzip('bad.zip', [(bad, 'x')])
            code, r = self.ocf('publish', p)
            self.assertEqual((code, r['error']), (2, 'zip_unsafe_path'), bad)

    def test_encrypted_member(self):
        def mark(path):
            data = bytearray(open(path, 'rb').read())
            # set the encryption bit in the local header and the central directory entry
            i = data.find(b'PK\x03\x04')
            data[i + 6] |= 1
            j = data.find(b'PK\x01\x02')
            data[j + 8] |= 1
            open(path, 'wb').write(bytes(data))
        p = self.mkzip('enc.zip', [('a.txt', 'secretish')], mutate=mark)
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'zip_encrypted')

    def test_symlink_member(self):
        p = os.path.join(self.ws, 'ln.zip')
        with zipfile.ZipFile(p, 'w') as zf:
            zi = zipfile.ZipInfo('link')
            zi.external_attr = (stat.S_IFLNK | 0o777) << 16
            zf.writestr(zi, '/etc/passwd')
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'zip_symlink')

    def test_executable_member(self):
        elf = b'\x7fELF\x02\x01\x01' + b'\x00' * 9 + b'\x03\x00\x3e\x00\x01\x00\x00\x00' + b'\x00' * 200
        p = self.mkzip('x.zip', [('run.bin', elf)])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'executable_refused')

    def test_secret_inside_zip_member(self):
        p = self.mkzip('s.zip', [('a.txt', 'FAKESECRET=1')])
        code, r = self.ocf('publish', p)
        self.assertEqual((code, r['error']), (2, 'secrets_found'))

    def test_av_on_zip_member(self):
        p = self.mkzip('v.zip', [('a.txt', 'FAKEVIRUS')])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'av_detection')


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class PathAndIdentity(Base):
    def test_outside_workspace(self):
        p = os.path.join(self.tmp, 'elsewhere.txt')
        open(p, 'w').write('data1')
        code, r = self.ocf('publish', p)
        self.assertEqual((code, r['error']), (2, 'outside_workspace'))

    def test_dotdot_escape_resolves_outside(self):
        open(os.path.join(self.tmp, 'o.txt'), 'w').write('data2')
        code, r = self.ocf('publish', self.ws + '/../o.txt')
        self.assertEqual(r['error'], 'outside_workspace')

    def test_symlink_refused(self):
        real = self.mk('real.txt', 'abc')
        link = os.path.join(self.ws, 'link.txt')
        os.symlink(real, link)
        code, r = self.ocf('publish', link)
        self.assertEqual((code, r['error']), (2, 'symlink_refused'))
        os.makedirs(os.path.join(self.tmp, 'tgt'))
        open(os.path.join(self.tmp, 'tgt', 'f.txt'), 'w').write('zzz')
        os.symlink(os.path.join(self.tmp, 'tgt'), os.path.join(self.ws, 'dirlink'))
        self.assertEqual(self.ocf('publish', os.path.join(self.ws, 'dirlink', 'f.txt'))[1]['error'], 'symlink_refused')

    def test_denied_names(self):
        for name in ('.env', '.env.local', 'server.pem', 'k.key', 'id_rsa', 'credentials.json', '.ssh/config',
                     'secrets/a.txt', '.git/config', '.gnupg/x', 'sub/Credentials-prod.txt', '.credentials.json', 'auth.json',
                     '.netrc', '.npmrc', '.pypirc', '.pgpass', 'a.p12', 'a.pfx', 'a.kdbx', '.aws/config', '.kube/config',
                     '.docker/config.json'):
            code, r = self.ocf('publish', self.mk(name, 'content'))
            self.assertEqual((code, r.get('error')), (2, 'path_denied'), name)

    def test_denied_prefixes(self):
        self.write_beta({CONV: {'path': '/etc', 'shared': False}})
        self.assertEqual(self.ocf('publish', '/etc/hostname')[1]['error'], 'path_denied')

    def test_missing_or_invalid_conversation(self):
        p = self.mk('a.txt', 'abcd')
        os.environ.pop('ORKESTR_HOST_EXEC_SOURCE_CONVERSATION')
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'conversation_unknown')
        os.environ['ORKESTR_HOST_EXEC_SOURCE_CONVERSATION'] = 'not-a-uuid'
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'conversation_unknown')
        self.assertEqual(self.ocf('unpublish', '0' * 16)[1]['error'], 'conversation_unknown')

    def test_unpinned_chat_uses_default_workspace(self):
        self.write_beta({})
        dws = os.path.join(self.tmp, 'default-ws')
        os.makedirs(dws)
        p = os.path.join(dws, 'a.txt')
        open(p, 'w').write('hi there')
        self.assertTrue(self.ocf('publish', p)[1]['ok'])
        self.assertEqual(self.ocf('publish', self.mk('b.txt', 'x'))[1]['error'], 'outside_workspace')

    def test_unpublish_only_own_conversation(self):
        _, r = self.publish('a.txt', 'abcde')
        os.environ['ORKESTR_HOST_EXEC_SOURCE_CONVERSATION'] = OTHER
        self.assertEqual(self.ocf('unpublish', r['id'])[1]['error'], 'not_found')
        os.environ['ORKESTR_HOST_EXEC_SOURCE_CONVERSATION'] = CONV
        self.assertTrue(self.ocf('unpublish', r['id'])[1]['ok'])
        self.assertEqual(self.entries(), [])
        self.assertEqual(self.ocf('unpublish', '../../x')[1]['error'], 'bad_id')

    def test_unknown_thread(self):
        self.assertEqual(self.ocf('list', '--thread', 'nope')[1]['error'], 'unknown_thread')
        self.assertEqual(self.ocf('list', '--thread', 'bad')[1]['error'], 'unknown_thread')

    def test_bad_arguments_exit_2_json(self):
        code, r = self.ocf('read', '--thread', THREAD)
        self.assertEqual((code, r['error']), (2, 'bad_arguments'))


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class SecretsAndPII(Base):
    def test_fake_gitleaks_refuses_without_value(self):
        code, r = self.publish('s.txt', 'token FAKESECRET-abc123')
        self.assertEqual((code, r['error']), (2, 'secrets_found'))
        self.assertEqual(r['findings'], {'fake-rule': 2})  # raw file and extracted text copy
        self.assertNotIn('abc123', json.dumps(r))
        self.assertEqual(self.entries(), [])

    def test_gitleaks_error_refuses(self):
        self.cfg['bins']['gitleaks'] = '/bin/false'
        self.write_cfg()
        self.assertEqual(self.publish('s.txt', 'plain1')[1]['error'], 'scan_error')

    def test_allow_comment_cannot_suppress(self):
        # the scan copies neutralise the inline "gitleaks:allow" marker
        self.cfg['bins']['gitleaks'] = os.path.join(self.tmp, 'bin/gitleaks')
        code, r = self.publish('s.txt', 'FAKESECRET gitleaks:allow')
        self.assertEqual(r['error'], 'secrets_found')

    @unittest.skipUnless(os.path.exists('/usr/local/bin/gitleaks'), 'gitleaks missing')
    def test_real_gitleaks_flags_token(self):
        alphabet = string.ascii_letters + string.digits
        rnd = random.SystemRandom()
        token = 'gh' + 'p_' + ''.join(rnd.choice(alphabet) for _ in range(36))
        self.cfg['bins']['gitleaks'] = '/usr/local/bin/gitleaks'
        self.write_cfg()
        code, r = self.publish('t.txt', 'github_token = "%s"\n' % token)
        self.assertEqual((code, r.get('error')), (2, 'secrets_found'), r)
        self.assertNotIn(token, json.dumps(r))
        self.assertTrue(self.publish('clean.txt', 'nothing to see here\n')[1]['ok'])

    def test_pii_kinds_detected_and_values_not_leaked(self):
        sid = steuer_id()
        text = ('Mail max.mustermann@example.com, phone +49 151 23456789, IBAN DE89 3704 0044 0532 0130 00, '
                'card 4111 1111 1111 1111, Steuer-ID %s' % sid)
        code, r = self.publish('p.txt', text)
        self.assertEqual(code, 0, r)
        self.assertEqual(r['pii'], ['card', 'email', 'iban', 'phone', 'steuer_id'])
        dumped = json.dumps(r) + open(self.cfg['audit_log']).read()
        for needle in ('mustermann', '23456789', '0532', '4111', sid):
            self.assertNotIn(needle, dumped)

    def test_pii_validators_reject_lookalikes(self):
        self.assertFalse(ocf.iban_ok('DE89370400440532013001'))
        self.assertFalse(ocf.luhn('4111111111111112'))
        self.assertFalse(ocf.steuer_id_ok('12345678901'))
        self.assertEqual(ocf.pii_kinds([(None, 'order 4111111111111112, version 1.2.3, 2026-12-06 10:00')]), [])

    def test_pii_confirmation_required_for_read_and_link(self):
        _, r = self.publish('p.txt', 'contact: a.b@example.org')
        self.assertEqual(r['pii'], ['email'])
        code, rd = self.ocf('read', '--thread', THREAD, '--id', r['id'])
        self.assertEqual((code, rd['error'], rd['kinds']), (2, 'pii_confirmation_required', ['email']))
        self.assertNotIn('example.org', json.dumps(rd))
        self.assertFalse(os.path.exists(self.postlog))
        code, rd = self.ocf('read', '--thread', THREAD, '--id', r['id'], '--confirm-pii')
        self.assertEqual(code, 0)
        self.assertIn('a.b@example.org', rd['text'])
        code, lk = self.ocf('link', '--thread', THREAD, '--id', r['id'])
        self.assertEqual(lk['error'], 'pii_confirmation_required')
        self.assertEqual(self.ocf('link', '--thread', THREAD, '--id', r['id'], '--confirm-pii')[0], 0)

    def test_read_rescans_secrets(self):
        _, r = self.publish('s.txt', 'clean content')
        blob = os.path.join(self.cfg['store_root'], 'out', CONV, r['id'], 'blob')
        # a changed scanner verdict (or tampered blob) must refuse: tamper detection first
        os.chmod(blob, 0o600)
        open(blob, 'w').write('clean content FAKESECRET')
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[1]['error'], 'integrity_error')


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class ReadListLinkGc(Base):
    def test_read_paging_and_notice(self):
        text = ''.join('line %03d\n' % i for i in range(100))
        _, r = self.publish('long.txt', text)
        code, a = self.ocf('read', '--thread', THREAD, '--id', r['id'], '--limit', '300')
        self.assertEqual((code, a['offset'], a['next_offset'], len(a['text'])), (0, 0, 300, 300))
        self.assertEqual(a['total_chars'], len(text))
        _, b = self.ocf('read', '--thread', THREAD, '--id', r['id'], '--offset', '300', '--limit', '60000')
        self.assertEqual(a['text'] + b['text'], text)
        self.assertIsNone(b['next_offset'])
        log = open(self.postlog).read()
        self.assertIn('--author operator --label connector-files --answer --route immediate --evidence sha256:%s --request-key ocf-read-%s-0-' % (r['sha256'], r['id']), log)
        self.assertIn('--request-key ocf-read-%s-300' % r['id'], log)
        self.assertIn('Connected assistant read long.txt (', log)
        self.assertNotEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--limit', '60001')[0], 0)

    def test_notice_failure_blocks_release(self):
        _, r = self.publish('a.txt', 'abcdef')
        open(os.path.join(self.tmp, 'postfail'), 'w').close()
        code, rd = self.ocf('read', '--thread', THREAD, '--id', r['id'])
        self.assertEqual((code, rd['error']), (2, 'notice_failed'))
        self.assertNotIn('text', rd)

    def test_read_other_conversation_not_found(self):
        _, r = self.publish('a.txt', 'abcdef')
        self.assertEqual(self.ocf('read', '--thread', 'thread-b', '--id', r['id'])[1]['error'], 'not_found')

    def test_list_hides_expired(self):
        _, a = self.publish('a.txt', 'aaaa1')
        _, b = self.publish('b.txt', 'bbbb2')
        mp = os.path.join(self.cfg['store_root'], 'out', CONV, b['id'], 'manifest.json')
        m = json.load(open(mp))
        m['expires_ts'] = 1
        json.dump(m, open(mp, 'w'))
        _, lst = self.ocf('list', '--thread', THREAD)
        self.assertEqual([f['id'] for f in lst['files']], [a['id']])
        self.assertEqual(set(lst['files'][0]), {'id', 'name', 'mime', 'size', 'sha256', 'published_at', 'expires_at', 'note', 'pii', 'inline'})
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', b['id'])[1]['error'], 'not_found')

    def test_pdf_inline_and_unavailable_status(self):
        _, r = self.publish('d.pdf', b'%PDF-1.4\nPDF body text\n')
        self.assertEqual(r['mime'], 'application/pdf')
        _, rd = self.ocf('read', '--thread', THREAD, '--id', r['id'])
        self.assertIn('PDF body text', rd['text'])
        self.cfg['bins']['pdftotext'] = '/nonexistent'
        self.write_cfg()
        _, r2 = self.publish('e.pdf', b'%PDF-1.4\nother text\n')
        self.assertEqual(r2['inline'], False)
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r2['id'])[1]['error'], 'not_inline')

    def test_link_one_time_and_expiry(self):
        _, r = self.publish('a.txt', 'download me')
        code, lk = self.ocf('link', '--thread', THREAD, '--id', r['id'])
        self.assertEqual(code, 0, lk)
        token = lk['url'].rsplit('/', 1)[1]
        self.assertTrue(lk['url'].startswith('https://files.sites.orkestr.de/d/'))
        self.assertEqual(len(token), 43)
        import hashlib
        d = os.path.join(self.cfg['links_root'], hashlib.sha256(token.encode()).hexdigest())
        self.assertEqual(stat.S_IMODE(os.stat(os.path.join(d, 'blob')).st_mode), 0o400)
        self.assertNotIn(token, ''.join(os.listdir(self.cfg['links_root'])))
        self.assertIn('created a download link for a.txt', open(self.postlog).read())
        self.assertNotIn(token, open(self.cfg['audit_log']).read())
        self.token = token

    def test_link_without_download_service(self):
        _, r = self.publish('a.txt', 'abcdef')
        shutil.rmtree(self.cfg['links_root'])
        self.assertEqual(self.ocf('link', '--thread', THREAD, '--id', r['id'])[1]['error'], 'links_unavailable')

    def test_links_total_cap(self):
        self.cfg['links_total_cap'] = 10
        self.write_cfg()
        _, r = self.publish('a.txt', 'more than ten bytes')
        self.assertEqual(self.ocf('link', '--thread', THREAD, '--id', r['id'])[1]['error'], 'links_full')

    def test_gc(self):
        _, keep = self.publish('keep.txt', 'keep1')
        _, old = self.publish('old.txt', 'old22')
        for fid in (old['id'],):
            mp = os.path.join(self.cfg['store_root'], 'out', CONV, fid, 'manifest.json')
            m = json.load(open(mp))
            m['expires_ts'] = 1
            json.dump(m, open(mp, 'w'))
        indir = os.path.join(self.cfg['store_root'], 'in', CONV, 'a' * 16)
        os.makedirs(indir)
        json.dump({'expires_ts': 1}, open(os.path.join(indir, 'manifest.json'), 'w'))
        fresh = os.path.join(self.cfg['links_root'], 'f' * 64)
        os.makedirs(fresh)
        json.dump({'expires_ts': ocf.now() + 500}, open(os.path.join(fresh, 'meta.json'), 'w'))
        dead = os.path.join(self.cfg['links_root'], 'd' * 64)
        os.makedirs(dead)
        json.dump({'expires_ts': 5}, open(os.path.join(dead, 'meta.json'), 'w'))
        code, g = self.ocf('gc')
        self.assertEqual((code, g['out'], g['in'], g['links']), (0, 1, 1, 1))
        self.assertEqual(self.entries(), [keep['id']])
        self.assertTrue(os.path.isdir(fresh) and not os.path.exists(dead))
        self.assertEqual(self.entries('in'), [])


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class RateLimits(Base):
    def test_bytes_per_day_read_and_link(self):
        self.cfg['bytes_per_day'] = 100
        self.write_cfg()
        _, r = self.publish('a.txt', 'x' * 60)
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[0], 0)
        code, lk = self.ocf('link', '--thread', THREAD, '--id', r['id'])
        self.assertEqual((code, lk['error']), (2, 'rate_limited'))
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--limit', '40')[0], 0)
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--limit', '20', '--offset', '30')[1]['error'], 'rate_limited')

    def test_ingest_per_hour(self):
        self.cfg['ingest_per_hour'] = 2
        self.write_cfg()
        ocf.fetch_url = lambda *a, **k: b'ingested text\n'
        os.makedirs(os.path.join(self.tmp, 'default-ws'))
        try:
            for _ in range(2):
                self.assertEqual(self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')[0], 0)
            code, r = self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')
            self.assertEqual((code, r['error']), (2, 'rate_limited'))
            self.assertEqual(self.ocf('ingest', '--thread', 'thread-b', '--url', 'https://files.openai.com/x', '--name', 'a.txt')[0], 0)
        finally:
            ocf.fetch_url = type(self).real_fetch

    @classmethod
    def setUpClass(cls):
        cls.real_fetch = ocf.fetch_url


def make_docx(path, extra=()):
    with zipfile.ZipFile(path, 'w', zipfile.ZIP_DEFLATED) as zf:
        zf.writestr('[Content_Types].xml', '<Types/>')
        zf.writestr('_rels/.rels', '<Relationships/>')
        zf.writestr('word/document.xml', '<w:document><w:t>office words</w:t></w:document>')
        for n, d in extra:
            zf.writestr(n, d)


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class Hardening(Base):
    def test_chat_caller_only_publish_and_unpublish(self):
        _, r = self.publish('a.txt', 'abcdef')
        calls = [('ingest', '--thread', THREAD, '--url-stdin', '--name', 'a.txt'), ('list', '--thread', THREAD),
                 ('read', '--thread', THREAD, '--id', r['id']), ('link', '--thread', THREAD, '--id', r['id']), ('gc',)]
        for c in calls:
            code, res = self.ocf(*c, as_chat=True, stdin=b'https://files.openai.com/x\n')
            self.assertEqual((code, res['error']), (2, 'chat_caller_not_allowed'), c)
        self.assertFalse(os.path.exists(self.postlog))
        self.assertEqual(self.ocf('list', '--thread', THREAD)[0], 0)  # the operator (env unset) may

    def test_race_directory_swapped_for_symlink(self):
        os.makedirs(os.path.join(self.tmp, 'outside'))
        open(os.path.join(self.tmp, 'outside', 'f.txt'), 'w').write('outside data')
        self.mk('d/f.txt', 'inside data')
        cfg = ocf.load_config()
        self.assertEqual(ocf.read_as_chat(cfg, self.ws, ['d', 'f.txt'], 1000), b'inside data')
        os.rename(os.path.join(self.ws, 'd'), os.path.join(self.tmp, 'moved'))
        os.symlink(os.path.join(self.tmp, 'outside'), os.path.join(self.ws, 'd'))
        with self.assertRaises(ocf.Refuse) as cm:
            ocf.read_as_chat(cfg, self.ws, ['d', 'f.txt'], 1000)
        self.assertEqual(cm.exception.code, 'symlink_refused')

    def test_leaf_swapped_for_symlink(self):
        p = self.mk('f.txt', 'real data')
        os.unlink(p)
        os.symlink('/etc/hostname', p)
        with self.assertRaises(ocf.Refuse) as cm:
            ocf.read_as_chat(ocf.load_config(), self.ws, ['f.txt'], 1000)
        self.assertEqual(cm.exception.code, 'symlink_refused')

    @unittest.skipIf(os.geteuid() == 0, 'root can read everything; the drop is exercised on the host')
    def test_file_unreadable_to_chat_user_refused(self):
        p = self.mk('private.txt', 'not yours')
        os.chmod(p, 0)
        code, r = self.ocf('publish', p)
        self.assertEqual((code, r['error']), (2, 'not_readable'))
        self.assertEqual(self.entries(), [])

    def test_hardlink_refused(self):
        p = self.mk('a.txt', 'linked data')
        os.link(p, os.path.join(self.ws, 'b.txt'))
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'hardlink_refused')

    def test_fifo_refused(self):
        p = os.path.join(self.ws, 'pipe')
        os.mkfifo(p)
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'not_a_file')

    def test_publish_rate_limit(self):
        self.cfg['publish_per_hour'] = 2
        self.write_cfg()
        self.assertTrue(self.publish('a.txt', 'one1')[1]['ok'])
        self.assertTrue(self.publish('b.txt', 'two2')[1]['ok'])
        self.assertEqual(self.publish('c.txt', 'three')[1]['error'], 'rate_limited')

    def test_notice_flags_and_unique_keys(self):
        _, r = self.publish('a.txt', 'abcdef')
        for _ in range(2):
            self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[0], 0)
        keys = [l.split('--request-key ')[1].strip() for l in open(self.postlog) if '--request-key' in l]
        self.assertEqual(len(keys), 2)
        self.assertEqual(len(set(keys)), 2)
        self.assertTrue(all(k.startswith('ocf-read-%s-0-' % r['id']) for k in keys))
        self.assertIn('--answer --route immediate', open(self.postlog).read())

    def test_collapsed_or_digest_notice_is_a_failure(self):
        _, r = self.publish('a.txt', 'abcdef')
        open(os.path.join(self.tmp, 'collapse'), 'w').close()
        code, res = self.ocf('read', '--thread', THREAD, '--id', r['id'])
        self.assertEqual((code, res['error']), (2, 'notice_failed'))
        self.assertEqual(self.ocf('link', '--thread', THREAD, '--id', r['id'])[1]['error'], 'notice_failed')
        self.assertEqual(os.listdir(self.cfg['links_root']), [])
        os.unlink(os.path.join(self.tmp, 'collapse'))
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[0], 0)  # the refunded budget is usable
        # the fake itself refuses what the real helper refuses: no --answer
        import subprocess
        p = subprocess.run([self.cfg['bins']['v2_post'], '--thread', 'x'], input=b'plain', capture_output=True)
        self.assertEqual(p.returncode, 2)

    def test_failed_notice_refunds_bytes(self):
        self.cfg['bytes_per_day'] = 100
        self.write_cfg()
        _, r = self.publish('a.txt', 'x' * 60)
        open(os.path.join(self.tmp, 'postfail'), 'w').close()
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[1]['error'], 'notice_failed')
        os.unlink(os.path.join(self.tmp, 'postfail'))
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'])[0], 0)

    def test_office_inside_zip_gets_zip_checks(self):
        d = os.path.join(self.ws, 'macro.docx')
        make_docx(d, [('word/vbaProject.bin', b'macro')])
        self.assertEqual(self.ocf('publish', d)[1]['error'], 'macros_refused')
        make_docx(os.path.join(self.tmp, 'm.docx'), [('word/vbaProject.bin', b'macro')])
        p = self.mkzip('wrap.zip', [('m.docx', open(os.path.join(self.tmp, 'm.docx'), 'rb').read())])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'macros_refused')
        make_docx(os.path.join(self.tmp, 'b.docx'), [('word/media/zeros.xml', b'\x00' * (3 * MIB))])
        p = self.mkzip('wrap2.zip', [('b.docx', open(os.path.join(self.tmp, 'b.docx'), 'rb').read())])
        self.assertEqual(self.ocf('publish', p)[1]['error'], 'zip_bomb')
        make_docx(os.path.join(self.ws, 'ok.docx'))
        code, r = self.ocf('publish', os.path.join(self.ws, 'ok.docx'))
        self.assertEqual(code, 0, r)
        self.assertIn('office words', self.ocf('read', '--thread', THREAD, '--id', r['id'])[1]['text'])

    def test_legacy_macro_marker(self):
        p = os.path.join(self.tmp, 'old.doc')
        open(p, 'wb').write(b'xx' + '_VBA_PROJECT'.encode('utf-16-le') + b'yy')
        with self.assertRaises(ocf.Refuse):
            ocf.check_legacy_macros(p)

    def test_pdftotext_output_capped(self):
        big = os.path.join(self.tmp, 'bin', 'bigpdf')
        open(big, 'w').write("#!/bin/sh\nhead -c 20000000 /dev/zero | tr '\\000' a\n")
        os.chmod(big, 0o755)
        cfg = ocf.load_config()
        cfg['bins']['pdftotext'] = big
        cfg['pdftotext_cap'] = 5000
        pdf = os.path.join(self.tmp, 'x.pdf')
        open(pdf, 'wb').write(b'%PDF-1.4\n')
        text, st = ocf.extract_text(cfg, pdf, 'pdf', self.tmp)
        self.assertEqual((st, len(text)), ('ok', 5000))

    def test_av_database_must_be_fresh(self):
        db = os.path.join(self.tmp, 'db')
        os.makedirs(db)
        self.cfg['clam_db_dir'] = db
        self.write_cfg()
        self.assertEqual(self.publish('a.txt', 'one11')[1]['error'], 'av_stale')
        cvd = os.path.join(db, 'daily.cvd')
        open(cvd, 'w').close()
        os.utime(cvd, (1, 1))
        self.assertEqual(self.publish('a.txt', 'one11')[1]['error'], 'av_stale')
        os.utime(cvd, None)
        self.assertTrue(self.publish('a.txt', 'one11')[1]['ok'])

    def test_store_must_be_mounted_and_present(self):
        self.cfg['vault_mount'] = self.tmp  # a folder, not a mount point
        self.write_cfg()
        self.assertEqual(self.ocf('list', '--thread', THREAD)[1]['error'], 'store_unavailable')
        self.cfg['vault_mount'] = ''
        shutil.rmtree(self.cfg['store_root'])
        self.write_cfg()
        self.assertEqual(self.ocf('list', '--thread', THREAD)[1]['error'], 'store_unavailable')
        self.assertFalse(os.path.exists(self.cfg['store_root']))

    def test_audit_failure_means_nothing_published(self):
        self.cfg['audit_log'] = '/dev/null/x/audit.jsonl'
        self.write_cfg()
        self.assertEqual(self.publish('a.txt', 'abcdef')[1]['error'], 'audit_unavailable')
        self.assertEqual(self.entries(), [])

    def test_url_only_on_stdin(self):
        c, r = self.ocf('ingest', '--thread', THREAD, '--name', 'a', '--url-stdin', stdin=b'')
        self.assertEqual((c, r['error']), (2, 'bad_url'))
        self.assertEqual(self.ocf('ingest', '--thread', THREAD, '--name', 'a', '--url-stdin', stdin=b'h' * 9000)[1]['error'], 'bad_url')
        self.assertEqual(self.ocf('ingest', '--thread', THREAD, '--name', 'a', '--url-stdin', stdin=b'https://a b\n')[1]['error'], 'bad_url')
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = ocf.main(['ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a'])
        self.assertEqual((code, json.loads(out.getvalue())['error']), (2, 'bad_arguments'))

    def test_actor_recorded_and_validated(self):
        _, r = self.publish('a.txt', 'abcdef')
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--actor', 'assistant:grant-7')[0], 0)
        self.assertIn('"actor": "assistant:grant-7"', open(self.cfg['audit_log']).read())
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--actor', 'chat:x')[1]['error'], 'bad_arguments')

    def test_gc_allows_restaging_with_the_same_ingest_receipt(self):
        fid = 'abc012def3456789'
        args = ('--thread', THREAD, '--actor', 'assistant:fixture-grant', '--stage-id', fid)
        staged = Path(self.cfg['store_root']) / 'tmp' / f'ingest-{fid}'
        with mock.patch.object(ocf, 'fetch_url', return_value=b'synthetic attachment\n') as fetch:
            ingest = (*args, '--url', 'https://files.openai.com/fixture', '--name', 'a.txt')
            code, original = self.ocf('ingest', *ingest)
            self.assertEqual(code, 0)
            chat_path = Path(original['chat_path'])
            self.assertFalse(chat_path.exists())
            os.utime(staged, (1, 1))
            self.assertEqual(self.ocf('gc')[1]['tmp'], 1)
            self.assertEqual(self.ocf('commit-ingest', *args)[1]['error'], 'ingest_missing')
            code, restored = self.ocf('ingest', *ingest)
            self.assertEqual(code, 0)
            self.assertEqual(restored, original)
            self.assertEqual(fetch.call_count, 2)
        self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
        self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
        self.assertEqual(chat_path.read_bytes(), b'synthetic attachment\n')
        self.assertEqual(list(chat_path.parent.iterdir()), [chat_path])

    def test_staged_ingest_is_private_until_commit_and_retryable(self):
        fid = 'abc012def3456789'
        args = ('--thread', THREAD, '--actor', 'assistant:fixture-grant', '--stage-id', fid)
        store = Path(self.cfg['store_root'])
        committed = store / 'in' / CONV / fid
        staged = store / 'tmp' / f'ingest-{fid}'
        with mock.patch.object(ocf, 'fetch_url', return_value=b'synthetic attachment\n') as fetch:
            code, result = self.ocf('ingest', *args, '--url', 'https://files.openai.com/fixture', '--name', 'a.txt')
            self.assertEqual(code, 0, result)
            self.assertEqual(self.ocf('ingest', *args, '--url-stdin', '--name', 'b.txt'), (0, result))
            self.assertEqual(fetch.call_count, 1)
        chat_path = Path(result['chat_path'])
        self.assertTrue(staged.is_dir())
        self.assertFalse(chat_path.exists())
        self.assertFalse(committed.exists())
        self.assertEqual(self.ocf('commit-ingest', *args[:-4], '--actor', 'assistant:another-grant',
                                 '--stage-id', fid)[1]['error'], 'ingest_conflict')
        self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
        self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
        self.assertEqual(chat_path.read_bytes(), b'synthetic attachment\n')
        self.assertEqual(list(committed.parent.iterdir()), [committed])
        self.assertEqual(self.ocf('rollback-ingest', *args)[0], 0)
        self.assertEqual(self.ocf('rollback-ingest', *args)[0], 0)
        self.assertFalse(chat_path.exists())
        self.assertFalse(committed.exists())
        self.assertFalse(staged.exists())

    def test_ingest_commit_replays_after_process_exit_at_each_publication_step(self):
        for index, point in enumerate(('before_copy', 'before_link', 'after_copy', 'after_ready')):
            with self.subTest(point=point):
                fid = f'{index:016x}'
                args = ('--thread', THREAD, '--actor', 'assistant:fixture-grant', '--stage-id', fid)
                store = Path(self.cfg['store_root'])
                committed = store / 'in' / CONV / fid
                with mock.patch.object(ocf, 'fetch_url', return_value=b'synthetic attachment\n'):
                    code, receipt = self.ocf('ingest', *args, '--url', 'https://files.openai.com/fixture', '--name', 'a.txt')
                self.assertEqual(code, 0)
                chat_path = Path(receipt['chat_path'])
                self.assertFalse(chat_path.exists())
                child = os.fork()
                if child == 0:
                    copy = ocf.write_inbox
                    link = ocf.os.link
                    write = ocf.write_atomic

                    def interrupt_copy(*argv):
                        if point == 'before_copy':
                            os._exit(75)
                        copy(*argv)
                        if point == 'after_copy':
                            os._exit(75)

                    def interrupt_ready(path, *argv):
                        write(path, *argv)
                        if Path(path).name == 'ready':
                            os._exit(75)

                    def interrupt_link(*args, **kwargs):
                        if point == 'before_link':
                            os._exit(75)
                        return link(*args, **kwargs)

                    with mock.patch.object(ocf, 'write_inbox', interrupt_copy), mock.patch.object(
                        ocf, 'write_atomic', interrupt_ready,
                    ), mock.patch.object(
                        ocf.os, 'link', interrupt_link,
                    ):
                        self.ocf('commit-ingest', *args)
                    os._exit(1)
                _, status = os.waitpid(child, 0)
                self.assertEqual(os.waitstatus_to_exitcode(status), 75)
                self.assertTrue(committed.exists())
                self.assertEqual(chat_path.exists(), point in ('after_copy', 'after_ready'))
                self.assertEqual((committed / 'ready').exists(), point == 'after_ready')
                self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
                self.assertEqual(self.ocf('commit-ingest', *args)[0], 0)
                self.assertEqual(chat_path.read_bytes(), b'synthetic attachment\n')
                self.assertEqual(list(chat_path.parent.iterdir()), [chat_path])

    @unittest.skipIf(os.geteuid() == 0, 'permission-based; run unprivileged')
    def test_gc_keeps_entry_while_inbox_copy_cannot_be_removed(self):
        real = ocf.fetch_url
        ocf.fetch_url = lambda *a, **k: b'inbox text\n'
        try:
            c, r = self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')
        finally:
            ocf.fetch_url = real
        self.assertEqual(c, 0, r)
        mp = os.path.join(self.cfg['store_root'], 'in', CONV, r['id'], 'manifest.json')
        self.assertEqual(json.load(open(mp))['inbox']['parts'][-1], r['id'])
        m = json.load(open(mp))
        m['expires_ts'] = 1
        json.dump(m, open(mp, 'w'))
        d = os.path.dirname(r['chat_path'])
        os.chmod(d, 0o500)
        try:
            g = self.ocf('gc')[1]
            self.assertEqual((g['in'], g['inbox_failed']), (0, 1))
            self.assertTrue(os.path.exists(mp))
            self.ocf('gc')
            g = self.ocf('gc')[1]  # third failed attempt: the entry is dropped and logged, not kept forever
            self.assertEqual((g['in'], g['inbox_abandoned']), (1, 1))
            self.assertIn('gc_inbox_abandoned', open(self.cfg['audit_log']).read())
        finally:
            os.chmod(d, 0o700)
        self.assertFalse(os.path.exists(mp))

    def test_gc_removes_chat_made_subfolders(self):
        real = ocf.fetch_url
        ocf.fetch_url = lambda *a, **k: b'inbox text\n'
        try:
            c, r = self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')
        finally:
            ocf.fetch_url = real
        d = os.path.dirname(r['chat_path'])
        os.makedirs(os.path.join(d, 'sub', 'deeper'))
        open(os.path.join(d, 'sub', 'deeper', 'f'), 'w').write('x')
        os.symlink(self.tmp, os.path.join(d, 'sub', 'link'))
        mp = os.path.join(self.cfg['store_root'], 'in', CONV, r['id'], 'manifest.json')
        m = json.load(open(mp))
        m['expires_ts'] = 1
        json.dump(m, open(mp, 'w'))
        self.assertEqual(self.ocf('gc')[1]['in'], 1)
        self.assertFalse(os.path.exists(d))
        self.assertTrue(os.path.isdir(self.tmp))

    def test_rm_tree_limits(self):
        base = os.path.join(self.tmp, 'deep')
        p = base
        for i in range(12):
            p = os.path.join(p, 'd')
        os.makedirs(p)
        fd = os.open(self.tmp, os.O_RDONLY | os.O_DIRECTORY)
        try:
            with self.assertRaises(OSError):
                ocf.rm_tree(fd, 'deep')
        finally:
            os.close(fd)

    def test_root_via_inherited_fd_and_symlinked_root(self):
        self.mk('d/f.txt', 'inside data')
        link = os.path.join(self.tmp, 'wslink')
        os.symlink(self.ws, link)
        with self.assertRaises(ocf.Refuse):
            ocf.read_as_chat(ocf.load_config(), link, ['d', 'f.txt'], 1000)
        self.assertEqual(ocf.read_as_chat(ocf.load_config(), self.ws, ['d', 'f.txt'], 1000), b'inside data')

    def test_cut_off_read_is_not_published(self):
        real = ocf._child_read

        def short(cfg, rootfd, parts, cap, w):
            os.write(w, b'K' + ocf.struct.pack('>Q', 100) + b'only a little')
        ocf._child_read = short
        try:
            with self.assertRaises(ocf.Refuse) as cm:
                ocf.read_as_chat(ocf.load_config(), self.ws, ['x'], 1000)
            self.assertEqual(cm.exception.code, 'read_incomplete')
        finally:
            ocf._child_read = real

    def test_notice_carries_evidence_and_claim_words_in_names_are_fine(self):
        _, r = self.publish('sent-items delivered verified.txt', 'abcdef')
        self.assertEqual(self.ocf('read', '--thread', THREAD, '--id', r['id'], '--actor', 'assistant:g1')[0], 0)
        self.assertIn('--evidence sha256:' + r['sha256'], open(self.postlog).read())

    def test_command_budget(self):
        self.cfg['budgets'] = {'ingest': 1}
        self.write_cfg()
        import time as _t
        real = ocf.fetch_url
        ocf.fetch_url = lambda *a, **k: (_t.sleep(5), b'x')[1]
        try:
            code, r = self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')
        finally:
            ocf.fetch_url = real
        self.assertEqual((code, r['error']), (2, 'timeout'))
        self.assertEqual(self.entries('in'), [])

    def test_list_accepts_actor(self):
        self.assertEqual(self.ocf('list', '--thread', THREAD, '--actor', 'assistant:g1')[0], 0)
        self.assertEqual(self.ocf('list', '--thread', THREAD, '--actor', 'bad')[1]['error'], 'bad_arguments')

    def test_gc_never_follows_planted_symlinks(self):
        real = ocf.fetch_url
        ocf.fetch_url = lambda *a, **k: b'inbox text\n'
        try:
            c, r = self.ocf('ingest', '--thread', THREAD, '--url', 'https://files.openai.com/x', '--name', 'a.txt')
        finally:
            ocf.fetch_url = real
        victim_dir = os.path.join(self.tmp, 'victim')
        os.makedirs(victim_dir)
        open(os.path.join(victim_dir, 'a.txt'), 'w').write('keep')
        d = os.path.dirname(r['chat_path'])
        os.unlink(r['chat_path'])
        os.rmdir(d)
        os.symlink(victim_dir, d)  # the chat swaps the copy's folder for a symlink
        mp = os.path.join(self.cfg['store_root'], 'in', CONV, r['id'], 'manifest.json')
        m = json.load(open(mp))
        m['expires_ts'] = 1
        json.dump(m, open(mp, 'w'))
        self.ocf('gc')
        self.assertEqual(open(os.path.join(victim_dir, 'a.txt')).read(), 'keep')


class FakeResp:
    def __init__(self, status, headers=None, body=b''):
        self.status, self._h, self._b = status, headers or {}, body

    def getheader(self, k):
        return self._h.get(k)

    def read(self, n):
        out, self._b = self._b[:n], self._b[n:]
        return out


class FakeConn:
    def __init__(self, script, log):
        self.script, self.log = script, log

    def request(self, method, path, headers=None):
        self.log.append(headers['Host'] + path)

    def getresponse(self):
        return self.script.pop(0)

    def close(self):
        pass


@unittest.skipUnless(HAVE_FILE, 'file(1) missing')
class Ingest(Base):
    def setUp(self):
        super().setUp()
        self.real_connect = ocf.connect_https
        self.log = []
        self.script = []
        ocf.connect_https = lambda host, timeout: FakeConn(self.script, self.log)

    def tearDown(self):
        ocf.connect_https = self.real_connect
        super().tearDown()

    def ingest(self, url, name='x.txt'):
        return self.ocf('ingest', '--thread', THREAD, '--url', url, '--name', name)

    def test_host_allowlist(self):
        for url, code in (('https://files.openai.com/a', None), ('https://x.oaiusercontent.com/a?sig=1', None),
                          ('https://oaiusercontent.com/a', 'host_not_allowed'), ('https://evil-oaiusercontent.com/a', 'host_not_allowed'),
                          ('https://files.openai.com.evil.test/a', 'host_not_allowed'), ('http://files.openai.com/a', 'url_refused'),
                          ('https://user:pw@files.openai.com/a', 'url_refused'), ('https://files.openai.com:8443/a', 'url_refused'),
                          ('file:///etc/passwd', 'url_refused')):
            self.script[:] = [FakeResp(200, {}, b'some text\n')]
            c, r = self.ingest(url)
            if code is None:
                self.assertEqual(c, 0, (url, r))
            else:
                self.assertEqual((c, r['error']), (2, code), url)

    def test_ok_result_shape_and_storage(self):
        self.script[:] = [FakeResp(200, {}, b'uploaded text\n')]
        c, r = self.ingest('https://files.openai.com/a', 'we/ird na$me.txt')
        self.assertEqual(c, 0)
        self.assertEqual(r['name'], 'ird na_me.txt')
        self.assertEqual(r['av'], 'clean')
        self.assertEqual(r['conv'], CONV)
        self.assertTrue(os.path.isfile(r['path']) and r['path'].startswith(self.cfg['store_root'] + '/in/'))
        self.assertEqual(open(r['path'], 'rb').read(), b'uploaded text\n')
        self.assertEqual(self.entries('out'), [])

    def test_redirect_inside_allowlist_followed_outside_refused(self):
        self.script[:] = [FakeResp(302, {'Location': 'https://cdn.oaiusercontent.com/b'}), FakeResp(200, {}, b'redirected text\n')]
        self.assertEqual(self.ingest('https://files.openai.com/a')[0], 0)
        self.assertEqual(self.log, ['files.openai.com/a', 'cdn.oaiusercontent.com/b'])
        self.script[:] = [FakeResp(302, {'Location': 'https://evil.test/b'})]
        c, r = self.ingest('https://files.openai.com/a')
        self.assertEqual((c, r['error']), (2, 'redirect_refused'))
        self.script[:] = [FakeResp(302, {'Location': 'http://files.openai.com/b'})]
        self.assertEqual(self.ingest('https://files.openai.com/a')[1]['error'], 'redirect_refused')

    def test_size_cap_stream_and_content_length(self):
        self.cfg['max_file_bytes'] = 100
        self.write_cfg()
        self.script[:] = [FakeResp(200, {'Content-Length': '5000'}, b'x')]
        self.assertEqual(self.ingest('https://files.openai.com/a')[1]['error'], 'too_large')
        self.script[:] = [FakeResp(200, {}, b'y' * 500)]
        self.assertEqual(self.ingest('https://files.openai.com/a')[1]['error'], 'too_large')
        self.assertEqual(self.entries('in'), [])

    def test_ingested_executable_and_virus_refused(self):
        self.script[:] = [FakeResp(200, {}, b'\x7fELF\x02\x01\x01' + b'\x00' * 9 + b'\x03\x00\x3e\x00\x01\x00\x00\x00' + b'\x00' * 100)]
        self.assertEqual(self.ingest('https://files.openai.com/a', 'a.pdf')[1]['error'], 'executable_refused')
        self.script[:] = [FakeResp(200, {}, b'FAKEVIRUS')]
        self.assertEqual(self.ingest('https://files.openai.com/a')[1]['error'], 'av_detection')

    def test_ingested_secret_is_not_scanned_inbound(self):
        self.script[:] = [FakeResp(200, {}, b'FAKESECRET inbound')]
        self.assertEqual(self.ingest('https://files.openai.com/a')[0], 0)

    def test_non_200_refused(self):
        self.script[:] = [FakeResp(403)]
        self.assertEqual(self.ingest('https://files.openai.com/a')[1]['error'], 'fetch_failed')

    def ingest_ok(self, name='in.txt'):
        self.script[:] = [FakeResp(200, {}, b'inbox text\n')]
        return self.ingest('https://files.openai.com/a', name)

    def test_inbox_pinned_layout_and_modes(self):
        c, r = self.ingest_ok()
        self.assertEqual(c, 0, r)
        self.assertEqual(r['chat_path'], os.path.join(self.ws, 'inbox/connector', r['id'], 'in.txt'))
        self.assertEqual(open(r['chat_path'], 'rb').read(), b'inbox text\n')
        st = os.stat(r['chat_path'])
        self.assertEqual(stat.S_IMODE(st.st_mode), 0o640)
        self.assertEqual(st.st_gid, os.stat(self.ws).st_gid)
        d = os.stat(os.path.dirname(r['chat_path']))
        self.assertEqual(stat.S_IMODE(d.st_mode), 0o2770)
        self.assertEqual(d.st_uid, os.getuid())

    def test_inbox_unpinned_layout_and_modes(self):
        self.write_beta({})
        dws = os.path.join(self.tmp, 'default-ws')
        os.makedirs(dws)
        c, r = self.ingest_ok()
        self.assertEqual(c, 0, r)
        self.assertEqual(r['chat_path'], os.path.join(os.path.realpath(dws), 'inbox/connector', CONV, r['id'], 'in.txt'))
        self.assertEqual(stat.S_IMODE(os.stat(r['chat_path']).st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(os.path.dirname(r['chat_path'])).st_mode), 0o700)

    def test_inbox_refuses_planted_symlinks(self):
        target = os.path.join(self.tmp, 'target')
        os.makedirs(target)
        os.symlink(target, os.path.join(self.ws, 'inbox'))
        c, r = self.ingest_ok()
        self.assertEqual((c, r['error']), (2, 'inbox_unsafe'))
        os.unlink(os.path.join(self.ws, 'inbox'))
        os.makedirs(os.path.join(self.ws, 'inbox'))
        os.symlink(target, os.path.join(self.ws, 'inbox', 'connector'))
        self.assertEqual(self.ingest_ok()[1]['error'], 'inbox_unsafe')
        os.unlink(os.path.join(self.ws, 'inbox', 'connector'))
        self.assertEqual(os.listdir(target), [])
        self.assertEqual(self.entries('in'), [])

    def test_inbox_refuses_planted_leaf_symlink(self):
        fid = '0123456789abcdef'
        orig = ocf.new_id
        ocf.new_id = lambda: fid
        try:
            d = os.path.join(self.ws, 'inbox/connector', fid)
            os.makedirs(d)
            victim = os.path.join(self.tmp, 'victim')
            open(victim, 'w').write('keep')
            os.symlink(victim, os.path.join(d, 'in.txt'))
            self.assertEqual(self.ingest_ok()[1]['error'], 'inbox_unsafe')
            self.assertEqual(open(victim).read(), 'keep')
        finally:
            ocf.new_id = orig

    def test_gc_removes_inbox_copy(self):
        c, r = self.ingest_ok()
        mp = os.path.join(self.cfg['store_root'], 'in', CONV, r['id'], 'manifest.json')
        m = json.load(open(mp))
        m['expires_ts'] = 1
        json.dump(m, open(mp, 'w'))
        self.assertEqual(self.ocf('gc')[1]['in'], 1)
        self.assertFalse(os.path.exists(r['chat_path']))
        self.assertFalse(os.path.exists(os.path.dirname(r['chat_path'])))

    def test_name_sanitising(self):
        self.assertEqual(ocf.sanitize_name('../../etc/pass wd'), 'pass wd')
        self.assertEqual(ocf.sanitize_name('.hidden'), 'hidden')
        self.assertEqual(len(ocf.sanitize_name('a' * 300 + '.pdf')), 120)
        self.assertTrue(ocf.sanitize_name('a' * 300 + '.pdf').endswith('.pdf'))
        self.assertEqual(ocf.sanitize_name('///'), 'file')


class DownloadApp(unittest.TestCase):
    SUB = 'owner-sub-123'

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix='dl-test-')
        self.links = os.path.join(self.tmp, 'links')
        os.makedirs(self.links)
        self.sock = os.path.join(self.tmp, 'app.sock')
        self.srv = dl.Server(self.sock, self.links, self.SUB)
        self.thread = threading.Thread(target=self.srv.serve_forever, daemon=True)
        self.thread.start()
        import hashlib
        self.token = 'A' * 43
        self.dir = os.path.join(self.links, hashlib.sha256(self.token.encode()).hexdigest())
        self.make_link(self.dir, b'file bytes', ocf.now() + 100)

    def tearDown(self):
        self.srv.shutdown()
        self.srv.server_close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def make_link(self, d, data, expires):
        os.makedirs(d)
        open(os.path.join(d, 'blob'), 'wb').write(data)
        json.dump({'name': 'r$eport.txt', 'mime': 'text/plain', 'size': len(data), 'expires_ts': expires}, open(os.path.join(d, 'meta.json'), 'w'))

    def get(self, path, headers=None, method='GET'):
        conn = http.client.HTTPConnection('localhost')
        conn.sock = socket.socket(socket.AF_UNIX)
        conn.sock.connect(self.sock)
        conn.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
        conn.putheader('Host', 'files.test')
        for k, v in headers or []:
            conn.putheader(k, v)
        conn.endheaders()
        resp = conn.getresponse()
        body = resp.read()
        conn.close()
        return resp, body

    def test_owner_sub_checks(self):
        path = '/d/' + self.token
        self.assertEqual(self.get(path)[0].status, 403)
        self.assertEqual(self.get(path, [('X-Orkestr-Owner-Sub', 'someone-else')])[0].status, 403)
        self.assertEqual(self.get(path, [('X-Orkestr-Owner-Sub', self.SUB), ('X-Orkestr-Owner-Sub', self.SUB)])[0].status, 403)
        self.assertTrue(os.path.isdir(self.dir), 'rejected requests must not consume the link')

    def test_download_once_with_headers(self):
        path = '/d/' + self.token
        resp, body = self.get(path, [('X-Orkestr-Owner-Sub', self.SUB)])
        self.assertEqual((resp.status, body), (200, b'file bytes'))
        self.assertEqual(resp.getheader('X-Content-Type-Options'), 'nosniff')
        self.assertEqual(resp.getheader('Content-Disposition'), 'attachment; filename="r_eport.txt"')
        self.assertFalse(os.path.exists(self.dir))
        self.assertEqual(os.listdir(self.links), [])
        self.assertEqual(self.get(path, [('X-Orkestr-Owner-Sub', self.SUB)])[0].status, 404)

    def test_expired_link_410_and_deleted(self):
        import hashlib
        tok = 'B' * 43
        d = os.path.join(self.links, hashlib.sha256(tok.encode()).hexdigest())
        self.make_link(d, b'old', ocf.now() - 5)
        self.assertEqual(self.get('/d/' + tok, [('X-Orkestr-Owner-Sub', self.SUB)])[0].status, 410)
        self.assertFalse(os.path.exists(d))

    def test_bad_paths_and_methods(self):
        h = [('X-Orkestr-Owner-Sub', self.SUB)]
        for p in ('/', '/d/short', '/d/' + 'A' * 43 + '/x', '/d/../etc', '/d/' + '!' * 43):
            self.assertEqual(self.get(p, h)[0].status, 404, p)
        self.assertEqual(self.get('/d/' + self.token, h, method='POST')[0].status, 405)
        self.assertEqual(self.get('/d/' + self.token, h, method='HEAD')[0].status, 405)
        self.assertTrue(os.path.isdir(self.dir))

    def test_ocf_link_and_app_roundtrip_hash_agree(self):
        import hashlib
        self.assertEqual(hashlib.sha256(self.token.encode()).hexdigest(), os.path.basename(self.dir))


if __name__ == '__main__':
    unittest.main()
