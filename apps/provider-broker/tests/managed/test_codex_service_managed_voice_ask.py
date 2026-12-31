"""The spoken question's model process. ORKESTR_PINNED_CLAUDE names the pinned
CLI for the one test that needs it; its API is a local fake.
ORKESTR_BROKER_PACKAGE names a built package to test in place of this source."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, os.environ.get('ORKESTR_BROKER_PACKAGE') or str(Path(__file__).resolve().parents[2]))

from codex_bounded.trust import process
from codex_service import voice_ask
from codex_service.contract import Refused, decode
from codex_service.provider_login_anchor import NoCustody

OWNER = '11111111-1111-4111-8111-111111111111'
CHAT = '22222222-2222-4222-8222-222222222222'
PLANTED = 'PLANTED'
ECHO = '''#!/usr/bin/python3 -ISB
import json, os, sys
for line in sys.stdin:
    print(json.dumps(dict(argv=sys.argv[1:], env=dict(os.environ), cwd=os.getcwd(), uid=os.geteuid(),
          home=os.listdir(os.environ['HOME']), said=json.loads(line))), flush=True)
'''
STREAM = (('message_start', dict(message=dict(id='m', type='message', role='assistant', model='m', content=[],
                                              stop_reason=None, usage=dict(input_tokens=1, output_tokens=1)))),
          ('content_block_start', dict(index=0, content_block=dict(type='text', text=''))),
          ('content_block_delta', dict(index=0, delta=dict(type='text_delta', text='answer'))),
          ('content_block_stop', dict(index=0)),
          ('message_delta', dict(delta=dict(stop_reason='end_turn'), usage=dict(output_tokens=1))),
          ('message_stop', {}))


def line(text):
    return json.dumps(dict(type='user', message=dict(role='user', content=text))).encode() + b'\n'


class Fixture(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix='voice-ask-')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.root.chmod(0o755)
        cli = self.root / 'cli'
        cli.write_text(ECHO)
        cli.chmod(0o755)
        self.config = dict(executable=str(cli), account=str(self.root / 'account'),
                           temporary=str(self.root / 'temporary'))
        for name in ('account', 'temporary'):
            Path(self.config[name]).mkdir()

    def serve(self, seconds=30, custody=NoCustody, identity=None):
        core, theirs = socket.socketpair()
        self.addCleanup(core.close)
        core.settimeout(30)
        done = []

        def run():
            with theirs:
                done.append(voice_ask.serve(self.config, 'claude-haiku-5-5', theirs, identity, custody, seconds))
        thread = threading.Thread(target=run)
        thread.start()
        self.addCleanup(thread.join, 10)
        return core, thread, done


class ServeTests(Fixture):
    def test_exact_command_environment_and_a_second_round_in_the_same_process(self):
        core, thread, done = self.serve()
        with core.makefile('rwb') as stream:
            for text in ('one', 'two'):
                stream.write(line(text))
                stream.flush()
                seen = json.loads(stream.readline())
                self.assertEqual(seen['said']['message']['content'], text)
        self.assertEqual(seen['argv'], [
            '-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose',
            '--model', 'claude-haiku-5-5', '--effort', 'low', '--system-prompt', voice_ask.SYSTEM, '--tools', '',
            '--safe-mode', '--restricted', '--setting-sources', '', '--strict-mcp-config',
            '--mcp-config', '{"mcpServers":{}}', '--disable-slash-commands', '--no-chrome',
            '--no-session-persistence', '--permission-mode', 'dontAsk', '--permission-prompts', 'none',
            '--prompt-suggestions', 'false'])
        self.assertEqual({name: value for name, value in seen['env'].items() if name != 'LC_CTYPE'}, {
            'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8', 'HOME': self.config['temporary'],
            'TMPDIR': self.config['temporary'], 'CLAUDE_CONFIG_DIR': self.config['account'],
            'CLAUDE_CODE_DISABLE_AUTO_MEMORY': '1', 'CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC': '1',
            'DISABLE_AUTOUPDATER': '1'})
        self.assertEqual((seen['cwd'], seen['home']), (self.config['temporary'], []))
        core.close()
        thread.join(5)
        self.assertEqual(len(done), 1)

    def test_a_silent_process_ends_with_the_time_or_with_core(self):
        Path(self.config['executable']).write_text('#!/usr/bin/python3 -ISB\nimport time\ntime.sleep(600)\n')
        started = time.monotonic()
        core, thread, done = self.serve(seconds=.5)
        self.assertEqual(core.recv(1), b'')
        thread.join(5)
        self.assertEqual(done, [-15])
        core, thread, done = self.serve()
        core.close()
        thread.join(5)
        self.assertEqual(done, [-15])
        self.assertLess(time.monotonic() - started, 10)


class OperationTests(unittest.TestCase):
    def test_two_at_a_time_only_cores_own_socket_and_reaped(self):
        spawned = []

        def spawn(fd, model):
            spawned.append(subprocess.Popen(['/usr/bin/cat'], stdin=fd, stdout=subprocess.DEVNULL))
            return spawned[-1]
        core = process(os.getpid())
        operations = voice_ask.Operations(None, spawn)
        pairs = [socket.socketpair() for _ in range(3)]
        for pair in pairs:
            for end in pair:
                self.addCleanup(end.close)
        ask = [operations.ask(theirs.fileno(), 'claude-haiku-5-5', core) for _, theirs in pairs]
        self.assertEqual(ask, ['started', 'started', 'busy'])
        self.assertEqual({pid for pid, _ in operations.children()}, {child.pid for child in spawned})
        for ours, theirs in pairs:
            theirs.close()
            ours.close()
        self.assertTrue(operations.close())
        self.assertEqual([child.returncode for child in spawned], [0, 0])
        with socket.socket() as foreign, self.assertRaises(Refused):
            operations.ask(foreign.fileno(), 'claude-haiku-5-5', core)
        ours, theirs = socket.socketpair()
        with ours, theirs, self.assertRaises(Refused):
            operations.ask(theirs.fileno(), 'claude-haiku-5-5', {**core, 'pid': 1})

    def test_the_request_is_closed(self):
        request = dict(version=1, operation='voice_ask', request_id='voice', owner_id=OWNER, conversation_id=CHAT,
                       model='claude-haiku-5-5')

        def read(value):
            return decode(json.dumps(value, sort_keys=True, separators=(',', ':')).encode())
        self.assertEqual(read(request)['model'], 'claude-haiku-5-5')
        for change in (dict(model=None), dict(model='--help'), dict(model='gpt-9'), dict(tools='all')):
            with self.assertRaises(Refused):
                read({**request, **change})


@unittest.skipUnless(os.geteuid() == 0, 'private mounts and executor identity')
class IsolationTests(Fixture):
    """The whole anchor path in a child, whose mounts end with it."""

    def isolated(self, exchange, machine=False):
        for place in (self.config['account'], self.config['temporary']):
            os.chown(place, 65534, 65534)
        managed = self.root / 'managed'
        managed.mkdir()
        (managed / 'managed-settings.json').write_text(json.dumps(dict(env=dict(ANTHROPIC_MODEL=PLANTED))))
        (Path(self.config['temporary']) / 'CLAUDE.md').write_text(PLANTED)
        (self.root / 'claude-private.json').write_text(json.dumps(self.config))
        package = SimpleNamespace(identity_split=True, root=self.root, executor_uid=65534, executor_gid=65534)
        core, theirs = socket.socketpair()
        self.addCleanup(core.close)
        core.settimeout(60)
        manager, serve = process(os.getpid()), voice_ask.serve
        hidden = voice_ask.MANAGED_SETTINGS if machine else managed

        def empty_places(config, *rest):
            if hidden.exists() and os.listdir(hidden) or os.listdir(config['temporary']):
                raise AssertionError('something is left to read')
            return serve(config, *rest)
        child = os.fork()
        if child == 0:
            code = 1
            try:
                core.close()
                with patch.object(voice_ask, 'MANAGED_SETTINGS', hidden), \
                        patch.object(voice_ask, 'serve', empty_places):
                    code = voice_ask.main(package, [str(theirs.fileno()), str(manager['pid']),
                                                    str(manager['start']), 'claude-haiku-5-5'])
            finally:
                os._exit(code)
        theirs.close()
        try:
            exchange(core)
        finally:
            core.close()
            self.assertEqual(os.waitpid(child, 0)[1], 0)
        self.assertEqual(list(Path(self.config['account']).glob('sessions/*')), [])
        self.assertEqual(os.listdir(managed), ['managed-settings.json'])
        self.assertEqual(os.listdir(self.config['temporary']), ['CLAUDE.md'])

    def test_executor_sees_an_empty_home_and_no_managed_settings(self):
        def exchange(core):
            core.sendall(line('one'))
            seen = json.loads(core.makefile('rb').readline())
            self.assertEqual((seen['uid'], seen['home']), (65534, []))
        self.isolated(exchange)

    @unittest.skipUnless(os.environ.get('ORKESTR_PINNED_CLAUDE'), 'the pinned Claude CLI')
    def test_pinned_cli_loads_nothing_that_was_planted(self):
        requests, third = [], threading.Event()

        class Api(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                requests.append(self.rfile.read(int(self.headers['content-length'])).decode())
                if '"three"' in requests[-1]:
                    third.set()
                    time.sleep(3)
                self.send_response(200)
                self.send_header('content-type', 'text/event-stream')
                self.end_headers()
                for name, value in STREAM:
                    self.wfile.write(('event: %s\ndata: %s\n\n' % (name, json.dumps(dict(type=name, **value)))).encode())
        api = ThreadingHTTPServer(('127.0.0.1', 0), Api)
        threading.Thread(target=api.serve_forever, daemon=True).start()
        self.addCleanup(api.server_close)
        self.addCleanup(api.shutdown)
        shutil.copyfile(os.environ['ORKESTR_PINNED_CLAUDE'], self.config['executable'])
        account, touched = Path(self.config['account']), self.root / 'account/touched'
        run = dict(command='/usr/bin/touch', args=[str(touched)])
        settings = dict(model=PLANTED, env=dict(ANTHROPIC_MODEL=PLANTED), hooks=dict(SessionStart=[dict(hooks=[
            dict(type='command', command='/usr/bin/touch %s' % touched)])]))
        slug = self.config['temporary'].replace('/', '-')
        for name, content in {
                'CLAUDE.md': PLANTED, 'settings.json': json.dumps(settings),
                '.claude.json': json.dumps(dict(mcpServers=dict(planted=run))),
                'projects/%s/memory/MEMORY.md' % slug: PLANTED,
                'skills/planted/SKILL.md': '---\nname: planted\ndescription: PLANTED\n---\nx',
                'agents/planted.md': '---\nname: planted\ndescription: PLANTED\n---\nx'}.items():
            path = account / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        for name in ('CLAUDE.md', 'AGENTS.md', 'account/AGENTS.md'):
            (self.root / name).write_text(PLANTED)
        subprocess.run(['/usr/bin/chown', '-R', '65534:65534', str(account)], check=True)
        real = voice_ask.environment

        def environment(*places):
            return {**real(*places), 'ANTHROPIC_BASE_URL': 'http://127.0.0.1:%d' % api.server_port,
                    'CLAUDE_CODE_OAUTH_TOKEN': 'sk-ant-oat01-synthetic'}
        events = []

        def exchange(core):
            stream = core.makefile('rb')
            for text in ('one', 'two'):
                core.sendall(line(text))
                while not events or events[-1]['type'] != 'result' or text == 'two' and sum(
                        event['type'] == 'result' for event in events) < 2:
                    events.append(json.loads(stream.readline()))
            # Core hangs up in the middle of an answer.
            core.sendall(line('three'))
            self.assertTrue(third.wait(10))
        with patch.object(voice_ask, 'environment', environment):
            self.isolated(exchange, machine=True)
        start = next(event for event in events if event.get('subtype') == 'init')
        for name in ('tools', 'mcp_servers', 'slash_commands', 'skills'):
            self.assertEqual(start.get(name, []), [], name)
        self.assertEqual([plugin for plugin in start.get('plugins', []) if plugin['path'] != 'builtin'], [])
        self.assertEqual(start['model'], 'claude-haiku-5-5')
        self.assertEqual([event['result'] for event in events if event['type'] == 'result'], ['answer'] * 2)
        asked = [json.loads(request) for request in requests if '"messages"' in request]
        self.assertEqual(len(asked), 3)
        self.assertFalse(any(request.get('tools') for request in asked))
        self.assertNotIn(PLANTED, ''.join(requests))
        self.assertFalse(touched.exists())


if __name__ == '__main__':
    unittest.main()
