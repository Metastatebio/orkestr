"""Checks for the contract probe runner and the thin CLI contract fixture."""
import contextlib
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

TOOLS = Path(__file__).resolve().parents[1]
FIXTURES = Path(__file__).resolve().parent / 'fixtures' / 'v1_surface'
SPEC = importlib.util.spec_from_file_location('v1_surface_probe', TOOLS / 'v1_surface_probe.py')
PROBE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PROBE)


class FakeEdge(http.server.BaseHTTPRequestHandler):
    """Answers like a switched edge: health JSON, retired 410, pinned upstream, 404."""

    def log_message(self, *_):
        pass

    def _reply(self, status, body=b'', upstream=None, content_type='text/plain'):
        self.send_response(status)
        self.send_header('Content-Type', content_type)
        self.send_header('Content-Length', str(len(body)))
        if upstream:
            self.send_header(PROBE.UPSTREAM_HEADER, upstream)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        host, path = self.headers.get('Host'), self.path
        if host == 'site.example' and path == '/api/health':
            return self._reply(200, b'{"ok":true,"service":"site"}', 'edge', 'application/json')
        if host == 'site.example' and path.startswith('/i/'):
            return self._reply(410, b'gone', 'edge')
        if host == 'app.example' and path.startswith('/desktop-share/'):
            return self._reply(200, b'share', 'v1-desk')
        if host == 'app.example' and path == '/old':
            return self._reply(302, b'', 'edge')
        return self._reply(404, b'not found', 'edge')


MANIFEST = {
    'http': [
        {'id': 'health', 'host': 'site.example', 'path': '/api/health',
         'expect': {'status': [200], 'json': {'ok': True}, 'upstream': 'edge'}},
        {'id': 'invite-gone', 'host': 'site.example', 'path': '/i/x/setup', 'expect': {'status': [410]}},
        {'id': 'desk-pinned', 'host': 'app.example', 'path': '/desktop-share/a/b',
         'expect': {'status': [200], 'upstream': 'v1-desk'}},
        {'id': 'redirect-not-followed', 'host': 'app.example', 'path': '/old', 'expect': {'status': [302]}},
        {'id': 'fallback-404', 'host': 'app.example', 'path': '/instance/x/thread/y', 'expect': {'status': [404]}},
    ],
}


class ProbeRunnerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), FakeEdge)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.url = f'http://127.0.0.1:{cls.server.server_address[1]}'

    @classmethod
    def tearDownClass(cls):
        cls.server.shutdown()
        cls.server.server_close()

    def test_http_probes_pass_against_matching_edge(self):
        results = PROBE.run(MANIFEST, base_url=self.url, check_upstream=True)
        self.assertEqual([r['id'] for r in results if not r['ok']], [])
        self.assertEqual({r['id']: r['status'] for r in results}['redirect-not-followed'], 302)

    def test_http_probe_reports_each_mismatch(self):
        wrong = {'http': [
            {'id': 'w1', 'host': 'site.example', 'path': '/api/health',
             'expect': {'status': [503], 'json': {'ok': False}, 'upstream': 'v1-public'}},
            {'id': 'w2', 'host': 'app.example', 'path': '/desktop-share/a/b', 'expect': {'status': [200], 'header': {'X-Missing': 'x'}}},
        ]}
        results = {r['id']: r for r in PROBE.run(wrong, base_url=self.url, check_upstream=True)}
        self.assertEqual(results['w1']['problems'], ['status', 'json.ok', 'upstream'])
        self.assertEqual(results['w2']['problems'], ['header.X-Missing'])

    def test_upstream_is_ignored_without_flag(self):
        lenient = {'http': [{'id': 'u', 'host': 'site.example', 'path': '/api/health',
                             'expect': {'status': [200], 'upstream': 'something-else'}}]}
        self.assertTrue(PROBE.run(lenient, base_url=self.url)[0]['ok'])

    def test_unreachable_edge_is_a_failure(self):
        result = PROBE.run({'http': MANIFEST['http'][:1]}, base_url='http://127.0.0.1:9')[0]
        self.assertFalse(result['ok'])
        self.assertIn('error', result)

    def test_duplicate_ids_are_refused(self):
        with tempfile.NamedTemporaryFile('w', suffix='.json', delete=False) as handle:
            json.dump({'http': [MANIFEST['http'][0], MANIFEST['http'][0]]}, handle)
        self.addCleanup(os.unlink, handle.name)
        with self.assertRaises(ValueError):
            PROBE.load_manifest(handle.name)

    def test_probes_without_a_status_are_refused(self):
        with tempfile.NamedTemporaryFile('w', suffix='.json', delete=False) as handle:
            json.dump({'http': [{'id': 'upstream-only', 'host': 'app.example', 'path': '/mcp',
                                 'expect': {'upstream': 'v1-ui'}}]}, handle)
        self.addCleanup(os.unlink, handle.name)
        with self.assertRaisesRegex(ValueError, 'upstream-only'):
            PROBE.load_manifest(handle.name)

    def test_abbreviated_options_are_refused(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            PROBE.main(['--manifest', 'x.json', '--check'])

    def test_main_refuses_empty_or_unasserted_probe_runs(self):
        cases = (
            ({}, [], 'no probes selected'),
            (MANIFEST, ['--only', 'cli'], 'no cli probes selected'),
            ({'cli': [{'id': 'missing-exit', 'argv': ['routes'], 'expect': {'code': None}}]},
             ['--cli-python', str(TOOLS / 'orkestr_cli.py')], 'missing-exit'),
            ({'cli': [{'id': 'boolean-exit', 'argv': ['routes'], 'expect': {'exit': False}}]},
             ['--cli-python', str(TOOLS / 'orkestr_cli.py')], 'boolean-exit'),
        )
        with tempfile.TemporaryDirectory() as root:
            manifest_path = Path(root) / 'manifest.json'
            for manifest, options, expected in cases:
                with self.subTest(expected=expected):
                    manifest_path.write_text(json.dumps(manifest), encoding='utf-8')
                    out, err = io.StringIO(), io.StringIO()
                    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                        code = PROBE.main(['--manifest', str(manifest_path), *options])
                    self.assertEqual(code, 2)
                    self.assertEqual(out.getvalue(), '')
                    self.assertIn(expected, json.loads(err.getvalue())['error'])

    def test_main_exit_codes(self):
        with tempfile.NamedTemporaryFile('w', suffix='.json', delete=False) as handle:
            json.dump(MANIFEST, handle)
        self.addCleanup(os.unlink, handle.name)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(PROBE.main(['--manifest', handle.name, '--base-url', self.url, '--check-upstream']), 0)
            self.assertEqual(PROBE.main(['--manifest', handle.name]), 2)
        self.assertEqual(json.loads(err.getvalue().splitlines()[0])['failed'], [])


class CliContractFixtureTests(unittest.TestCase):
    """Runs the shipped CLI contract fixture against the thin CLI, as a subprocess."""

    def test_fixture_contract_holds(self):
        manifest = PROBE.load_manifest(FIXTURES / 'cli_contract.json')
        cli = [sys.executable, '-I', '-S', '-B', str(TOOLS / 'orkestr_cli.py')]
        old = os.environ.pop('ORKESTR_V2_DESKTOP_GRANT', None)
        self.addCleanup(lambda: old is None or os.environ.__setitem__('ORKESTR_V2_DESKTOP_GRANT', old))
        results = PROBE.run(manifest, cli=cli, only='cli', timeout=60)
        failed = [(r['id'], r.get('problems'), r.get('exit'), r.get('code')) for r in results if not r['ok']]
        self.assertEqual(failed, [])
        self.assertGreaterEqual(len(results), 20)

    def test_fixture_covers_every_retired_command_family(self):
        spec = importlib.util.spec_from_file_location('orkestr_cli', TOOLS / 'orkestr_cli.py')
        cli = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cli)
        probed = {p['argv'][0] for p in PROBE.load_manifest(FIXTURES / 'cli_contract.json')['cli']}
        families = [names for names in cli.RETIRED]
        missing = [names for names in families if not set(names) & probed]
        self.assertEqual(missing, [], 'add a legacy-* probe for each retired family')

    def test_retired_aliases_return_their_replacement_without_delegating(self):
        # Pin the user-visible contract independently of the CLI route table.
        retired = {
            ('desktop', 'desktops'): ('orkestr desk', 'the chat desktop grant replaces owner-wide desk commands'),
            ('timers',): ('orkestr timer', 'agent timers of the running chat; owner timers in the web app'),
            ('send',): ('orkestr ask TARGET --text TEXT, or the web app composer', 'thread-to-thread asks use the thread-ask grant'),
            ('api-session', 'api'): ('orkestr post --conversation UUID', 'posts name the conversation; there is no cwd binding'),
            ('whatsapp', 'wa'): ('web app: New WhatsApp chat (POST /api/v2/whatsapp-chats)', 'chat creation and binding are Core requests'),
            ('create', 'thread', 'threads', 'worker', 'task-agent', 'task_agent'): ('web app conversations and workers', 'V2 conversations are created in Core'),
            ('list', 'status', 'instances', 'instance'): ('web app sidebar (GET /api/v2/sidebar)', ''),
            ('wake', 'sleep', 'reset', 'hard-reset', 'hard_reset', 'safe-reset', 'safe_reset', 'interrupt', 'switch'): ('web app Stop and settings', 'V2 runs are admitted by Core'),
            ('watch', 'watches'): ('web app live view (GET /api/v2/live)', ''),
            ('setup', 'setups', 'init', 'connect'): ('web app setup (GET /api/v2/setup)', ''),
            ('security',): ('web app sign-in (single sign-on)', 'browser pairing challenges are retired'),
            ('secret', 'secrets', 'vault'): ('orkestr-cred / web app Credentials page (GET /api/v2/credentials)', ''),
            ('mailboxes', 'mailbox'): ('mailbox capability', 'owned by the mailbox migration'),
            ('jobs', 'job', 'run'): ('agent timers and Core runs', 'V1 agent jobs are retired'),
            ('update', 'rollback', 'release-train', 'service', 'services', 'start', 'stop', 'restart', 'logs', 'serve'): ('the release train and host service control', 'not a chat operation'),
            ('doctor', 'settings', 'version', 'codex', 'jira', 'tenant-slice', 'tenant-slices', 'vm-slice', 'vm-slices'): ('web app status pages and host tools', ''),
        }
        for aliases, (replacement, note) in retired.items():
            for alias in aliases:
                with self.subTest(alias=alias):
                    result = subprocess.run(
                        [sys.executable, '-I', '-S', '-B', str(TOOLS / 'orkestr_cli.py'),
                         alias, '--help'],
                        capture_output=True, text=True, timeout=5,
                    )
                    self.assertEqual(result.returncode, 64)
                    self.assertEqual(result.stdout, '')
                    self.assertEqual(json.loads(result.stderr), {
                        'ok': False, 'code': 'v1_cli_retired', 'command': alias,
                        'replacement': replacement, 'note': note,
                    })


if __name__ == '__main__':
    unittest.main()
