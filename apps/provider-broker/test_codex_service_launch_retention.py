"""Removal of old launch and run files, with a real ledger. Synthetic files and processes only."""
from contextlib import redirect_stderr
import io
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import uuid

from codex_bounded.trust import process, protected
from codex_service import launch, manager_launch_release
from codex_service.launch import DAY_S, PRUNE_BATCH, PRUNE_EVERY_S, SCAN_BATCH, STEP_S, Retention
from codex_service.ledger import Ledger
from codex_service.managed_runs import RunRetention
from codex_service.manager import Manager

GONE = 2 ** 22 + 1  # Above the largest Linux pid.
S = 10 ** 9


class Clock:
    def __init__(self):
        self.boot, self.wall, self.mono = str(uuid.uuid4()), time.time_ns(), 400 * DAY_S * S

    def sample(self):
        return self.boot, self.wall, self.mono


class Fixture(unittest.TestCase):
    parent, custody, retention_class = None, staticmethod(lambda path: path), Retention

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='synthetic-launches-', dir=self.parent)
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name) / 'launches'
        self.directory.mkdir(mode=0o700)
        self.clock = Clock()
        self.conversation = str(uuid.uuid4())
        self.ledger = Ledger(str(Path(temp.name) / 'ledger.sqlite3'), str(uuid.uuid4()), self.conversation, clock=self.clock)
        self.addCleanup(self.ledger.close)
        self.generation = 0
        self.restart()

    def restart(self):
        self.retention = self.retention_class(self.directory, custody=self.custody)
        self.addCleanup(self.retention.close)

    def window(self, days, state='retired'):
        self.generation += 1
        window, ago = str(uuid.uuid4()), int(days * DAY_S * S)
        self.ledger.db.execute(
            'INSERT INTO windows(id,conversation,generation,request_id,input_id,fingerprint,state,boot,created_wall_ns,'
            'deadline_wall_ns,deadline_mono_ns) VALUES(?,?,?,?,?,?,?,?,?,?,?)',
            (window, self.conversation, self.generation, str(uuid.uuid4()), str(uuid.uuid4()), 'synthetic', state,
             self.clock.boot, self.clock.wall - ago, self.clock.wall - ago, self.clock.mono - ago))
        return window, self.generation

    def write(self, *, state='exited', days=15, deadline=None, window=None, drop=(), name=None, **changes):
        """One claim under its real name; returns that name."""
        window, generation = window or self.window(days if deadline is None else deadline)
        record = {'request_id': str(uuid.uuid4()), 'window_id': window, 'generation': generation,
                  'conversation_id': self.conversation, 'role': 'deep', 'mode': 'fresh', 'setup': {'role': 'deep'},
                  'state': state, 'manager_pid': GONE, 'proxy_pid': GONE, 'proxy_start': 1, 'broker_pid': GONE,
                  'broker_start': 1, 'server': {'pid': GONE, 'start': 1, 'uid': 1},
                  'original_child': {'pid': GONE, 'start': 1, 'wait_status': None}, **changes}
        frozen = {key: record[key] for key in launch.CLAIM_FIELDS if key in record}
        for key in drop:
            del record[key]
        return self.raw(name or launch.claim_name(frozen), json.dumps(record), days)

    def raw(self, name, text, days=15):
        path = self.directory / (name + '.json')
        path.write_text(text)
        path.chmod(0o600)
        self.age(name, days)
        return name

    def age(self, name, days):
        stamp = self.clock.wall - int(days * DAY_S * S)
        os.utime(self.directory / (name + '.json'), ns=(stamp, stamp))

    def step(self, now=0):
        output = io.StringIO()
        with redirect_stderr(output):
            removed = self.retention.prune(self.ledger, now=now)
        return removed, output.getvalue()

    def whole_pass(self, now=0):
        removed, output = self.step(now)
        while self.retention.entries is not None:
            more, text = self.step(now)
            removed, output = removed + more, output + text
        return removed, output

    def names(self):
        return {path.stem for path in self.directory.glob('*.json')}

    def report(self, removed, kept):
        return removed, f'manager {self.retention_class.label} retention: removed={removed} kept_unverified={kept}\n'


class RetentionTests(Fixture):
    def test_retention_is_14_days_for_exited_and_90_for_every_other_state(self):
        self.write()
        kept = {self.write(days=13)}
        for state in ('claimed', 'spawned', 'unknown', 'quarantined'):
            self.write(state=state, days=91)
            kept.add(self.write(state=state, days=89))
        self.assertEqual(self.whole_pass(), self.report(5, 0))
        self.assertEqual(self.names(), kept)

    def test_each_other_condition_alone_keeps_the_file(self):
        me = process(os.getpid())
        alive = {'pid': me['pid'], 'start': me['start'], 'uid': 0}
        for state in ('active', 'draining', 'expired', 'reconciliation'):
            self.write(window=self.window(15, state))
        self.write(manager_pid=os.getpid())
        self.write(proxy_pid=alive['pid'], proxy_start=alive['start'])
        self.write(broker_pid=alive['pid'], broker_start=alive['start'])
        self.write(server=alive)
        self.write(original_child=alive)
        self.write(original_child={'pid': me['pid'], 'start': None})
        kept = self.names()
        self.assertEqual(self.whole_pass(), (0, ''))
        self.assertEqual((self.names(), len(kept)), (kept, 10))

    def test_a_reused_pid_and_a_claim_that_never_ran_do_not_keep_a_file(self):
        me = process(os.getpid())
        self.write(proxy_pid=me['pid'], proxy_start=me['start'] + 1)
        self.write(state='claimed', days=91, drop=('broker_pid', 'broker_start', 'original_child'))
        self.write(workspace_worker=True, role='worker-0')
        self.assertEqual(self.whole_pass(), self.report(3, 0))

    def test_a_payload_that_does_not_belong_to_its_name_stays(self):
        # A retired payload under an active setup's name would remove that setup's launch guard.
        active = self.write(window=self.window(15, 'active'))
        self.write(name=active)
        self.write(name='0' * 64)
        window = self.window(15)
        name = self.write(window=window)
        record = json.loads((self.directory / (name + '.json')).read_text())
        self.raw(name, json.dumps({**record, 'mode': 'resume'}))
        self.assertEqual(self.whole_pass(), self.report(0, 3))

    def test_a_launch_that_ran_must_name_its_broker_and_child(self):
        for state in ('exited', 'spawned'):
            for drop in (('broker_pid', 'broker_start'), ('broker_start',), ('original_child',)):
                self.write(state=state, days=91, drop=drop)
            for start in ('broker_start', 'proxy_start'):
                self.write(state=state, days=91, **{start: None})
        self.assertEqual(self.whole_pass(), self.report(0, 10))

    def test_unreadable_or_unexpected_files_stay_and_are_counted(self):
        self.raw('truncated', '{')
        self.raw('list', '[]')
        self.raw('duplicate', '{"state":"exited","state":"exited"}')
        self.raw('large', '"' + 'x' * 40000 + '"')
        self.write(state='archived', days=400)
        self.write(drop=('manager_pid',))
        self.write(proxy_pid='1')
        self.write(drop=('server',))
        os.mkfifo(self.directory / 'fifo.json')
        self.age('fifo', 15)
        (self.directory / 'dangling.json').symlink_to(self.directory / 'absent')
        os.utime(self.directory / 'dangling.json', (0, 0), follow_symlinks=False)
        kept = set(os.listdir(self.directory))
        self.assertEqual(self.whole_pass(), self.report(0, 10))
        self.assertEqual(set(os.listdir(self.directory)), kept)

    def test_unknown_windows_and_generations_stay_and_are_counted(self):
        self.write(window=(str(uuid.uuid4()), 1))
        window, generation = self.window(15)
        self.write(window=(window, generation + 100))
        self.assertEqual(self.whole_pass(), self.report(0, 2))

    def test_a_restored_old_change_time_is_not_enough(self):
        young = {self.write(days=400, deadline=1), self.write(state='unknown', days=400, deadline=30)}
        self.assertEqual(self.whole_pass(), (0, ''))
        self.assertEqual(self.names(), young)

    def test_a_file_replaced_or_changed_after_its_check_stays(self):
        def replace(path, text):
            other = self.directory / 'other'
            other.write_text(text)
            os.utime(other, ns=(path.stat().st_atime_ns, path.stat().st_mtime_ns))
            other.rename(path)

        def rewrite(path, text):
            before = path.stat()
            path.write_text(text.replace('"fresh"', '"FRESH"'))
            os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))

        for change in (replace, rewrite):
            with self.subTest(change=change.__name__):
                name = self.write()
                path, lookup = self.directory / (name + '.json'), self.ledger.retired_deadline

                def after(*args):
                    result = lookup(*args)
                    change(path, path.read_text())
                    return result
                with patch.object(self.ledger, 'retired_deadline', after):
                    self.restart()
                    self.assertEqual(self.whole_pass(), self.report(0, 1))
                self.assertEqual(self.names(), {name})
                path.unlink()

    def test_one_failing_entry_does_not_end_the_pass(self):
        for _ in range(3):
            self.write()
        real, failed = os.scandir, []

        class Entry:
            def __init__(self, entry):
                self.name, self.entry = entry.name, entry

            def stat(self, **options):
                if not failed:
                    failed.append(self.name)
                    raise PermissionError('synthetic')
                return self.entry.stat(**options)

        with patch('codex_service.launch.os.scandir', lambda path: (Entry(entry) for entry in real(path))):
            self.assertEqual(self.whole_pass(), self.report(2, 1))
        self.assertEqual(self.names(), {failed[0][:-5]})

    def test_failed_checks_keep_files_and_never_raise(self):
        self.write()

        def refuse(*_args, **_options):
            raise PermissionError('synthetic')
        for target in ('read_small', 'metadata', 'os.scandir', 'os.unlink', 'protected'):
            with self.subTest(target=target), patch('codex_service.launch.' + target, refuse):
                self.retention = Retention(self.directory, custody=lambda path: launch.protected(path)
                                           if target == 'protected' else path)
                self.assertEqual(self.whole_pass(), self.report(0, 1))
        with patch.object(self.ledger, 'retired_deadline', refuse):
            self.restart()
            self.assertEqual(self.whole_pass(), self.report(0, 1))
        self.assertEqual(len(self.names()), 1)

    def test_a_failed_directory_sync_is_counted(self):
        self.write()
        with patch('codex_service.launch.os.fsync', side_effect=OSError(5, 'synthetic')) as sync:
            self.assertEqual(self.step(), (0, 'manager launch retention: removed=1 kept_unverified=1\n'))
        self.assertEqual(sync.call_count, 1)

    def test_a_backlog_goes_in_bounded_steps_with_one_scan_per_hour(self):
        for _ in range(PRUNE_BATCH + 5):
            self.write()
        young = self.write(days=1)
        with patch('codex_service.launch.os.scandir', wraps=os.scandir) as scans, patch('codex_service.launch.STEP_S', 60):
            self.assertEqual(self.step(now=10), (PRUNE_BATCH, ''))
            self.assertEqual(self.step(now=10.25), (5, self.report(PRUNE_BATCH + 5, 0)[1]))
            self.write()
            self.assertEqual(self.step(now=11), (0, ''))
            self.assertEqual(scans.call_count, 1)
            self.assertEqual(self.step(now=10 + PRUNE_EVERY_S)[0], 1)
        self.assertEqual(self.names(), {young})

    def test_the_scan_itself_is_bounded_in_entries_and_time(self):
        looked = []

        def entries(delay):
            for number in range(100_000):
                def stat(**_options):
                    looked.append(1)
                    time.sleep(delay)
                    return SimpleNamespace(st_mtime_ns=self.clock.wall)
                yield SimpleNamespace(name=f'{number}.json', stat=stat)

        with patch('codex_service.launch.os.scandir', lambda _: entries(0)), patch('codex_service.launch.STEP_S', 60):
            self.assertEqual(self.step(), (0, ''))
            self.assertEqual(len(looked), SCAN_BATCH)
            self.step()
            self.assertEqual(len(looked), 2 * SCAN_BATCH)
        looked.clear()
        self.restart()
        with patch('codex_service.launch.os.scandir', lambda _: entries(.005)):
            started = time.monotonic()
            self.step()
        self.assertLess(time.monotonic() - started, STEP_S + .5)
        self.assertLessEqual(len(looked), STEP_S / .005 + 1)

    def test_a_live_process_is_seen_until_it_ends(self):
        child = subprocess.Popen([sys.executable, '-I', '-S', '-c', 'input()'], stdin=subprocess.PIPE)
        self.addCleanup(child.wait)
        start = process(child.pid)['start']
        self.assertFalse(launch.gone(child.pid, start))
        child.communicate(b'\n')
        self.assertTrue(launch.gone(child.pid, start))

    def manager(self, **values):
        return SimpleNamespace(closed=False, ledger=self.ledger, released_launch_windows=set(),
                               launcher=SimpleNamespace(children={}, retention=self.retention), **values)

    def test_the_manager_tick_prunes_unless_the_manager_is_closed(self):
        self.write()
        manager = self.manager()
        manager.closed = True
        with redirect_stderr(io.StringIO()):
            manager_launch_release.prune(manager)
            self.assertEqual(len(self.names()), 1)
            manager.closed = False
            manager_launch_release.prune(manager)
        self.assertEqual(self.names(), set())

    def test_a_lost_stderr_never_stops_the_manager_from_serving(self):
        self.write()

        class Broken(io.StringIO):
            def write(self, _):
                raise BrokenPipeError
            flush = write

        accepted = []

        def accept():
            accepted.append(1)
            raise socket.timeout
        manager = self.manager(due=lambda: True, control=SimpleNamespace(socket=SimpleNamespace(accept=accept)),
                               _control_queued=lambda: False)
        manager.guarded_tick = lambda: manager_launch_release.prune(manager)
        with patch('sys.stderr', Broken()):
            Manager.once(manager)
        self.assertEqual((accepted, self.names()), ([1], set()))


class RunRetentionTests(Fixture):
    """What differs for run files; the pass itself is the one tested above."""
    retention_class = RunRetention

    def write(self, *, state='closed', days=15, deadline=None, window=None, name=None, scope=(), **changes):
        window, generation = window or self.window(days if deadline is None else deadline)
        run = str(uuid.uuid4())
        return self.raw(name or run, json.dumps({
            'run': {'run_id': run, 'source_message_id': str(uuid.uuid4()), 'source_event_id': str(uuid.uuid4()), 'setup': {}},
            'scope': {'window_id': window, 'window_generation': generation, 'broker_pid': GONE, 'broker_start': 1,
                      **dict(scope)}, 'state': state, **changes}), days)

    def test_only_closed_runs_older_than_14_days_go(self):
        self.write()
        kept = {self.write(days=13), self.write(days=400, deadline=13), self.write(state='open', days=400)}
        self.assertEqual(self.whole_pass(), self.report(1, 0))
        self.assertEqual(self.names(), kept)

    def test_an_unfinished_window_or_a_live_broker_keeps_the_file(self):
        me = process(os.getpid())
        for state in ('active', 'draining', 'expired', 'reconciliation'):
            self.write(window=self.window(15, state))
        self.write(scope={'broker_pid': me['pid'], 'broker_start': me['start']})
        self.assertEqual((self.whole_pass(), len(self.names())), ((0, ''), 5))

    def test_unknown_or_foreign_files_stay_and_are_counted(self):
        self.write(name=str(uuid.uuid4()))
        self.write(state='archived')
        self.write(extra=1)
        self.write(scope={'broker_start': None})
        self.write(window=(str(uuid.uuid4()), 1))
        self.raw('truncated', '{')
        self.raw('no-run', '{"run":null,"scope":{},"state":"closed"}')
        self.assertEqual((self.whole_pass(), len(self.names())), (self.report(0, 7), 7))

    def test_the_manager_tick_does_one_folder_at_a_time(self):
        self.write()
        launches = SimpleNamespace(entries=1, prune=lambda ledger: None)
        manager = SimpleNamespace(closed=False, ledger=self.ledger, released_launch_windows=set(),
                                  launcher=SimpleNamespace(children={}, retention=launches),
                                  managed=SimpleNamespace(runs=SimpleNamespace(retention=self.retention)))
        with redirect_stderr(io.StringIO()):
            manager_launch_release.prune(manager)
            self.assertEqual(len(self.names()), 1)
            launches.entries = None
            manager_launch_release.prune(manager)
        self.assertEqual(self.names(), set())


@unittest.skipUnless(os.geteuid() == 0, 'real custody needs root-owned files')
class RootCustodyTests(Fixture):
    """The launcher's own custody check, on files in a root-owned path."""
    parent, custody = '/run', staticmethod(protected)

    def test_only_files_in_custody_go(self):
        self.write()
        linked, writable = self.write(), self.write()
        os.link(self.directory / (linked + '.json'), self.directory / 'second-link')
        self.age(linked, 15)
        (self.directory / (writable + '.json')).chmod(0o622)
        self.assertEqual(self.whole_pass(), self.report(1, 2))
        self.assertEqual(self.names(), {linked, writable})


if __name__ == '__main__':
    unittest.main()
