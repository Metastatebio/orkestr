"""ORK-985: grant tools refuse any 3xx from Core before reading its target (synthetic server)."""
import contextlib
import http.server
import importlib.util
import threading
import unittest
from pathlib import Path

TOOLS = Path(__file__).resolve().parents[1]
CONVERSATION = '11111111-2222-4333-8444-555555555555'
GRANT = 'synthetic-grant-value'
HITS = []


def load(name):
    spec = importlib.util.spec_from_file_location('redir_' + name, TOOLS / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Handler(http.server.BaseHTTPRequestHandler):
    status = 302

    def log_message(self, *_):
        pass

    def respond(self):
        HITS.append(self.path)
        length = int(self.headers.get('Content-Length') or 0)
        if length:
            self.rfile.read(length)
        self.send_response(self.status)
        self.send_header('Location', '/redirect-target')
        self.send_header('Content-Length', '0')
        self.end_headers()

    do_GET = do_POST = respond


class GrantToolRedirects(unittest.TestCase):
    def setUp(self):
        self.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.url = f'http://127.0.0.1:{self.server.server_port}'
        HITS.clear()

    def cases(self):
        def attach(client):
            client.attach([('a.txt', 'text/plain', b'x')], 'key-1')
        yield 'agent_timer', lambda m: m.Client(self.url, CONVERSATION, GRANT), lambda c: c.list(), 'TimerError'
        yield 'desktop_lease', lambda m: m.Client(self.url, CONVERSATION, GRANT), lambda c: c.list(), 'LeaseError'
        yield 'ledger', lambda m: m.Client(self.url, CONVERSATION, GRANT), \
            lambda c: c.command('c1', {'op': 'x'}), 'LedgerError'
        yield 'local_files', lambda m: m.Client(self.url, CONVERSATION, GRANT), \
            lambda c: c.status('r1'), 'LocalFilesError'
        yield 'reply_attach', lambda m: m.Client(self.url, CONVERSATION, GRANT), attach, 'AttachError'
        yield 'thread_ask', lambda m: m.Client(self.url, CONVERSATION, GRANT), lambda c: c.targets(), 'AskError'
        yield 'thread_ask_provision', lambda m: m.Api(self.url), lambda c: c.directory(), 'ProvisionError'

    def test_every_grant_tool_reports_unexpected_redirect_without_following(self):
        for name, build, act, error_name in self.cases():
            for status in (301, 302, 307, 308):
                with self.subTest(tool=name, status=status):
                    module = load(name)
                    Handler.status = status
                    HITS.clear()
                    with self.assertRaises(getattr(module, error_name)) as caught:
                        act(build(module))
                    self.assertEqual((caught.exception.status, caught.exception.code),
                                     (status, 'unexpected_redirect'))
                    self.assertEqual(len(HITS), 1)
                    self.assertNotIn('/redirect-target', HITS)
                    self.assertNotIn(GRANT, str(caught.exception))


if __name__ == '__main__':
    unittest.main()
