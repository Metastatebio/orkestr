"""Offline checks for the thin orkestr CLI against a fake V2 API."""
import contextlib
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location('orkestr_cli', TOOLS / 'orkestr_cli.py')
CLI = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CLI)

CONVERSATION = '00000000-0000-4000-8000-000000000001'
GRANT = 'cd' * 32
TOKEN = 'ef' * 32


class FakeV2(http.server.BaseHTTPRequestHandler):
    calls = []
    redirect_status = None
    redirect_location = '/redirect-target'

    def log_message(self, *_):
        pass

    def _reply(self, status, body):
        raw = json.dumps(body).encode()
        self.send_response(status)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _redirect(self):
        self.send_response(self.redirect_status)
        self.send_header('Location', self.redirect_location)
        self.end_headers()

    def do_GET(self):
        FakeV2.calls.append(('GET', self.path, dict(self.headers), None))
        if self.path == f'/api/v2/conversations/{CONVERSATION}/desktops':
            if self.redirect_status:
                return self._redirect()
            if self.headers.get('X-Orkestr-Desktop-Grant') != GRANT:
                return self._reply(401, {'code': 'unauthorized'})
            return self._reply(200, {'desktops': [{'slug': 'synthetic-desk', 'state': 'idle'}]})
        return self._reply(404, {'code': 'not_found'})

    def do_POST(self):
        length = int(self.headers.get('Content-Length') or 0)
        body = json.loads(self.rfile.read(length) or b'null')
        FakeV2.calls.append(('POST', self.path, dict(self.headers), body))
        if self.path == f'/api/v2/conversations/{CONVERSATION}/posts':
            if self.redirect_status:
                return self._redirect()
            if self.headers.get('Authorization') != f'Bearer {TOKEN}':
                return self._reply(401, {'code': 'unauthorized'})
            return self._reply(201, {'id': 'post-1', 'request_key': body['request_key']})
        return self._reply(404, {'code': 'not_found'})


def run_cli(argv, **kwargs):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = CLI.main(argv, **kwargs)
    return code, out.getvalue(), err.getvalue()


def last_json(text):
    return json.loads(text.strip().splitlines()[-1])


class ThinCliTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), FakeV2)
        cls.thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.thread.start()
        cls.url = f'http://127.0.0.1:{cls.server.server_address[1]}'

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def setUp(self):
        FakeV2.calls = []
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def private_file(self, name, value, mode=0o600):
        path = Path(self.tmp.name) / name
        path.write_text(value)
        path.chmod(mode)
        return str(path)

    def test_every_delegated_switch_execs_its_tool_isolated(self):
        seen = []
        for switch, tool in CLI.DELEGATES.items():
            target = TOOLS / tool
            if not target.is_file():
                code, _, err = run_cli([switch, '--help'], exec_fn=lambda c, e: seen.append(c) or 0)
                self.assertEqual((code, last_json(err)['code']), (2, 'tool_missing'))
                continue
            code, _, _ = run_cli([switch, '--conversation', CONVERSATION, 'list'],
                                 exec_fn=lambda c, e: seen.append((c, e['PYTHONDONTWRITEBYTECODE'])) or 0)
            self.assertEqual(code, 0)
            command, bytecode = seen[-1]
            self.assertEqual(command[1:5], ['-I', '-S', '-B', str(target)])
            self.assertEqual(command[5:], ['--conversation', CONVERSATION, 'list'])
            self.assertEqual(bytecode, '1')

    def test_retired_commands_name_a_replacement(self):
        for names, (replacement, _note) in CLI.RETIRED.items():
            for name in names:
                code, out, err = run_cli([name, 'anything'])
                self.assertEqual(code, CLI.RETIRED_EXIT, name)
                self.assertEqual(out, '')
                refusal = last_json(err)
                self.assertEqual((refusal['code'], refusal['command'], refusal['replacement']),
                                 ('v1_cli_retired', name, replacement))

    def test_sanitizer_fails_closed(self):
        code, _, err = run_cli(['sanitizer', 'check', '--text', 'x'])
        self.assertEqual((code, last_json(err)['code']), (2, 'sanitizer_unavailable'))

    def test_command_map_has_one_row_per_name(self):
        rows = CLI.command_map()
        names = [row['command'] for row in rows]
        self.assertEqual(len(names), len(set(names)))
        delegated_or_native = {r['command'] for r in rows if r['status'] == 'v2'}
        self.assertTrue({'attach', 'whereiam', 'post', 'desk', 'timer', 'ask'} <= delegated_or_native)

    def test_whereiam_lists_granted_desks(self):
        grant = self.private_file('grant', GRANT)
        code, out, err = run_cli(['whereiam', '--v2-url', self.url, '--conversation', CONVERSATION, '--grant-file', grant])
        self.assertEqual(code, 0, err)
        result = json.loads(out)['result']
        self.assertEqual(result['conversation'], CONVERSATION)
        self.assertEqual(result['desktops']['desktops'][0]['slug'], 'synthetic-desk')
        self.assertNotIn(GRANT, out + err)

    def test_native_commands_refuse_redirects_at_the_core_endpoint(self):
        grant = self.private_file('grant', GRANT)
        credential = self.private_file('credential', TOKEN)
        common = ['--v2-url', self.url, '--conversation', CONVERSATION]
        commands = (
            ('GET', 'desktops', ['whereiam', *common, '--grant-file', grant]),
            ('POST', 'posts', ['post', *common, '--credential-file', credential,
                               '--author', 'agent', '--text', 'Synthetic update']),
        )
        for status, location in ((302, '/redirect-target'), (307, '/redirect-target'),
                                 (302, 'http://[::1')):
            for method, route, argv in commands:
                with self.subTest(status=status, method=method, location=location):
                    FakeV2.calls.clear()
                    with patch.multiple(FakeV2, redirect_status=status, redirect_location=location):
                        code, out, err = run_cli(argv)
                    self.assertEqual([(call[0], call[1]) for call in FakeV2.calls],
                                     [(method, f'/api/v2/conversations/{CONVERSATION}/{route}')])
                    self.assertEqual(code, 2)
                    self.assertEqual(out, '')
                    self.assertEqual(last_json(err), {'ok': False, 'code': 'unexpected_redirect',
                                                      'status': status})
                    self.assertNotIn(GRANT, err)
                    self.assertNotIn(TOKEN, err)

    def test_whereiam_reads_grant_variable_and_refuses_shared_file(self):
        code, out, _ = run_cli(['whereiam', '--v2-url', self.url, '--conversation', CONVERSATION],
                               environ={'ORKESTR_V2_DESKTOP_GRANT': GRANT})
        self.assertEqual(code, 0)
        shared = self.private_file('shared', GRANT, mode=0o644)
        code, _, err = run_cli(['whereiam', '--v2-url', self.url, '--conversation', CONVERSATION, '--grant-file', shared])
        self.assertEqual((code, last_json(err)['code']), (2, 'grant_file_must_be_private'))

    def test_whereiam_validates_conversation_and_url(self):
        for argv, expected in (
            (['whereiam', '--json'], 'invalid_base_url'),
            (['whereiam', '--v2-url', self.url, '--conversation', 'synthetic-thread'], 'invalid_conversation'),
            (['whereiam', '--v2-url', self.url + '/api', '--conversation', CONVERSATION], 'invalid_base_url'),
            (['whereiam', '--v2-url', self.url, '--conversation', '00000000-0000-0000-0000-000000000000'], 'invalid_conversation'),
        ):
            code, _, err = run_cli(argv, environ={})
            self.assertEqual((code, last_json(err)['code']), (2, expected), argv)

    def test_post_sends_bearer_from_private_file_only(self):
        credential = self.private_file('credential', TOKEN)
        code, out, err = run_cli(['post', '--v2-url', self.url, '--conversation', CONVERSATION,
                                  '--credential-file', credential, '--author', 'coordinator',
                                  '--text', 'Synthetic update', '--request-key', 'k-1', '--label', 'Coordinator'])
        self.assertEqual(code, 0, err)
        method, path, headers, body = FakeV2.calls[-1]
        self.assertEqual((method, path), ('POST', f'/api/v2/conversations/{CONVERSATION}/posts'))
        self.assertEqual(body, {'request_key': 'k-1', 'author': 'coordinator', 'text': 'Synthetic update', 'label': 'Coordinator'})
        self.assertEqual(json.loads(out)['result']['status'], 201)
        self.assertNotIn(TOKEN, out + err)

    def test_post_reads_stdin_and_text_file(self):
        credential = self.private_file('credential', TOKEN)
        base = ['post', '--v2-url', self.url, '--conversation', CONVERSATION, '--credential-file', credential, '--author', 'operator']
        code, _, _ = run_cli(base + ['--stdin'], stdin=io.StringIO('from stdin'))
        self.assertEqual((code, FakeV2.calls[-1][3]['text']), (0, 'from stdin'))
        text_file = self.private_file('text', 'from file')
        code, _, _ = run_cli(base + ['--text-file', text_file])
        self.assertEqual((code, FakeV2.calls[-1][3]['text']), (0, 'from file'))

    def test_post_refuses_ambiguous_or_malformed_arguments_before_sending(self):
        credential = self.private_file('credential', TOKEN)
        text_file = self.private_file('text', 'from file')
        base = ['post', '--v2-url', self.url, '--conversation', CONVERSATION,
                '--credential-file', credential, '--author', 'operator']
        for extra in (
            ['--text', 'inline', '--stdin'],
            ['--text-file', text_file, '--stdin'],
            ['--text', 'inline', '--text-file', text_file],
            ['--text=first', '--text=second'],
            ['--stdin', '--stdin'],
            ['--stdin=yes'],
            ['--conversation', CONVERSATION, '--text=repeat destination'],
            ['--text'],
            ['--text=misspelled option', '--lable', 'example'],
        ):
            with self.subTest(extra=extra):
                code, out, err = run_cli(base + extra, stdin=io.StringIO('from stdin'))
                self.assertEqual((code, out, last_json(err)['code']), (2, '', 'invalid_post_arguments'))
                self.assertEqual(FakeV2.calls, [])

    def test_post_accepts_a_literal_option_as_inline_text(self):
        credential = self.private_file('credential', TOKEN)
        base = ['post', f'--v2-url={self.url}', '--conversation', CONVERSATION,
                '--credential-file', credential, '--author', 'operator']
        for extra, expected in (
            (['--text=--stdin'], '--stdin'),
            (['--text', '--list-item'], '--list-item'),
            (['--text', '--author'], '--author'),
            (['--text', '--stdin'], '--stdin'),
            (['--text', '--label=literal', '--label', 'actual'], '--label=literal'),
        ):
            with self.subTest(extra=extra):
                code, _, err = run_cli(base + extra)
                self.assertEqual(code, 0, err)
                self.assertEqual(FakeV2.calls[-1][3]['text'], expected)

    def test_post_refuses_unreadable_text_without_printing_its_path(self):
        credential = self.private_file('credential', TOKEN)
        missing = str(Path(self.tmp.name) / 'missing-text')
        code, out, err = run_cli(['post', '--v2-url', self.url, '--conversation', CONVERSATION,
                                  '--credential-file', credential, '--author', 'operator', '--text-file', missing])
        self.assertEqual((code, out, last_json(err)['code']), (2, '', 'text_file_unreadable'))
        self.assertNotIn(missing, err)
        self.assertEqual(FakeV2.calls, [])

    def test_post_refusals(self):
        credential = self.private_file('credential', TOKEN)
        shared = self.private_file('shared', TOKEN, mode=0o640)
        short = self.private_file('short', 'abc')
        base = ['post', '--v2-url', self.url, '--conversation', CONVERSATION, '--author', 'agent', '--text', 'x']
        for extra, expected in (
            ([], 'credential_file_required'),
            (['--credential-file', shared], 'credential_file_must_be_private'),
            (['--credential-file', short], 'credential_invalid'),
            (['--credential-file', str(Path(self.tmp.name) / 'missing')], 'credential_file_must_be_private'),
        ):
            code, _, err = run_cli(base + extra)
            self.assertEqual((code, last_json(err)['code']), (2, expected), extra)
        code, _, err = run_cli(['post', '--v2-url', self.url, '--conversation', CONVERSATION, '--author', 'agent',
                                '--credential-file', credential, '--text', '   '])
        self.assertEqual((code, last_json(err)['code']), (2, 'text_required'))
        self.assertEqual(FakeV2.calls, [])

    def test_server_refusal_code_is_relayed(self):
        bad = self.private_file('credential', 'ab' * 32)
        code, _, err = run_cli(['post', '--v2-url', self.url, '--conversation', CONVERSATION, '--author', 'agent',
                                '--credential-file', bad, '--text', 'x'])
        refusal = last_json(err)
        self.assertEqual((code, refusal['code'], refusal['status']), (2, 'unauthorized', 401))

    def test_unreachable_server(self):
        grant = self.private_file('grant', GRANT)
        code, _, err = run_cli(['whereiam', '--v2-url', 'http://127.0.0.1:9', '--conversation', CONVERSATION, '--grant-file', grant])
        self.assertEqual((code, last_json(err)['code']), (2, 'unreachable'))


if __name__ == '__main__':
    unittest.main()
