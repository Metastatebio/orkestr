"""orkestr-v2-deadline-continue: a Deep turn stopped by its window's work deadline gets one continuation.

2026-12-02: a 4-hour window's deadline stopped a PR merge turn while its host.exec calls were still
running; seven results never reached it and nothing resumed the task. Synthetic Core rows, a fake
owner API, temp state. No root, no host state."""
import importlib.machinery
import json
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / 'usr/local/sbin/orkestr-v2-deadline-continue'
CONV = '00000000-0000-4000-8000-0000000000c1'
WIN = '11111111-2222-4333-8444-555555555555'
NEXT = '33333333-2222-4333-8444-555555555555'
SCHEMA = """
CREATE TABLE messages(id TEXT PRIMARY KEY, request_key TEXT, text TEXT);
CREATE TABLE events(id TEXT PRIMARY KEY, message_id TEXT, kind TEXT, occurred_at TEXT);
CREATE TABLE production_runs(id TEXT PRIMARY KEY, conversation_id TEXT, message_id TEXT, role TEXT, event_id TEXT, state TEXT);
CREATE TABLE production_cancellations(run_id TEXT, event_id TEXT, request_key TEXT);
CREATE TABLE source_admission_fences(message_id TEXT PRIMARY KEY, source_run_id TEXT);
CREATE TABLE owner_input_retirements(event_id TEXT PRIMARY KEY, reason TEXT);
CREATE TABLE production_held_inputs(event_id TEXT PRIMARY KEY, boundary_event_id TEXT);
CREATE TABLE production_stop_boundaries(event_id TEXT PRIMARY KEY, run_id TEXT);
"""


def load():
    sys.dont_write_bytecode = True
    return importlib.machinery.SourceFileLoader('deadline_continue_under_test', str(TOOL)).load_module()


class FakeV2:
    def __init__(self):
        self.calls, self.window, self.window_replies, self.post_replies, self.messages = [], None, [], [], {}

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def call(self, method, path, body=None):
        self.calls.append((method, path, body))
        if path.endswith('/messages'):
            if self.post_replies:
                return self.post_replies.pop(0), {'code': 'unavailable'}
            n = self.messages.setdefault(body['client_message_id'], len(self.messages) + 1)
            return 202, {'status': 'accepted', 'message_id': 'aaaaaaaa-0000-4000-8000-%012d' % n,
                         'event_id': 'bbbbbbbb-0000-4000-8000-%012d' % n}
        if path.endswith('/window') and method == 'GET':
            return (204, None) if self.window is None else (200, dict(self.window))
        if path.endswith('/window'):
            if self.window_replies:
                return self.window_replies.pop(0)
            return 201, {'status': {'window_id': WIN}}
        return 404, None

    def posts(self, suffix):
        return [body for method, path, body in self.calls if method == 'POST' and path.endswith(suffix)]


def window(state, generation=7, window_id=WIN):
    return {'window_id': window_id, 'state': state, 'generation': generation}


class DeadlineContinue(unittest.TestCase):
    def setUp(self):
        self.mod = load()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.core = Path(self.tmp.name) / 'core.sqlite3'
        self.state = Path(self.tmp.name) / 'state' / 'state.json'
        self.db = sqlite3.connect(self.core)
        self.db.executescript(SCHEMA)
        self.v2, self.alerts, self.now = FakeV2(), [], 1_800_000_000.0

    def run_once(self):
        return self.mod.run_once(core=self.core, state_path=self.state, client=self.v2,
                                 clock=lambda: self.now, alert=self.alerts.append)

    def iso(self, offset):
        return self.mod.iso(self.now + offset)

    def cut(self, run, offset, results=()):
        """A Deep run on an operator input, stopped by the work deadline `offset` s from now."""
        self.db.execute('INSERT INTO messages VALUES(?,?,?)', ('in-' + run, 'operator-x',
                        '[Chat rules v1: read it.] Merge PR7 at b830255a now (merge commit only).'))
        self.db.execute('INSERT INTO events VALUES(?,?,?,?)', ('ev-in-' + run, 'in-' + run, 'message_accepted', self.iso(offset - 3000)))
        self.db.execute('INSERT INTO production_runs VALUES(?,?,?,?,?,?)', (run, CONV, 'in-' + run, 'deep', None, 'cancelled'))
        self.db.execute('INSERT INTO events VALUES(?,?,?,?)', ('cut-' + run, None, 'cancellation_requested', self.iso(offset)))
        self.db.execute('INSERT INTO production_cancellations VALUES(?,?,?)', (run, 'cut-' + run, 'execution-window-work-deadline'))
        for n, (op, at, retired) in enumerate(results):
            mid = f'r{n}-{run}'
            self.db.execute('INSERT INTO messages VALUES(?,?,?)', (mid, 'automatic-host-result-' + op, 'Host tool result'))
            self.db.execute('INSERT INTO events VALUES(?,?,?,?)', ('ev-' + mid, mid, 'message_accepted', self.iso(at)))
            self.db.execute('INSERT INTO source_admission_fences VALUES(?,?)', (mid, run))
            if retired:
                self.db.execute('INSERT INTO owner_input_retirements VALUES(?,?)', ('ev-' + mid, 'source_superseded'))
        self.db.commit()

    def test_existing_cuts_are_baseline_and_a_new_cut_is_continued_once(self):
        self.cut('run-old', -600)
        self.assertEqual(self.run_once(), {'ok': True, 'baseline': 1})
        self.assertEqual(self.v2.calls, [])
        self.cut('run-pr7', -60, results=[('8921abcc-964c-478a-b687-15b16bdd0f5e', -270, True),
                                          ('d429b0af-aded-4402-a2c4-c181ba681e5c', -61, True),
                                          ('feedface-0000-4000-8000-000000000000', -900, False)])  # read before the cut
        self.v2.window = window('active')
        self.assertEqual(self.run_once()['admitted'], 1)
        [post] = self.v2.posts('/messages')
        self.assertEqual(post['client_message_id'], 'deadline-continuation-run-pr7')
        self.assertIn("stopped by this window's work deadline", post['text'])
        self.assertIn('Merge PR7 at b830255a', post['text'])
        self.assertNotIn('Chat rules', post['text'])
        self.assertIn('2 host-tool result(s) never reached that turn', post['text'])
        self.assertIn('/8921abcc-964c-478a-b687-15b16bdd0f5e.json', post['text'])
        self.assertNotIn('feedface', post['text'])
        self.assertIn("Don't repeat sends", post['text'])
        [admit] = self.v2.posts('/window')
        self.assertEqual((admit['window_id'], admit['expected_generation']), (WIN, 7))
        self.assertEqual(admit['input_request_key'], 'deadline-continuation-run-pr7')
        self.v2.calls.clear()
        self.run_once()
        self.assertEqual(self.v2.calls, [])

    def test_a_settling_window_waits_and_a_closed_one_is_followed(self):
        self.run_once()
        self.cut('run-a', -30)
        self.v2.window = window('retiring')
        self.assertEqual(self.run_once()['waiting'], 1)
        self.assertEqual(self.v2.posts('/window'), [])
        self.v2.window = window('closed', generation=8)
        self.assertEqual(self.run_once()['admitted'], 1)
        [admit] = self.v2.posts('/window')
        self.assertEqual((admit['window_id'], admit['predecessor_window_id'], admit['expected_generation']), (None, WIN, 8))
        self.assertEqual(len(self.v2.posts('/messages')), 1)  # posted once, admitted on the next pass

    def test_a_lost_post_is_replayed_with_the_same_message_key(self):
        self.run_once()
        self.cut('run-b', -30)
        self.v2.post_replies = [503]
        self.v2.window = window('closed')
        self.assertEqual(self.run_once()['waiting'], 1)
        self.assertEqual(self.run_once()['admitted'], 1)
        keys = {p['client_message_id'] for p in self.v2.posts('/messages')}
        self.assertEqual(keys, {'deadline-continuation-run-b'})

    def test_a_restart_after_a_lost_answer_replays_the_frozen_text(self):
        # Review: the text is frozen before the first post; a result arriving later never changes it.
        self.run_once()
        self.cut('run-g', -30, results=[('8921abcc-964c-478a-b687-15b16bdd0f5e', -10, True)])
        self.v2.post_replies = [503]
        self.v2.window = window('closed')
        self.assertEqual(self.run_once()['waiting'], 1)
        frozen = json.loads(self.state.read_text())['pending']['run-g']['text']
        mid = 'r9-run-g'  # another result of the same run arrives after the stop
        self.db.execute('INSERT INTO messages VALUES(?,?,?)', (mid, 'automatic-host-result-d429b0af-aded-4402-a2c4-c181ba681e5c', 'x'))
        self.db.execute('INSERT INTO events VALUES(?,?,?,?)', ('ev-' + mid, mid, 'message_accepted', self.iso(5)))
        self.db.execute('INSERT INTO source_admission_fences VALUES(?,?)', (mid, 'run-g'))
        self.db.commit()
        self.assertEqual(self.run_once()['admitted'], 1)
        texts = {p['text'] for p in self.v2.posts('/messages')}
        self.assertEqual(texts, {frozen})

    def test_an_outdated_frozen_request_is_rebuilt_after_repeated_uncertain_answers(self):
        self.run_once()
        self.cut('run-c', -30)
        self.v2.window = window('active')
        self.v2.window_replies = [(503, {'code': 'window_unavailable'})] * 3
        self.assertEqual(self.run_once()['waiting'], 1)
        self.v2.window = window('closed', generation=7)  # the joined window closed meanwhile
        self.run_once()
        self.run_once()  # third uncertain answer: outdated, dropped
        self.assertEqual(self.run_once()['admitted'], 1)
        first, second, third, rebuilt = self.v2.posts('/window')
        self.assertTrue(first == second == third)
        self.assertNotEqual(rebuilt['request_key'], first['request_key'])
        self.assertEqual(rebuilt['predecessor_window_id'], WIN)

    def test_it_gives_up_with_one_alert(self):
        self.run_once()
        self.cut('run-d', -30)
        self.v2.window = window('opening')
        self.run_once()
        self.now += self.mod.GIVE_UP_S + 10
        self.assertEqual(self.run_once()['given_up'], 1)
        self.assertEqual(len(self.alerts), 1)
        self.assertIn('deadline-continuation-given-up:run-d', self.alerts[0])

    def test_only_deep_runs_and_only_the_deadline_cause(self):
        self.run_once()
        self.cut('run-e', -30)
        self.db.execute("UPDATE production_runs SET role='fast' WHERE id='run-e'")
        self.cut('run-f', -30)
        self.db.execute("UPDATE production_cancellations SET request_key='owner-stop' WHERE run_id='run-f'")
        self.db.commit()
        self.assertEqual(self.run_once(), {'ok': True, 'admitted': 0, 'waiting': 0, 'given_up': 0})


if __name__ == '__main__':
    unittest.main()
