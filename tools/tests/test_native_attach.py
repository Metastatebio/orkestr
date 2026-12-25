"""Offline checks for the native attach client against a fake loopback server."""
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import queue
import signal
import subprocess
import tempfile
import threading
import time
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location(
    'native_attach', Path(__file__).resolve().parents[1] / 'native_attach.py')
ATTACH = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ATTACH)
SESSION, HOLD, CHAT = ATTACH.SESSION, ATTACH.HOLD, ATTACH.CHAT

CONVERSATION = 'c0ffee00-0000-4000-8000-000000000003'
NATIVE_ID = 'bbbbbbbb-0000-4000-8000-000000000020'
SESSION_ID = 'aaaaaaaa-0000-4000-8000-000000000010'
RUN_ID = 'cccccccc-0000-4000-8000-000000000030'
WINDOW_ID = '5ca1ab1e-0000-4000-8000-000000000004'
MESSAGE_ID = '11111111-0000-4000-8000-000000000011'
EVENT_ID = '22222222-0000-4000-8000-000000000022'
SECRET = 'fixture-owner-password-7f3a'
ORIGIN = 'https://orkestr.example.test'
CONV = f'/api/v2/conversations/{CONVERSATION}'
SELF_PID = 31337
SETTINGS = ('{"theme":"dark","skipDangerousModePermissionPrompt":true,'
            '"env":{"DISABLE_AUTOUPDATER":"1","DISABLE_UPDATES":"1"}}')
PLAN = {
    'executor_uid': 986, 'executor_gid': 980, 'workspace': '/fixture/workspace',
    'native': '/fixture/native-assets/native', 'output': '/fixture/release//',
    'managed_host': {'environment': {'CODEX_HOME': '/fixture/codex-home', 'HOME': '/fixture/exec-home',
                                     'PATH': '/usr/bin', 'TERM': 'dumb'},
                     'environment_files': ['/fixture/business.env']},
    'conversation_workspaces': {CONVERSATION: {'path': '/fixture/chat-workspace'}},
    'claude': {'executable': '/fixture/claude', 'account': '/fixture/account', 'home': '/fixture/home',
               'temporary': '/fixture/tmp', 'workspace': '/fixture/claude-workspace',
               'managed_host': {'environment': {'HOME': '/fixture/home', 'TMPDIR': '/fixture/tmp', 'PATH': '/usr/bin',
                                                'LANG': 'C.UTF-8', 'CLAUDE_CONFIG_DIR': '/early'}}},
}
ENV_FILE = ("# comment\nexport GOG_ACCOUNT=acct\nQUOTED=\"a b\"\r\nCRLF=x\r\n  single='q'  \nEMPTY=\nlone=\"\n"
            "9BAD=1\nexport  SPACED = no\nPATH=/env/file\n")
NATIVE = {'sessionId': SESSION_ID, 'provider': 'claude', 'nativeSessionId': NATIVE_ID, 'generation': 17,
          'state': 'ready', 'latestRun': None, 'activeRuns': []}
PREFIX = ['--target', '4242', '--mount']
EXECUTOR = ['--', 'setpriv', '--reuid=986', '--regid=980', '--init-groups', '--no-new-privs', '--', 'env', '-i']
# What the command-line client's buildNativeLaunch returns for the same inputs.
CLAUDE_ARGS = [*PREFIX, '--wdns=/fixture/claude-workspace', *EXECUTOR,
               'HOME=/fixture/home', 'TMPDIR=/fixture/tmp', 'PATH=/usr/bin', 'LANG=C.UTF-8',
               'CLAUDE_CONFIG_DIR=/fixture/account', 'CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1', 'DISABLE_AUTOUPDATER=1',
               'DISABLE_UPDATES=1', 'ANTHROPIC_MODEL=opus', 'CLAUDE_CODE_EFFORT_LEVEL=high', 'TERM=xterm-256color',
               'COLUMNS=120', '/fixture/claude', '--resume', NATIVE_ID, '--dangerously-skip-permissions',
               '--settings', SETTINGS]
CLAUDE_DEFAULT_ARGS = ['--target', '77', '--mount', '--wdns=/w', '--', 'setpriv', '--reuid=5', '--regid=980',
                       '--init-groups', '--no-new-privs', '--', 'env', '-i', 'HOME=/fixture/home', 'TMPDIR=undefined',
                       'PATH=/usr/bin:/bin', 'LANG=C.UTF-8', 'CLAUDE_CONFIG_DIR=/fixture/account',
                       'CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1', 'DISABLE_AUTOUPDATER=1', 'DISABLE_UPDATES=1',
                       '/fixture/claude', '--resume', NATIVE_ID, '--dangerously-skip-permissions', '--settings', SETTINGS]
CODEX_ARGS = [*PREFIX, '--wdns=/fixture/chat-workspace', *EXECUTOR,
              'GOG_ACCOUNT=acct', 'single=q', 'EMPTY=', 'lone=', 'PATH=/usr/bin', 'CODEX_HOME=/fixture/codex-home',
              'HOME=/fixture/exec-home', 'TERM=xterm', '/fixture/release/package/native',
              '--dangerously-bypass-approvals-and-sandbox', 'resume', NATIVE_ID]
PASSWD = 'root:x:0:0:root:/root:/bin/bash\nexec:x:986:980::/home/exec:/bin/false\n'


class FakeV2(http.server.BaseHTTPRequestHandler):
    routes = {}
    calls = []

    def log_message(self, *_):
        pass

    def _handle(self):
        length = int(self.headers.get('Content-Length') or 0)
        raw = self.rfile.read(length) if length else b''
        body = json.loads(raw) if raw else None
        key = f'{self.command} {self.path}'
        FakeV2.calls.append({'key': key, 'headers': {k.lower(): v for k, v in self.headers.items()},
                             'body': body, 'raw': raw})
        route = FakeV2.routes.get(key)
        route = route(body) if callable(route) else route
        route = route or {'status': 404, 'json': {'code': 'not_found'}}
        data = b'' if route.get('json') is None else json.dumps(route['json']).encode()
        self.send_response(route.get('status', 200))
        for name, value in route.get('headers', []):
            self.send_header(name, value)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_DELETE = _handle


class Out(io.StringIO):
    def isatty(self):
        return False


class Stdin:
    def __init__(self, tty=True):
        self.tty, self.lines = tty, queue.Queue()

    def isatty(self):
        return self.tty

    def readline(self):
        line = self.lines.get()
        return '' if line is None else line


class Child:
    def __init__(self, argv, lifetime=0.15, ignore_term=False):
        self.argv, self.signals, self.ignore_term = argv, [], ignore_term
        self.done, self.returncode = threading.Event(), None
        if lifetime is not None:
            timer = threading.Timer(lifetime, self.exit, (0,))
            timer.daemon = True
            timer.start()

    def exit(self, code):
        if self.returncode is None:
            self.returncode = code
        self.done.set()

    def wait(self, timeout=None):
        if not self.done.wait(timeout):
            raise subprocess.TimeoutExpired(self.argv, timeout)
        return self.returncode

    def poll(self):
        return self.returncode if self.done.is_set() else None

    def send_signal(self, signum):
        self.signals.append(signum)
        if signum == signal.SIGKILL or (signum == signal.SIGTERM and not self.ignore_term):
            self.exit(-signum)


def held(idle=True, **extra):
    return {'json': {'conversation_id': CONVERSATION, 'held': True, 'native_idle': idle, **extra}}


def sequence(*responses):
    """A route answering with each response once, then with the last one."""
    remaining = list(responses)

    def route(body):
        response = remaining.pop(0) if len(remaining) > 1 else remaining[0]
        return response(body) if callable(response) else response
    return route


class Base(unittest.TestCase):
    def setUp(self):
        FakeV2.calls = []
        FakeV2.routes = self.base_routes()
        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), FakeV2)
        threading.Thread(target=self.server.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.dir = Path(temporary.name)
        self.holds, self.proc, self.audit = self.dir / 'holds', self.dir / 'proc', self.dir / 'audit.jsonl'
        self.proc.mkdir()
        self.write('service.json', {'origin': ORIGIN, 'loopback_url': f'http://127.0.0.1:{self.server.server_port}'})
        self.write('owner.json', {'username': 'owner', 'password': SECRET})
        self.write('native.json', {'core_db': '/fixture/core.sqlite3', 'plan': str(self.dir / 'plan-{source12}.json'),
                                   'hold_dir': str(self.holds), 'audit_log': str(self.audit),
                                   'namespace_unit': 'orkestr-v2-fixture.service'})
        self.write('plan-0123456789ab.json', PLAN)
        self.env = {'ORKESTR_V2_ADAPTER_CONFIG': str(self.dir / 'service.json'),
                    'ORKESTR_V2_OWNER_CREDENTIALS': str(self.dir / 'owner.json'),
                    'ORKESTR_V2_NATIVE_ATTACH_CONFIG': str(self.dir / 'native.json'),
                    'TERM': 'xterm-256color', 'COLUMNS': '120'}
        self.commands, self.spawned, self.killed, self.forbidden = [], [], [], []
        self.alive = set()
        self.runs = []
        self.binding_state = 'ready'
        self.child_options = {}

    def tearDown(self):
        self.assertEqual(self.forbidden, [], 'a test read a deployment path')

    def base_routes(self):
        return {
            'POST /api/v2/browser/session': lambda body: (
                {'json': {'csrf_token': 'csrf-1'}, 'headers': [('Set-Cookie', 'orkestr_v2=s1; Path=/api/v2; HttpOnly')]}
                if body == {'username': 'owner', 'password': SECRET} else {'status': 401, 'json': {'code': 'bad_login'}}),
            'DELETE /api/v2/browser/session': {'status': 204},
            f'GET {CONV}/settings': {'json': {'conversation_id': CONVERSATION, 'provider': 'claude', 'model': 'opus',
                                              'reasoning_effort': 'high'}},
            f'GET {CONV}/execution': {'json': {'conversation_id': CONVERSATION, 'phase': 'idle'}},
            'GET /api/v2/health': {'json': {'features': ['native_attach_hold_v1'],
                                            'build': {'source_commit': '0123456789abcdef'}}},
            f'GET {CONV}/window': {'json': {'conversation_id': CONVERSATION, 'window_id': WINDOW_ID, 'state': 'closed',
                                            'generation': 4}},
            f'GET {CONV}/native-attach': held(),
        }

    def write(self, name, value):
        path = self.dir / name
        path.write_text(value if isinstance(value, str) else json.dumps(value))
        return path

    def read(self, path):
        path = str(path)
        if path.startswith(('/etc/orkestr', '/var/lib/orkestr')):
            self.forbidden.append(path)
            raise FileNotFoundError(path)
        if path == '/etc/passwd':
            return PASSWD
        if path == '/fixture/business.env':
            return ENV_FILE
        return SESSION.read_text(path)

    def run_command(self, argv, timeout):
        self.commands.append(list(argv))
        if argv[:2] == ['systemctl', 'show']:
            return 0, '4242\n', ''
        if argv[0] == 'sqlite3' and 'FROM session_bindings' in argv[-1]:
            return 0, json.dumps([{'id': SESSION_ID, 'provider_kind': 'claude', 'native_session_id': NATIVE_ID,
                                   'generation': 17, 'state': self.binding_state}]), ''
        if argv[0] == 'sqlite3' and 'FROM production_runs' in argv[-1]:
            return 0, json.dumps(self.runs), ''
        return 127, '', 'unexpected command'

    def spawn(self, argv):
        child = Child(argv, **self.child_options)
        self.spawned.append(child)
        return child

    def kill(self, pid, signum):
        self.killed.append((pid, signum))
        if pid not in self.alive:
            raise ProcessLookupError(pid)
        if signum == signal.SIGTERM:
            self.alive.discard(pid)

    def proc_entry(self, pid, argv, uid=0):
        entry = self.proc / str(pid)
        entry.mkdir()
        (entry / 'cmdline').write_bytes('\0'.join(argv).encode() + b'\0')
        (entry / 'status').write_text(f'Name:\tx\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n')

    def context(self, **overrides):
        values = {'env': self.env, 'stdin': Stdin(), 'stdout': Out(), 'stderr': Out(), 'uid': 0, 'pid': SELF_PID,
                  'read_file': self.read, 'run': self.run_command, 'spawn': self.spawn, 'kill': self.kill,
                  'sleep': lambda ms: None, 'proc_root': str(self.proc), 'renew_ms': 20, 'kill_grace_ms': 50,
                  'poll_wait': lambda event, ms: event.wait(0.01)}
        values.update(overrides)
        return ATTACH.Context(**values)

    def attach(self, *argv, **overrides):
        ctx = self.context(**overrides)
        code = ATTACH.main(list(argv), ctx)
        return code, ctx.stdout.getvalue(), ctx.stderr.getvalue()

    def keys(self):
        return [call['key'] for call in FakeV2.calls]

    def hold_file(self):
        return self.holds / f'{CONVERSATION}.json'

    def ended_file(self):
        return self.holds / f'{CONVERSATION}.ended.json'

    def audit_lines(self):
        return [json.loads(line) for line in self.audit.read_text().splitlines()]

    def assert_no_secret(self, *texts):
        for text in texts:
            self.assertNotIn(SECRET, text)
        for command in self.commands + [child.argv for child in self.spawned]:
            self.assertNotIn(SECRET, ' '.join(command))


class TargetAndConfigTests(Base):
    def test_target_must_be_a_conversation_uuid(self):
        for argv in (['--conversation', 'Crawler Engine', '--print'], ['--print']):
            code, _, err = self.attach(*argv)
            self.assertEqual((code, err), (1, 'v2_attach_conversation_invalid: --conversation needs a V2 conversation UUID\n'))
        code, _, err = self.attach('Crawler Engine', '--print')
        self.assertEqual(code, 1)
        self.assertTrue(err.startswith('v2_attach_usage: '))
        self.assertEqual(FakeV2.calls, [])
        code, out, _ = self.attach('--conversation', f' {CONVERSATION.upper()} ', '--print')
        self.assertEqual(code, 0)
        self.assertTrue(out.startswith(f'v2-chat conversation={CONVERSATION} provider=claude'))

    def test_api_base_must_be_loopback_and_the_login_goes_nowhere_else(self):
        for bad in ('http://10.0.0.5:19822', 'https://127.0.0.1:19822', 'http://127.0.0.1', 'http://127.0.0.1:80',
                    'http://localhost.example.test:1', 'ftp://127.0.0.1:21', 'not a url', 'http://127.0.0.1:99999'):
            self.write('service.json', {'origin': ORIGIN, 'loopback_url': bad})
            code, _, err = self.attach('--conversation', CONVERSATION, '--print')
            self.assertEqual(code, 1, bad)
            self.assertTrue(err.startswith('v2_attach_config_invalid: V2 API base'), (bad, err))
        self.write('service.json', {'origin': ORIGIN, 'loopback_url': 'http://127.0.0.1:1'})
        self.env['ORKESTR_V2_API_BASE'] = 'http://192.0.2.1:19822'
        code, _, err = self.attach('--conversation', CONVERSATION, '--json')
        self.assertEqual(code, 1)
        self.assertIn('loopback', err)
        self.assertEqual(FakeV2.calls, [])
        self.assertEqual(SESSION.loopback_api_base('http://[::1]:5/x'), 'http://[::1]:5')
        self.assertEqual(SESSION.loopback_api_base('http://LOCALHOST:7'), 'http://localhost:7')
        self.assertEqual(SESSION.canonical_origin('https://Orkestr.Example.test:443/'), 'https://orkestr.example.test')
        with self.assertRaises(SESSION.AttachError):
            SESSION.canonical_origin('https://orkestr.example.test/app')

    def test_environment_stands_in_for_a_missing_adapter_config(self):
        del self.env['ORKESTR_V2_ADAPTER_CONFIG']
        code, out, err = self.attach('--conversation', CONVERSATION, '--print',
                                     '--adapter-config', str(self.dir / 'missing.json'))
        self.assertEqual((code, err), (1, f"v2_attach_config_missing: V2 adapter config not found: {self.dir / 'missing.json'}\n"))
        self.env.update(ORKESTR_V2_ORIGIN=ORIGIN, ORKESTR_V2_API_BASE=f'http://localhost:{self.server.server_port}')
        code, out, err = self.attach('--conversation', CONVERSATION, '--print',
                                     '--adapter-config', str(self.dir / 'missing.json'))
        self.assertEqual(code, 0, err)
        self.assertEqual(FakeV2.calls[0]['headers']['host'], 'orkestr.example.test')

    def test_login_file_errors_never_show_its_content(self):
        owner = str(self.dir / 'owner.json')

        def denied(path):
            if str(path) == owner:
                raise PermissionError(13, 'Permission denied', path)
            return self.read(path)
        cases = [
            ({'read_file': denied}, f'v2_attach_root_required: V2 owner login ({owner}) is readable by root only; '
                                    'run: sudo orkestr attach ...\n'),
        ]
        for overrides, expected in cases:
            code, out, err = self.attach('--conversation', CONVERSATION, '--print', **overrides)
            self.assertEqual((code, err), (1, expected))
        self.write('owner.json', '{"username": "owner", "password": "' + SECRET + '"')
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual((code, err), (1, f'v2_attach_config_invalid: V2 owner login is not a JSON object: {owner}\n'))
        self.write('owner.json', {'username': 'owner', 'secret': SECRET})
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual((code, err), (1, f'v2_attach_config_invalid: {owner} holds no owner username/password\n'))
        os.unlink(owner)
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual((code, err), (1, f'v2_attach_config_missing: V2 owner login not found: {owner}\n'))
        self.assertEqual(FakeV2.calls, [])
        login = SESSION.OwnerLogin('owner', SECRET)
        self.assertNotIn(SECRET, repr(login) + repr(SESSION.OwnerSession(
            {'origin': ORIGIN, 'api_base': 'http://127.0.0.1:1'}, login)))

    def test_durations_and_history(self):
        cases = {'90': 90000, '1.5': 1500, '2m': 120000, '500ms': 500, '1h': 3600000, '3 s': 0, 'abc': 0, '-3': 0, '': 0}
        self.assertEqual({value: ATTACH.parse_duration_ms(value) for value in cases}, cases)
        self.assertEqual([ATTACH.parse_history(v) for v in ('3', '500', '-1', '', '7x', '0')], [3, 100, 1, 1, 7, 0])


class DescribeTests(Base):
    def setUp(self):
        super().setUp()
        self.binding_state = 'busy'
        self.runs = [{'id': RUN_ID, 'state': 'running', 'binding_generation': 17, 'role': 'deep'}]
        self.proc_entry(4242, ['claude', '--resume', NATIVE_ID], uid=986)
        self.write('plan-0123456789ab.json', {'executor_uid': 0, 'claude': {
            'executable': '/fixture/claude', 'account': '/fixture/account', 'home': '/fixture/home',
            'temporary': '/fixture/tmp', 'workspace': '/fixture/workspace'}})

    def test_print_names_the_agent_and_native_launch_and_hides_the_login(self):
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual(code, 0, err)
        chat, native = out.rstrip('\n').split('\n')
        self.assertEqual(chat, f'v2-chat conversation={CONVERSATION} provider=claude model=opus effort=high '
                               f'web={ORIGIN}/#conversation/{CONVERSATION}')
        self.assertEqual(native, f'v2-native provider=claude session={NATIVE_ID} binding={SESSION_ID}/g17 state=busy '
                                 f'latest_run={RUN_ID}(running) in_use="v2-run {RUN_ID} (running); pid 4242 (claude)" '
                                 f'user=root cwd=/fixture/workspace command="/fixture/claude --resume {NATIVE_ID} '
                                 '--dangerously-skip-permissions" native_attach=available')
        self.assertEqual(self.keys(), ['POST /api/v2/browser/session', f'GET {CONV}/settings', f'GET {CONV}/execution',
                                       'GET /api/v2/health', 'DELETE /api/v2/browser/session'])
        sign_in, settings, delete = FakeV2.calls[0], FakeV2.calls[1], FakeV2.calls[-1]
        self.assertEqual((sign_in['headers']['origin'], sign_in['headers']['host']), (ORIGIN, 'orkestr.example.test'))
        self.assertEqual(sign_in['raw'], ('{"username":"owner","password":"%s"}' % SECRET).encode())
        self.assertEqual(settings['headers']['cookie'], 'orkestr_v2=s1')
        self.assertNotIn('x-orkestr-csrf', settings['headers'])
        self.assertEqual(delete['headers']['x-orkestr-csrf'], 'csrf-1')
        self.assertEqual(self.commands[0][:4], ['sqlite3', '-readonly', '-json', 'file:/fixture/core.sqlite3?mode=ro'])
        self.assertEqual(self.commands[0][4], 'SELECT id, provider_kind, native_session_id, generation, state FROM '
                         f"session_bindings WHERE conversation_id='{CONVERSATION}' AND role='deep' AND deep_slot=0 "
                         "AND state<>'retired' ORDER BY rowid DESC LIMIT 1")
        self.assertEqual(self.commands[1][4], 'SELECT id, state, binding_generation, role FROM production_runs WHERE '
                         f"conversation_id='{CONVERSATION}' AND (session_id='{SESSION_ID}' OR "
                         f"native_session_id='{NATIVE_ID}') ORDER BY rowid DESC LIMIT 5")
        self.assertEqual(self.spawned, [])
        self.assert_no_secret(out, err)

    def test_json_reports_the_target_and_the_launch_plan(self):
        FakeV2.routes['GET /api/v2/health'] = {'json': {'build': {'source_commit': '0123456789abcdef'}}}
        code, out, err = self.attach('--conversation', CONVERSATION, '--json')
        self.assertEqual(code, 0, err)
        payload = json.loads(out)
        self.assertEqual({key: payload[key] for key in ('ok', 'attachKind', 'threadId', 'conversationId', 'provider',
                                                         'phase', 'web')},
                         {'ok': True, 'attachKind': 'v2-owner-chat', 'threadId': None, 'conversationId': CONVERSATION,
                          'provider': 'claude', 'phase': 'idle', 'web': f'{ORIGIN}/#conversation/{CONVERSATION}'})
        native = payload['native']
        self.assertEqual(native['launch'], {
            'user': 'root', 'cwd': '/fixture/workspace',
            'env': {'HOME': '/fixture/home', 'TMPDIR': '/fixture/tmp', 'CLAUDE_CONFIG_DIR': '/fixture/account'},
            'argv': ['/fixture/claude', '--resume', NATIVE_ID, '--dangerously-skip-permissions']})
        self.assertEqual((native['available'], native['holdSupported'], native['hold'], native['generation']),
                         (True, False, None, 17))
        self.assertEqual(native['inUse'], [f'v2-run {RUN_ID} (running)', 'pid 4242 (claude)'])
        self.assert_no_secret(out, err)

    def test_codex_launch_description(self):
        native = {**NATIVE, 'provider': 'codex'}
        self.assertEqual(HOLD.native_launch({**PLAN}, CONVERSATION, native, self.read), {
            'user': 'exec', 'cwd': '/fixture/chat-workspace',
            'env': {'HOME': '/fixture/exec-home', 'CODEX_HOME': '/fixture/codex-home'},
            'argv': ['/fixture/release/package/native', '--dangerously-bypass-approvals-and-sandbox', 'resume', NATIVE_ID]})
        self.assertEqual(HOLD.format_native_line({'available': False, 'holdSupported': False,
                                                  'reason': 'V2 has no Deep session for this conversation yet'}),
                         'v2-native unavailable: V2 has no Deep session for this conversation yet\n')


class LaunchTests(Base):
    def test_launch_argv_matches_the_command_line_client(self):
        claude = HOLD.build_native_launch(PLAN, NATIVE, CONVERSATION, {'model': 'opus', 'reasoning_effort': 'high'},
                                          4242, {'TERM': 'xterm-256color', 'COLUMNS': '120', 'LANG': 'xx', 'LINES': ''})
        self.assertEqual((claude['command'], claude['args']), ('nsenter', CLAUDE_ARGS))
        bare = {**PLAN, 'uid': 5, 'claude': {'executable': '/fixture/claude', 'account': '/fixture/account',
                                             'home': '/fixture/home', 'workspace': '/w'}}
        del bare['executor_uid']
        defaults = HOLD.build_native_launch(bare, NATIVE, CONVERSATION, {'model': ' ', 'reasoning_effort': 'xhigh'}, 77, {})
        self.assertEqual(defaults['args'], CLAUDE_DEFAULT_ARGS)
        codex = HOLD.build_native_launch(PLAN, {**NATIVE, 'provider': 'codex'}, CONVERSATION, {}, 4242,
                                         {'TERM': 'xterm'}, self.read)
        self.assertEqual(codex['args'], CODEX_ARGS)
        self.assertEqual(codex['describe']['envKeys'],
                         ['CODEX_HOME', 'EMPTY', 'GOG_ACCOUNT', 'HOME', 'PATH', 'TERM', 'lone', 'single'])
        self.assertEqual(HOLD.parse_environment_file(ENV_FILE),
                         {'GOG_ACCOUNT': 'acct', 'single': 'q', 'EMPTY': '', 'lone': '', 'PATH': '/env/file'})
        for plan, native, pid, message in (
                (PLAN, NATIVE, 0, 'V2 service is not running'),
                ({**PLAN, 'executor_uid': 0}, NATIVE, 4242, 'plan names no executor identity'),
                (PLAN, {**NATIVE, 'provider': 'gemini'}, 4242, 'unknown provider gemini'),
                (None, NATIVE, 4242, 'no selected plan or native session')):
            with self.assertRaises(SESSION.AttachError) as caught:
                HOLD.build_native_launch(plan, native, CONVERSATION, {}, pid, {})
            self.assertIn(message, str(caught.exception))
            self.assertEqual(caught.exception.code, 'v2_native_launch_unavailable')


class NativeAttachTests(Base):
    def test_attach_holds_drains_opens_renews_and_hands_back(self):
        seen = {}

        def first_read(body):
            seen.setdefault('hold_at_first_read', self.hold_file().exists())
            return {'json': {'conversation_id': CONVERSATION, 'held': False}}
        running = {'json': {'conversation_id': CONVERSATION, 'phase': 'running', 'run_id': 'r1'}}
        idle = {'json': {'conversation_id': CONVERSATION, 'phase': 'idle'}}
        FakeV2.routes[f'GET {CONV}/native-attach'] = sequence(first_read, held(False), held())
        FakeV2.routes[f'GET {CONV}/execution'] = sequence(idle, running, running, idle)

        def spawn(argv):
            record = json.loads(self.hold_file().read_text())
            seen['record_at_open'] = record
            return self.spawn(argv)
        order = []
        originals = {name: getattr(HOLD, name) for name in ('acquire_hold', 'renew_hold', 'release_hold')}

        def tracking(name):
            def call(*args, **kwargs):
                order.append(name)
                return originals[name](*args, **kwargs)
            return call
        with mock.patch.multiple(HOLD, **{name: tracking(name) for name in originals}):
            code, out, err = self.attach('--conversation', CONVERSATION, spawn=spawn)
        self.assertEqual(code, 0, err)
        self.assertEqual(seen['hold_at_first_read'], True, 'the hold is written before the server is asked')
        self.assertEqual([child.argv for child in self.spawned], [['nsenter', *CLAUDE_ARGS]])
        self.assertIn(['systemctl', 'show', '-p', 'MainPID', '--value', 'orkestr-v2-fixture.service'], self.commands)
        self.assertEqual((order[0], order[-1], order.count('release_hold')), ('acquire_hold', 'release_hold', 1))
        self.assertGreaterEqual(order.count('renew_hold'), 4, order)
        record = seen['record_at_open']
        self.assertEqual({key: record[key] for key in ('format', 'conversation_id', 'session_id', 'native_session_id',
                                                       'provider', 'binding_generation', 'holder_pid')},
                         {'format': 'orkestr-native-attach-hold-v1', 'conversation_id': CONVERSATION,
                          'session_id': SESSION_ID, 'native_session_id': NATIVE_ID, 'provider': 'claude',
                          'binding_generation': 17, 'holder_pid': SELF_PID})
        self.assertEqual(record['expires_at_ms'] - record['renewed_at_ms'], HOLD.TTL_MS)
        self.assertFalse(self.hold_file().exists())
        ended = json.loads(self.ended_file().read_text())
        self.assertEqual((ended['reason'], ended['native_session_id'], ended['started_at_ms']),
                         ('exited', NATIVE_ID, record['acquired_at_ms']))
        self.assertEqual(self.ended_file().stat().st_mode & 0o777, 0o400)
        [audit] = self.audit_lines()
        self.assertEqual({key: audit[key] for key in ('opened', 'exit_code', 'thread_id', 'reason', 'holder_pid')},
                         {'opened': True, 'exit_code': 0, 'thread_id': None, 'reason': 'exited', 'holder_pid': SELF_PID})
        self.assertIn('Waiting for V2 to confirm the hold...', err)
        self.assertIn('V2 is still working on this chat (running, window closed); waiting for it to finish...', err)
        self.assertIn(f'Opening the claude session {NATIVE_ID} of {CONVERSATION}', err)
        self.assertIn('Handed back to V2 at ', err)
        self.assertGreaterEqual(self.keys().count('GET /api/v2/health'), 2, 'the watchdog asks the server')
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')
        self.assert_no_secret(out, err)

    def test_drain_timeout_releases_without_opening(self):
        clock = [1_000_000]
        FakeV2.routes[f'GET {CONV}/native-attach'] = held(False)
        code, out, err = self.attach('--conversation', CONVERSATION, '--timeout', '10', now=lambda: clock[0],
                                     sleep=lambda ms: clock.__setitem__(0, clock[0] + ms))
        self.assertEqual(code, 1)
        self.assertTrue(err.endswith('v2_native_attach_timeout: V2 did not become idle in time; nothing was opened, '
                                     'the hold is released\n'), err)
        self.assertEqual(self.spawned, [])
        self.assertFalse(self.hold_file().exists())
        self.assertFalse(self.ended_file().exists(), 'nothing was opened, so no note for the next run')
        [audit] = self.audit_lines()
        self.assertEqual((audit['opened'], audit['reason']), (False, 'v2_native_attach_timeout'))
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')

    def test_interrupt_sends_the_guarded_owner_stop_only_once_held(self):
        order = []
        running = {'json': {'conversation_id': CONVERSATION, 'phase': 'running', 'run_id': 'r1', 'revision': 7,
                            'control_revision': 2}}
        idle = {'json': {'conversation_id': CONVERSATION, 'phase': 'idle'}}
        reads = [{'json': {'held': False}}, held(False), held()]

        def hold_read(body):
            response = reads.pop(0) if len(reads) > 1 else reads[0]
            order.append('held' if response['json']['held'] else 'not-yet-held')
            return response

        def stop(body):
            order.append('stop')
            return {'status': 202, 'json': {}}
        for interrupt in (False, True):
            order.clear()
            reads[:] = [{'json': {'held': False}}, held(False), held()]
            FakeV2.calls = []
            FakeV2.routes.update({f'GET {CONV}/native-attach': hold_read, f'POST {CONV}/stop': stop,
                                  f'GET {CONV}/execution': sequence(idle, running, running, idle)})
            argv = ['--conversation', CONVERSATION] + (['--interrupt'] if interrupt else [])
            code, out, err = self.attach(*argv)
            self.assertEqual(code, 0, err)
            stops = [call['body'] for call in FakeV2.calls if call['key'] == f'POST {CONV}/stop']
            if not interrupt:
                self.assertEqual(stops, [])
                continue
            self.assertEqual(order[:4], ['not-yet-held', 'held', 'stop', 'held'])
            [body] = stops
            self.assertEqual(list(body), ['run_id', 'expected_revision', 'request_key', 'expected_control_revision'])
            self.assertEqual((body['run_id'], body['expected_revision'], body['expected_control_revision']), ('r1', 7, 2))
            self.assertRegex(body['request_key'], r'^cli-attach-interrupt-[0-9a-f-]{36}$')
            self.assertIn('Stopping V2 run r1 (owner Stop during the hold; queued messages stay queued).', err)

    def test_guarded_stop_body_follows_the_execution_revision(self):
        sent = []

        class Session:
            def call(self, method, path, body=None):
                sent.append(body)
                return SESSION.Reply(409, {}, {})
        notes = []
        target = {'conversation_id': CONVERSATION}
        ATTACH.guarded_stop(Session(), target, {'execution': {'run_id': 'r2'}}, notes.append)
        ATTACH.guarded_stop(Session(), target, {'execution': {'run_id': 'r3', 'revision': None,
                                                              'conversation_revision': None}}, notes.append)
        ATTACH.guarded_stop(Session(), target, {'execution': {}}, notes.append)
        self.assertEqual([list(body) for body in sent], [['run_id', 'request_key'],
                                                         ['run_id', 'expected_revision', 'request_key']])
        self.assertIsNone(sent[1]['expected_revision'])
        self.assertEqual(notes[0], 'Owner Stop refused (HTTP 409); waiting for the run to finish instead.\n')

    def test_another_terminal_or_process_is_refused_unless_takeover(self):
        now = ATTACH.now_ms()
        self.holds.mkdir()
        foreign = {'format': HOLD.HOLD_FORMAT, 'conversation_id': CONVERSATION, 'session_id': SESSION_ID,
                   'native_session_id': NATIVE_ID, 'provider': 'claude', 'binding_generation': 17, 'holder_pid': 777,
                   'acquired_at_ms': now, 'renewed_at_ms': now, 'expires_at_ms': now + HOLD.TTL_MS}
        HOLD.write_atomic(str(self.hold_file()), foreign)
        self.proc_entry(777, ['node', '/opt/orkestr/current/apps/cli/bin/orkestr-oss.js', 'attach', '132'])
        self.alive.add(777)
        code, out, err = self.attach('--conversation', CONVERSATION)
        self.assertEqual(code, 1)
        self.assertIn("v2_native_attached_elsewhere: this chat's claude session is already open in another terminal "
                      '(pid 777, since ', err)
        self.assertEqual(json.loads(self.hold_file().read_text())['holder_pid'], 777)
        self.assertEqual((self.spawned, [k for k in self.killed if k[1] == signal.SIGTERM]), ([], []))
        code, out, err = self.attach('--conversation', CONVERSATION, '--takeover')
        self.assertEqual(code, 0, err)
        self.assertIn((777, signal.SIGTERM), self.killed)
        self.assertEqual(len(self.spawned), 1)
        self.assertFalse(self.hold_file().exists())

        os.unlink(self.audit)
        self.proc_entry(5151, ['claude', '--resume', NATIVE_ID], uid=986)
        self.spawned.clear()
        code, out, err = self.attach('--conversation', CONVERSATION)
        self.assertEqual(code, 1)
        self.assertIn(f'v2_native_open_elsewhere: the claude session {NATIVE_ID} is open in another process '
                      '(pid 5151 claude); rerun with --takeover to close it', err)
        self.assertEqual(self.spawned, [])
        self.assertFalse(self.hold_file().exists())
        self.assertEqual([line['opened'] for line in self.audit_lines()], [False])
        code, out, err = self.attach('--conversation', CONVERSATION, '--takeover')
        self.assertEqual(code, 0, err)
        self.assertIn((5151, signal.SIGTERM), self.killed)

    def test_attach_processes_and_stale_records(self):
        self.proc_entry(9, ['python3', '-I', '-S', '-B', '/srv/orkestr/tools/native_attach.py', '--conversation', 'x'])
        self.proc_entry(10, ['python3', '/srv/orkestr/tools/native_attach.py'], uid=995)
        self.proc_entry(11, ['sleep', '100'])
        self.proc_entry(12, ['node', '/opt/orkestr/current/apps/cli/bin/orkestr-oss.js', 'attach', '132'])
        self.assertEqual([HOLD.is_attach_process(pid, str(self.proc)) for pid in (9, 10, 11, 12, 13)],
                         [True, False, False, True, False])
        clock = [2_000_000]
        signalled = []
        directory = str(self.holds)
        HOLD.acquire_hold(directory, NATIVE, CONVERSATION, lambda: clock[0], lambda ms: None, self_pid=700,
                          kill=lambda pid, sig: None, is_attach=lambda pid: True)
        fresh = HOLD.acquire_hold(directory, NATIVE, CONVERSATION, lambda: clock[0], lambda ms: None, self_pid=701,
                                  takeover=True, kill=lambda pid, sig: signalled.append(sig) if sig else None,
                                  is_attach=lambda pid: False)
        self.assertEqual((fresh['holder_pid'], signalled), (701, []))

    def test_a_lost_hold_closes_the_session(self):
        self.child_options = {'lifetime': 2.0}

        def spawn(argv):
            timer = threading.Timer(0.05, os.unlink, (self.hold_file(),))
            timer.daemon = True
            timer.start()
            return self.spawn(argv)
        code, out, err = self.attach('--conversation', CONVERSATION, spawn=spawn)
        self.assertEqual(code, 0, err)
        self.assertEqual(self.spawned[0].signals, [signal.SIGTERM])
        self.assertIn('The hold was taken over or removed; closing this terminal session so V2 stays the only writer.', err)
        self.assertEqual(self.audit_lines()[0]['exit_code'], 128)

    def test_the_server_dropping_the_hold_closes_with_sigterm_then_sigkill(self):
        self.child_options = {'lifetime': 5.0, 'ignore_term': True}
        state = {'open': False}
        FakeV2.routes[f'GET {CONV}/native-attach'] = lambda body: (
            {'json': {'held': False}} if state['open'] else held())

        def spawn(argv):
            state['open'] = True
            return self.spawn(argv)
        code, out, err = self.attach('--conversation', CONVERSATION, spawn=spawn)
        self.assertEqual(code, 0, err)
        self.assertEqual(self.spawned[0].signals, [signal.SIGTERM, signal.SIGKILL])
        self.assertIn('The V2 server does not report the hold any more', err)

    def test_the_server_reporting_its_own_native_process_closes_the_session(self):
        self.child_options = {'lifetime': 2.0}
        state = {'open': False}
        FakeV2.routes[f'GET {CONV}/native-attach'] = lambda body: held(not state['open'])

        def spawn(argv):
            state['open'] = True
            return self.spawn(argv)
        code, out, err = self.attach('--conversation', CONVERSATION, spawn=spawn)
        self.assertEqual(code, 0, err)
        self.assertEqual(self.spawned[0].signals[:1], [signal.SIGTERM])
        self.assertIn('V2 reports its own window or native process for this chat while you are attached', err)


class SessionCleanupTests(Base):
    def test_session_is_deleted_on_errors(self):
        FakeV2.routes[f'GET {CONV}/settings'] = {'status': 404, 'json': {'code': 'not_found'}}
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual((code, err), (1, f'v2_attach_conversation_not_found: V2 has no conversation {CONVERSATION}\n'))
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')

        FakeV2.routes = self.base_routes()
        FakeV2.routes['GET /api/v2/health'] = {'json': {'features': ['message_author']}}
        FakeV2.calls = []
        code, out, err = self.attach('--conversation', CONVERSATION)
        self.assertEqual(code, 1)
        self.assertTrue(err.startswith(f'v2_native_attach_unavailable: opening the claude session {NATIVE_ID} needs '
                                       'the V2 native-attach hold'), err)
        self.assertIn(f'orkestr attach --conversation {CONVERSATION} --chat', err)
        self.assertFalse(self.holds.exists())
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')

        FakeV2.routes = self.base_routes()
        FakeV2.calls = []
        code, out, err = self.attach('--conversation', CONVERSATION, uid=1000)
        self.assertEqual((code, err), (1, 'v2_attach_root_required: opening a V2 native session needs root: '
                                          'sudo orkestr attach ...\n'))
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')
        self.assertFalse(self.holds.exists())

        FakeV2.calls = []
        for argv in (['--conversation', CONVERSATION], ['--conversation', CONVERSATION, '--chat']):
            code, out, err = self.attach(*argv, stdin=Stdin(tty=False))
            self.assertEqual(code, 1)
            self.assertTrue(err.startswith('v2_attach_tty_required: '))
        self.assertEqual(FakeV2.calls, [])

    def test_a_rejected_login_leaves_no_session(self):
        self.write('owner.json', {'username': 'owner', 'password': 'wrong-password'})
        code, out, err = self.attach('--conversation', CONVERSATION, '--print')
        self.assertEqual((code, err), (1, 'v2_login_failed: V2 owner sign-in answered HTTP 401 (bad_login)\n'))
        self.assertEqual(self.keys(), ['POST /api/v2/browser/session'])

    def test_sigterm_during_the_drain_releases_the_hold_and_deletes_the_session(self):
        before = signal.getsignal(signal.SIGTERM)
        FakeV2.routes[f'GET {CONV}/native-attach'] = held(False)
        sleeps = []

        def sleep(ms):
            sleeps.append(ms)
            if len(sleeps) == 2:
                signal.getsignal(signal.SIGTERM)(signal.SIGTERM, None)
        code, out, err = self.attach('--conversation', CONVERSATION, sleep=sleep)
        self.assertEqual(code, 128 + signal.SIGTERM)
        self.assertTrue(err.endswith('v2_attach_signalled: received SIGTERM; the hold, if any, is released\n'), err)
        self.assertFalse(self.hold_file().exists())
        [audit] = self.audit_lines()
        self.assertEqual((audit['reason'], audit['opened']), ('v2_attach_signalled', False))
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')
        self.assertIs(signal.getsignal(signal.SIGTERM), before)


    def test_sigterm_inside_a_server_call_is_not_swallowed(self):
        # The signal lands while the drain waits on a server reply, inside the broad
        # `except Exception` of the HTTP helper; it must still end the run (a takeover
        # from another terminal sends exactly this).
        FakeV2.routes[f'GET {CONV}/native-attach'] = held(False)

        def window(body):
            os.kill(os.getpid(), signal.SIGTERM)
            time.sleep(0.2)
            return {'json': {'state': 'active'}}
        FakeV2.routes[f'GET {CONV}/window'] = window
        clock = [1_000_000]
        code, out, err = self.attach('--conversation', CONVERSATION, '--timeout', '10', now=lambda: clock[0],
                                     sleep=lambda ms: clock.__setitem__(0, clock[0] + ms))
        self.assertEqual(code, 128 + signal.SIGTERM, err)
        self.assertTrue(err.endswith('v2_attach_signalled: received SIGTERM; the hold, if any, is released\n'), err)
        self.assertEqual(self.spawned, [])
        self.assertFalse(self.hold_file().exists())
        [audit] = self.audit_lines()
        self.assertEqual((audit['reason'], audit['opened']), ('v2_attach_signalled', False))
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')

    def test_abbreviated_flags_are_refused(self):
        for argv in (['--conv', CONVERSATION], ['--conversation', CONVERSATION, '--p'],
                     ['--conversation', CONVERSATION, '--take']):
            code, out, err = self.attach(*argv)
            self.assertEqual(code, 1, argv)
            self.assertIn('v2_attach_usage', err)
            self.assertEqual(self.spawned, [])


class HoldRecordTests(Base):
    def test_hold_lifecycle(self):
        directory = str(self.holds)
        clock = [1_000_000]
        now = lambda: clock[0]
        alive = {111, 222}

        def kill(pid, signum):
            if pid not in alive:
                raise ProcessLookupError(pid)
            if signum == signal.SIGTERM:
                alive.discard(pid)
        common = {'now': now, 'sleep': lambda ms: None, 'kill': kill, 'is_attach': lambda pid: pid in alive}
        first = HOLD.acquire_hold(directory, NATIVE, CONVERSATION, self_pid=111, **common)
        self.assertEqual((first['format'], first['expires_at_ms']), (HOLD.HOLD_FORMAT, clock[0] + HOLD.TTL_MS))
        self.assertTrue(HOLD.read_hold(directory, CONVERSATION, clock[0])['live'])
        self.assertEqual(self.hold_file().stat().st_mode & 0o777, 0o400)
        with self.assertRaisesRegex(SESSION.AttachError, r'v2_native_attached_elsewhere: .*pid 111'):
            HOLD.acquire_hold(directory, NATIVE, CONVERSATION, self_pid=222, **common)
        clock[0] += 30_000
        self.assertTrue(HOLD.renew_hold(directory, first, now))
        self.assertEqual(HOLD.read_hold(directory, CONVERSATION, clock[0])['expires_at_ms'], clock[0] + HOLD.TTL_MS)
        clock[0] += HOLD.TTL_MS + 1
        self.assertFalse(HOLD.read_hold(directory, CONVERSATION, clock[0])['live'], 'a dead terminal lapses')
        second = HOLD.acquire_hold(directory, NATIVE, CONVERSATION, self_pid=222, **common)
        self.assertFalse(HOLD.renew_hold(directory, first, now), 'the old terminal lost the hold')
        third = HOLD.acquire_hold(directory, NATIVE, CONVERSATION, self_pid=333, takeover=True, **common)
        self.assertNotIn(222, alive)
        HOLD.release_hold(directory, second, now, audit_log=str(self.audit))
        self.assertEqual(HOLD.read_hold(directory, CONVERSATION, clock[0])['holder_pid'], 333)
        ended = HOLD.release_hold(directory, third, now, audit_log=str(self.audit), reason='exited')
        self.assertIsNone(HOLD.read_hold(directory, CONVERSATION, clock[0]))
        self.assertEqual(json.loads(self.ended_file().read_text())['native_session_id'], NATIVE_ID)
        self.assertEqual(list(json.loads(self.ended_file().read_text())),
                         ['format', 'conversation_id', 'native_session_id', 'started_at_ms', 'ended_at_ms', 'reason'])
        self.assertEqual(ended['started_at_ms'], third['acquired_at_ms'])
        self.assertEqual(len(self.audit_lines()), 2)
        self.assertEqual(self.audit.stat().st_mode & 0o777, 0o600)
        with self.assertRaises(SESSION.AttachError):
            HOLD.hold_paths(directory, CONVERSATION.upper())

    def test_server_hold_view(self):
        def session(health, hold):
            class Fake:
                def call(self, method, path, body=None):
                    if isinstance(health, Exception):
                        raise health
                    return SESSION.Reply(*(health if path == '/api/v2/health' else hold), {})
            return Fake()
        target = {'conversation_id': CONVERSATION}
        feature = (200, {'features': ['native_attach_hold_v1']})
        view = ATTACH.server_hold_view
        self.assertEqual(view(session(feature, (200, {'held': True, 'native_idle': True, 'max_age_deadline_ms': 99})), target),
                         {'state': 'held', 'native_idle': True, 'max_age_deadline_ms': 99})
        self.assertIsNone(view(session(feature, (200, {'held': True, 'native_idle': None})), target)['native_idle'])
        self.assertEqual([view(session(*pair), target)['state'] for pair in (
            (feature, (200, {'held': False})), (feature, (404, {'code': 'native_attach_unconfigured'})),
            ((200, {'features': []}), (200, {'held': True})), ((503, None), (503, None)))],
            ['not_held', 'not_held', 'not_held', 'unknown'])
        self.assertEqual(view(session(ConnectionRefusedError(), None), target)['state'], 'unknown')


class ChatTests(Base):
    def chat_routes(self):
        state = {'admitted': False}
        stdin = Stdin()
        update = {'payload_removed': False, 'final_answer': True, 'observed_at_ms': 0}
        FakeV2.routes.update({
            f'GET {CONV}/execution': {'json': {'conversation_id': CONVERSATION, 'phase': 'running'}},
            f'GET {CONV}/updates?before_sequence=9007199254740991&limit=1': {'json': {
                'conversation_id': CONVERSATION, 'updates': [{**update, 'payload_id': 'p0', 'sequence': 10}],
                'next_after_sequence': None}},
            f'GET {CONV}/payloads/p0': {'json': {'text': 'earlier answer'}},
            f'POST {CONV}/messages': {'status': 202, 'json': {'message_id': MESSAGE_ID, 'event_id': EVENT_ID,
                                                             'sequence': 11, 'status': 'accepted'}},
            f'GET {CONV}/window': {'json': {'window_id': WINDOW_ID, 'conversation_id': CONVERSATION, 'generation': 4,
                                            'state': 'active'}},
            f'POST {CONV}/window': lambda body: (state.update(admitted=True) or {'status': 201, 'json': {
                'status': {'window_id': WINDOW_ID, 'conversation_id': CONVERSATION, 'generation': 4, 'state': 'active'},
                'input_message_id': body['input_message_id'], 'request_key': body['request_key']}}),
            f'GET {CONV}/updates?after_sequence=10&limit=100': lambda body: {'json': {
                'conversation_id': CONVERSATION, 'next_after_sequence': None,
                'updates': [{**update, 'payload_id': 'p1', 'sequence': 12}] if state['admitted'] else []}},
            f'GET {CONV}/updates?after_sequence=12&limit=100': {'json': {
                'conversation_id': CONVERSATION, 'updates': [], 'next_after_sequence': None}},
            f'GET {CONV}/payloads/p1': lambda body: (stdin.lines.put(None) or {'json': {'text': 'the answer\n\n'}}),
        })
        return stdin

    def test_owner_chat_sends_an_owner_message_and_streams_the_answer(self):
        stdin = self.chat_routes()
        stdin.lines.put('hello agent\n')
        code, out, err = self.attach('--conversation', CONVERSATION, '--chat', stdin=stdin)
        self.assertEqual(code, 0, err)
        [message] = [call for call in FakeV2.calls if call['key'] == f'POST {CONV}/messages']
        self.assertEqual((message['body']['author'], message['body']['text']), ('owner', 'hello agent'))
        self.assertRegex(message['body']['client_message_id'], r'^cli-attach-[0-9a-f-]{36}$')
        [admit] = [call for call in FakeV2.calls if call['key'] == f'POST {CONV}/window']
        self.assertEqual((admit['body']['window_id'], admit['body']['predecessor_window_id'],
                          admit['body']['expected_generation'], admit['body']['input_request_key']),
                         (WINDOW_ID, None, 4, message['body']['client_message_id']))
        self.assertEqual(admit['headers']['x-orkestr-csrf'], 'csrf-1')
        self.assertIn(f'Orkestr V2 chat (conversation {CONVERSATION})\nAgent: claude/opus (effort high), currently running.', out)
        self.assertIn('-- claude/opus (earlier) answer 00:00:00Z\nearlier answer\n', out)
        self.assertIn('Sent. Added to the running turn.', out)
        self.assertIn('-- claude/opus answer 00:00:00Z\nthe answer\n\n', out)
        self.assertEqual(self.keys()[-1], 'DELETE /api/v2/browser/session')
        self.assert_no_secret(out, err)

    def test_read_only_watch_sends_nothing(self):
        self.chat_routes()
        FakeV2.routes[f'GET {CONV}/updates?after_sequence=10&limit=100'] = {'json': {
            'conversation_id': CONVERSATION, 'next_after_sequence': None,
            'updates': [{'payload_id': 'p2', 'sequence': 11, 'final_answer': False, 'observed_at_ms': 3_723_000}]}}
        FakeV2.routes[f'GET {CONV}/updates?after_sequence=11&limit=100'] = {'json': {
            'conversation_id': CONVERSATION, 'updates': [], 'next_after_sequence': None}}
        FakeV2.routes[f'GET {CONV}/payloads/p2'] = {'json': {'text': 'working on it'}}
        clock = [5_000_000]
        code, out, err = self.attach('--conversation', CONVERSATION, '--read-only', '--timeout', '1', '--history', '0',
                                     stdin=Stdin(tty=False), now=lambda: clock[0],
                                     poll_wait=lambda event, ms: clock.__setitem__(0, clock[0] + ms))
        self.assertEqual(code, 0, err)
        self.assertIn('Read-only: watching run updates; nothing you type is sent. Ctrl-C leaves.', out)
        self.assertNotIn('earlier answer', out)
        self.assertIn('-- claude/opus update 01:02:03Z\nworking on it\n', out)
        self.assertFalse([key for key in self.keys() if key.startswith('POST') and 'browser/session' not in key])

    def test_window_admission_follows_the_composer_rules(self):
        windows = [(200, {'window_id': WINDOW_ID, 'conversation_id': CONVERSATION, 'generation': 7, 'state': 'retiring'}),
                   (200, {'window_id': WINDOW_ID, 'conversation_id': CONVERSATION, 'generation': 7, 'state': 'closed'}),
                   (200, {'window_id': WINDOW_ID, 'conversation_id': CONVERSATION, 'generation': 8, 'state': 'closed'})]
        admits, notices = [], []

        class Session:
            def call(self, method, path, body=None):
                if path.endswith('/messages'):
                    return SESSION.Reply(202, {'message_id': MESSAGE_ID, 'event_id': EVENT_ID, 'sequence': 3}, {})
                if method == 'GET':
                    return SESSION.Reply(*windows.pop(0), {})
                admits.append(body)
                if len(admits) == 1:
                    return SESSION.Reply(409, {'code': 'window_conflict'}, {})
                return SESSION.Reply(202, {'conversation_id': CONVERSATION, 'request_key': body['request_key'],
                                           'input_message_id': body['input_message_id'], 'state': 'queued',
                                           'position': 2}, {})
        result = CHAT.send_owner_message(Session(), {'conversation_id': CONVERSATION}, 'hi', lambda ms: None,
                                         notify=notices.append, now=lambda: 0)
        self.assertEqual(result, {'ok': True, 'messageId': MESSAGE_ID, 'notice': 'Sent. Queued (position 2).'})
        self.assertEqual(notices, ['Saved. Waiting for the current work to settle...'])
        self.assertEqual([(a['predecessor_window_id'], a['window_id'], a['expected_generation']) for a in admits],
                         [(WINDOW_ID, None, 7), (WINDOW_ID, None, 8)])
        self.assertNotEqual(admits[0]['request_key'], admits[1]['request_key'])
        self.assertEqual(admits[0]['input_request_key'], admits[1]['input_request_key'])

        class Refused:
            def call(self, method, path, body=None):
                return SESSION.Reply(413, {'message': 'too long'}, {})
        self.assertEqual(CHAT.send_owner_message(Refused(), {'conversation_id': CONVERSATION}, 'x', lambda ms: None),
                         {'ok': False, 'notice': 'Not sent: too long'})


if __name__ == '__main__':
    unittest.main()
