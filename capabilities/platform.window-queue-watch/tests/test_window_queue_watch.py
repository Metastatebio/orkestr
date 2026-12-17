"""V2 window-queue watcher: internal inputs go to the digest, a person's input alerts at once,
and a Core restart during a release does not fail the unit.

Synthetic Core rows, temp state, injected source/journal/runner. No root, no host state.
"""
import argparse
import contextlib
import importlib.machinery
import importlib.util
import json
import os
import sqlite3
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SRC = ROOT / 'lib/src'
NOTIFY = ROOT.parent / 'platform.owner-notify/bin/orkestr-notify'
CLASSES = ROOT.parent / 'platform.owner-notify/config/alert-classes.json'

SCHEMA = """
CREATE TABLE messages(id TEXT PRIMARY KEY, request_key TEXT NOT NULL);
CREATE TABLE events(id TEXT PRIMARY KEY, message_id TEXT);
CREATE TABLE message_authors(message_id TEXT PRIMARY KEY, author TEXT NOT NULL);
CREATE TABLE execution_window_queue(position INTEGER PRIMARY KEY, conversation_id TEXT, event_id TEXT,
  withdrawal TEXT, state TEXT);
CREATE TABLE source_admission_fences(message_id TEXT PRIMARY KEY, source_run_id TEXT NOT NULL);
CREATE TABLE production_runs(id TEXT PRIMARY KEY, state TEXT NOT NULL, event_id TEXT, message_id TEXT);
CREATE TABLE owner_input_retirements(event_id TEXT PRIMARY KEY, reason TEXT NOT NULL);
CREATE TABLE production_cancellations(event_id TEXT PRIMARY KEY, run_id TEXT NOT NULL, request_key TEXT NOT NULL);
CREATE TABLE production_stop_boundaries(event_id TEXT PRIMARY KEY, run_id TEXT NOT NULL UNIQUE);
CREATE TABLE production_held_inputs(event_id TEXT PRIMARY KEY, boundary_event_id TEXT NOT NULL);
"""
CONVERSATION = '00000000-0000-4000-8000-0000000000c1'


def event(n):
    return f'{n:08x}-0000-4000-8000-00000000e000'


def load(path, name):
    sys.dont_write_bytecode = True
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


class PeerError(RuntimeError):
    """Same class name and argument shape as service_peer.PeerError."""


class Watcher(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.state = base / 'state' / 'state.json'
        self.state.parent.mkdir(mode=0o700)
        self.state.write_text(json.dumps({'since': 0, 'seen': [], 'journal_cursor': 'c0', 'journal_stamp': 0}))
        self.db = sqlite3.connect(base / 'core.sqlite3')
        self.db.executescript(SCHEMA)
        self.mod = load(SRC / 'window_queue_watch.py', 'window_queue_watch_under_test')
        self.calls, self.items, self.clock, self.failure = [], [], 1000.0, None

    def tearDown(self):
        self.db.close()
        self.tmp.cleanup()

    def input(self, n, request_key, author=None):
        self.db.execute('INSERT INTO messages VALUES(?,?)', (f'm{n}', request_key))
        self.db.execute('INSERT INTO events(id,message_id) VALUES(?,?)', (event(n), f'm{n}'))
        if author:
            self.db.execute('INSERT INTO message_authors VALUES(?,?)', (f'm{n}', author))
        self.db.commit()

    def journal(self, kind, n):
        self.items.append(dict(kind=kind, conversation=CONVERSATION, event=event(n), cause='input_unavailable'))

    @contextlib.contextmanager
    def source(self):
        if self.failure is not None:
            raise self.failure
        yield self.db, {'owner_id': 'synthetic-owner'}

    def run_check(self):
        observation = {'items': list(self.items), 'cursor': 'c1', 'stamp': self.clock}
        return self.mod.check(path=self.state, runner=lambda argv, **_: self.calls.append(argv),
                              clock=lambda: self.clock, source=self.source,
                              auditor=lambda db, items, expected_owner=None: {},
                              journal_reader=lambda runner, state: observation)

    def titles(self):
        return [argv[argv.index('--title') + 1] for argv in self.calls]

    def summaries(self):
        return [argv[argv.index('--summary') + 1] for argv in self.calls]

    def test_internal_inputs_get_the_digest_title(self):
        self.input(1, 'automatic-host-result-11111111-2222-3333-4444-555555555555', 'v1_agent')
        self.input(2, 'timer:66666666-7777-8888-9999-000000000000')
        self.input(3, 'synthetic-agent-input', 'v1_agent')
        self.journal('withdrawn', 1)
        self.journal('deferred', 2)
        self.journal('withdrawn', 3)
        fresh = self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE] * 3)
        self.assertEqual(sorted(f['input_kind'] for f in fresh), ['agent', 'host_result', 'timer'])
        summaries = self.summaries()
        self.assertIn('An automatic host-tool result could not enter its execution window.', summaries)
        self.assertIn('A timer occurrence was deferred before processing.', summaries)
        self.assertTrue(all(argv[argv.index('--severity') + 1] == 'warn' for argv in self.calls))
        # Seen keys are unchanged: a second pass sends nothing again.
        self.calls.clear()
        self.run_check()
        self.assertEqual(self.calls, [])

    def test_a_persons_input_keeps_the_immediate_alert(self):
        for n, author in enumerate(('owner', 'member', 'v1_owner', 'v1_external'), start=1):
            self.input(n, f'synthetic-chat-{n}', author)
            self.journal('withdrawn', n)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.HUMAN_TITLE] * 4)

    def test_unknown_or_unreadable_input_alerts_at_once(self):
        self.input(1, 'synthetic', 'someone_new')   # an author value this watcher does not know
        self.journal('withdrawn', 1)
        self.journal('withdrawn', 2)                 # no Core row at all
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.HUMAN_TITLE] * 2)
        # A Core read error classifies nothing: every alert stays immediate.
        self.calls.clear()
        self.items.clear()
        self.input(3, 'automatic-host-result-x', 'v1_agent')
        self.journal('withdrawn', 3)
        self.db.execute('DROP TABLE message_authors')
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.HUMAN_TITLE])

    def deep_run(self, run_id, state, stop_key=None):
        """A Deep run; with `stop_key`, the Stop that ended it cut a boundary."""
        self.db.execute('INSERT INTO production_runs VALUES(?,?,?,?)', (run_id, state, 'started-' + run_id, None))
        if stop_key:
            boundary = 'boundary-' + run_id
            self.db.execute('INSERT INTO production_cancellations VALUES(?,?,?)', (boundary, run_id, stop_key))
            self.db.execute('INSERT INTO production_stop_boundaries VALUES(?,?)', (boundary, run_id))
        self.db.commit()

    def result(self, n, source_run, held_by=None, retired=None):
        """An automatic host result fenced to `source_run`, optionally held or retired."""
        self.input(n, 'automatic-host-result-%08x-2222-3333-4444-555555555555' % n, 'v1_agent')
        self.db.execute('INSERT INTO source_admission_fences VALUES(?,?)', (f'm{n}', source_run))
        if held_by:
            self.db.execute('INSERT INTO production_held_inputs VALUES(?,?)', (event(n), 'boundary-' + held_by))
        if retired:
            self.db.execute('INSERT INTO owner_input_retirements VALUES(?,?)', (event(n), retired))
        self.db.commit()

    def severities(self):
        return [argv[argv.index('--severity') + 1] for argv in self.calls]

    def test_results_held_by_the_stop_of_their_ended_run_are_one_info_line(self):
        # A release cut a busy run: its own queued results are held by that Stop.
        self.deep_run('run-cut', 'cancelled', stop_key='release-0123456789ab-run-cut')
        for n in (1, 2, 3):
            self.result(n, 'run-cut', held_by='run-cut')
            self.journal('withdrawn', n)
        # A result of a run that is still live, and a held timer occurrence, still alert.
        self.deep_run('run-live', 'running')
        self.result(4, 'run-live', held_by='run-cut')
        self.journal('withdrawn', 4)
        self.input(5, 'timer:66666666-7777-8888-9999-000000000000')
        self.db.execute('INSERT INTO production_held_inputs VALUES(?,?)', (event(5), 'boundary-run-cut'))
        self.journal('withdrawn', 5)
        fresh = self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE, self.mod.INTERNAL_TITLE, self.mod.STALE_TITLE])
        self.assertEqual(self.severities(), ['warn', 'warn', 'info'])
        stale = self.summaries()[-1]
        self.assertTrue(stale.startswith('3 automatic host-tool result(s) in conversation 00000000'), stale)
        self.assertIn('(a release cut it)', stale)
        self.assertIn('--key', self.calls[-1])
        self.assertEqual(self.calls[-1][self.calls[-1].index('--key') + 1], 'v2-window-queue-stale-run:run-cut')
        self.assertEqual(sorted(f.get('input_kind', f['kind']) for f in fresh), ['host_result', 'stale_run', 'timer'])
        # Every item is seen: a second pass, or the same run again, sends nothing.
        self.calls.clear()
        self.run_check()
        self.assertEqual(self.calls, [])

    def test_a_superseded_result_is_stale_but_another_runs_stop_is_not(self):
        self.deep_run('run-old', 'succeeded')
        self.deep_run('run-next', 'cancelled', stop_key='execution-window-work-deadline:run-next')
        self.result(1, 'run-old', retired='source_superseded')
        self.result(2, 'run-old', held_by='run-next')   # held by a different run's Stop: not proven stale
        self.result(3, 'run-next', held_by='run-next')  # held by its own run's deadline Stop
        for n in (1, 2, 3):
            self.journal('withdrawn', n)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE, self.mod.STALE_TITLE, self.mod.STALE_TITLE])
        summaries = self.summaries()
        self.assertIn('(its window deadline stopped it)', summaries[1])
        self.assertIn('(a later run took over its session)', summaries[2])

    def artifact(self, n, run_id, conversation=CONVERSATION):
        """The result artifact of result `n`, naming `run_id` as the requesting run (temp dir, own uid)."""
        if not hasattr(self, 'artifacts'):
            self.artifacts = Path(tempfile.mkdtemp(dir=self.tmp.name))
            os.chmod(self.artifacts, 0o755)
            evidence = self.mod.Evidence(artifacts=self.artifacts, uid=os.getuid())
            self.mod.read_evidence = lambda: evidence
        operation = '%08x-2222-3333-4444-555555555555' % n
        path = self.artifacts / (operation + '.json')
        path.write_text(json.dumps({'format': 'orkestr-host-result-artifact-v1', 'automatic_retry': False,
                                    'source': {'operation_id': operation, 'run_id': run_id, 'conversation_id': conversation}}))
        os.chmod(path, 0o644)
        self.db.execute('INSERT INTO execution_window_queue(conversation_id,event_id,withdrawal,state) VALUES(?,?,?,?)',
                        (conversation, event(n), 'input_unavailable', 'withdrawn'))
        self.db.commit()

    def finished(self, run_id, when, result_at, kind='progress'):
        """A provider observation of `run_id` at `when`; the queue events of its results at `result_at`."""
        self.db.execute('CREATE TABLE IF NOT EXISTS production_observations(event_id TEXT, run_id TEXT, kind TEXT)')
        try:
            self.db.execute('ALTER TABLE events ADD COLUMN occurred_at TEXT')
        except sqlite3.OperationalError:
            pass
        self.db.execute('INSERT INTO events(id,message_id,occurred_at) VALUES(?,?,?)', (f'obs-{run_id}-{when}', None, when))
        self.db.execute('INSERT INTO production_observations VALUES(?,?,?)', (f'obs-{run_id}-{when}', run_id, kind))
        for n, at in result_at.items():
            self.db.execute('UPDATE events SET occurred_at=? WHERE id=?', (at, event(n)))
        self.db.commit()

    def test_a_result_its_run_read_before_finishing_is_silent(self):
        # 2026-12-02: results arrived while their run was running; the run read them, finished
        # normally, and the unneeded handbacks were withdrawn when the window closed.
        self.deep_run('run-read', 'succeeded')
        self.result(1, 'run-read')
        self.result(2, 'run-read')
        self.artifact(1, 'run-read')
        self.artifact(2, 'run-read')
        self.deep_run('run-late', 'succeeded')
        self.artifact(3, 'run-late')
        self.result(3, 'run-late')  # arrived after its run had already finished: still alerts
        self.finished('run-read', '2026-12-02T12:50:11.000Z',
                      {1: '2026-12-02T12:34:01.000Z', 2: '2026-12-02T12:49:19.000Z'})
        # The provider's last progress came before this result; only its completion came later.
        self.finished('run-late', '2026-12-02T12:00:00.000Z', {3: '2026-12-02T12:05:00.000Z'})
        self.finished('run-late', '2026-12-02T12:06:00.000Z', {}, kind='completed_proposal')
        for n in (1, 2, 3):
            self.journal('withdrawn', n)
        fresh = self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])
        self.assertEqual([f['event'] for f in fresh], [event(3)])
        self.calls.clear()
        self.run_check()
        self.assertEqual(self.calls, [])

    def test_a_cancelled_run_or_an_unreadable_proof_keeps_the_alert(self):
        self.deep_run('run-cut', 'cancelled')
        self.result(1, 'run-cut')
        self.finished('run-cut', '2026-12-02T13:30:31.000Z', {1: '2026-12-02T13:26:01.000Z'})
        self.journal('withdrawn', 1)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])
        # Without the observations the proof cannot be read: the alert stays.
        self.calls.clear()
        self.items.clear()
        self.db.execute('DROP TABLE production_observations')
        self.deep_run('run-x', 'succeeded')
        self.result(2, 'run-x')
        self.journal('withdrawn', 2)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])

    def test_a_result_fenced_to_a_run_that_did_not_request_it_keeps_its_alert(self):
        # Review: a re-handed result names a successor; its later progress proves nothing.
        self.deep_run('run-successor', 'succeeded')
        self.result(1, 'run-successor')
        self.artifact(1, 'run-original')
        self.finished('run-successor', '2026-12-02T12:50:11.000Z', {1: '2026-12-02T12:34:01.000Z'})
        self.journal('withdrawn', 1)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])

    def test_a_deferral_of_a_read_result_still_alerts(self):
        self.deep_run('run-read', 'succeeded')
        self.result(1, 'run-read')
        self.artifact(1, 'run-read')
        self.finished('run-read', '2026-12-02T12:50:11.000Z', {1: '2026-12-02T12:34:01.000Z'})
        self.journal('deferred', 1)
        self.journal('withdrawn', 1)
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])  # the deferral; the withdrawal is silent

    def test_a_deferred_or_taken_result_and_a_failed_proof_keep_their_alert(self):
        self.deep_run('run-cut', 'cancelled', stop_key='release-0123456789ab-run-cut')
        self.result(1, 'run-cut', held_by='run-cut')
        self.journal('deferred', 1)                      # only withdrawals can be stale
        self.result(2, 'run-cut', held_by='run-cut')
        self.db.execute('INSERT INTO production_runs VALUES(?,?,?,?)', ('run-took', 'running', event(2), None))
        self.journal('withdrawn', 2)                     # a run took it: not stale
        self.run_check()
        self.assertEqual(self.severities(), ['warn', 'warn'])
        self.assertNotIn(self.mod.STALE_TITLE, self.titles())
        # A Core read error proves nothing: the withdrawal alerts as before.
        self.calls.clear()
        self.items.clear()
        self.result(3, 'run-cut', held_by='run-cut')
        self.journal('withdrawn', 3)
        self.db.execute('DROP TABLE production_held_inputs')
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.INTERNAL_TITLE])

    def test_core_restart_does_not_fail_the_unit_but_a_long_outage_does(self):
        self.input(1, 'synthetic-chat', 'owner')
        self.journal('withdrawn', 1)
        before = json.loads(self.state.read_text())
        self.failure = PeerError('peer_binding_unavailable')
        self.assertEqual(self.run_check(), [])
        after = json.loads(self.state.read_text())
        self.assertEqual(after['peer_unavailable_since'], 1000.0)
        self.assertEqual((after['journal_cursor'], after['seen']), (before['journal_cursor'], before['seen']),
                         'nothing is consumed while Core is away: the next run re-reads it')
        self.assertEqual(self.calls, [])
        self.clock += self.mod.PEER_GRACE_SECONDS
        self.assertEqual(self.run_check(), [], 'still inside the grace period')
        self.clock += 1
        with self.assertRaises(PeerError):
            self.run_check()
        # Core is back: the alert goes out once and the outage marker is cleared.
        self.failure = None
        self.run_check()
        self.assertEqual(self.titles(), [self.mod.HUMAN_TITLE])
        self.assertNotIn('peer_unavailable_since', json.loads(self.state.read_text()))
        self.assertEqual(json.loads(self.state.read_text())['journal_cursor'], 'c1')

    def test_a_slow_read_or_a_core_exit_mid_read_is_a_restart_too(self):
        # 2026-12-04/05: a loaded host outlasted the 5 s peer proof window, and a Core restart
        # removed /proc/<pid>/root while the run read through it. Both failed the unit (C-0393).
        for failure in (PeerError('peer_proof_deadline_expired'),
                        FileNotFoundError(2, 'No such file or directory',
                                          '/proc/246929/root/var/lib/orkestr-core/data/core.sqlite3')):
            with self.subTest(failure=failure):
                self.failure = failure
                self.assertEqual(self.run_check(), [])
                self.assertIn('peer_unavailable_since', json.loads(self.state.read_text()))
                self.failure = None
                self.run_check()
                self.assertNotIn('peer_unavailable_since', json.loads(self.state.read_text()))

    def test_other_errors_are_not_swallowed(self):
        for failure in (PeerError('peer_identity_refused'), ValueError('core_database_custody'), OSError('disk'),
                        FileNotFoundError(2, 'No such file or directory', '/var/lib/orkestr-core/data/core.sqlite3')):
            with self.subTest(failure=failure):
                self.failure = failure
                with self.assertRaises(type(failure)):
                    self.run_check()
                self.assertNotIn('peer_unavailable_since', json.loads(self.state.read_text()))

    def test_first_run_ever_does_not_hide_an_outage(self):
        self.state.unlink()
        self.failure = PeerError('peer_binding_unavailable')
        with self.assertRaises(PeerError):
            self.run_check()


class CallbackKey(unittest.TestCase):
    OPERATION = '273c17a1-a9fe-4597-ac09-0db64a44cf20'

    def setUp(self):
        self.evidence = load(SRC / 'callback_evidence.py', 'callback_evidence_for_keys')

    def test_a_successor_hop_key_names_the_same_operation(self):
        for suffix in ('', '-hop2', '-hop3'):
            self.assertEqual(self.evidence.callback_operation('automatic-host-result-' + self.OPERATION + suffix),
                             self.OPERATION)

    def test_other_keys_keep_their_refusals(self):
        for key, code in (('timer:x', 'not_callback'), (None, 'not_callback'),
                          ('automatic-host-result-' + self.OPERATION.upper(), 'operation_shape'),
                          ('automatic-host-result-' + self.OPERATION + '-hop', 'operation_shape'),
                          ('automatic-host-result-' + self.OPERATION + '-hop0', 'operation_shape'),
                          ('automatic-host-result-' + self.OPERATION + '-retry2', 'operation_shape'),
                          ('automatic-host-result-' + self.OPERATION[:-1], 'operation_shape')):
            with self.assertRaises(ValueError) as refused:
                self.evidence.callback_operation(key)
            self.assertEqual(str(refused.exception), code, key)

    def test_prove_takes_a_hop_key_past_the_shape_check(self):
        # Without its evidence files the proof stops at the first read, not at the key.
        empty = tempfile.TemporaryDirectory()
        self.addCleanup(empty.cleanup)
        evidence = self.evidence.Evidence(contexts=empty.name, uid=os.getuid())
        row = dict(input_request_key='automatic-host-result-%s-hop2' % self.OPERATION, payload_digest='0' * 64)
        with self.assertRaises(FileNotFoundError):
            evidence.prove(row)


class Install(unittest.TestCase):
    def test_launcher_names_the_content_address_of_the_modules(self):
        import hashlib
        names = ('callback_evidence.py', 'handback_audit.py', 'queue_observation.py', 'retained_core.py',
                 'settlement_store.py', 'window_queue_watch.py')
        self.assertEqual(sorted(p.name for p in SRC.glob('*.py')), list(names))
        listing = ''.join('%s  %s\n' % (hashlib.sha256((SRC / n).read_bytes()).hexdigest(), n) for n in names)
        digest = hashlib.sha256(listing.encode()).hexdigest()
        launcher = (SRC.parents[1] / 'orkestr-v2-window-queue-watch').read_text()
        self.assertIn('/usr/local/libexec/orkestr-v2-window-queue-watch.d/%s/window_queue_watch.py' % digest, launcher,
                      'recompute the directory name (README) after changing a module')


class AlertClass(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.notify = load(NOTIFY, 'orkestr_notify_window_class')
        self.notify.CLASSES = CLASSES
        self.watch = load(SRC / 'window_queue_watch.py', 'window_queue_watch_for_class')

    def tearDown(self):
        self.tmp.cleanup()

    def match(self, title, severity='warn'):
        args = argparse.Namespace(key='v2-window-queue-withdrawn:' + event(1), severity=severity, title=title,
                                  route=None, report=False, no_class=False)
        found = self.notify.match_class(args)
        return found and found['name']

    def test_internal_title_is_digested_and_the_person_title_is_not(self):
        self.assertEqual(self.match(self.watch.INTERNAL_TITLE), 'window-internal-input')
        self.assertIsNone(self.match(self.watch.HUMAN_TITLE))
        self.assertIsNone(self.match(self.watch.INTERNAL_TITLE, severity='crit'))

    def test_class_escalates_once_past_its_threshold(self):
        klass = next(c for c in json.loads(CLASSES.read_text())['classes'] if c['name'] == 'window-internal-input')
        self.assertEqual(klass['route'], 'digest')
        state = {}
        hits = [self.notify.note_class_hit(state, klass, 1_800_000_000 + n) for n in range(klass['escalate']['count'] + 5)]
        self.assertEqual(hits.count(True), 1)
        self.assertTrue(klass['escalate']['impact'].startswith('possible:'))


if __name__ == '__main__':
    unittest.main()
