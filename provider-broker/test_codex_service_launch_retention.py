"""Removal of old launch files. Synthetic files, ledger and processes only."""
from contextlib import redirect_stderr
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import uuid

from codex_bounded.trust import process
from codex_service import launch, manager_launch_release
from codex_service.launch import DAY_S, PRUNE_BATCH, PRUNE_EVERY_S, Retention

GONE = 2 ** 22 + 1  # Above the largest Linux pid.


class Windows:
    """The ledger's answer per window: only `closed` ones are retired."""
    def __init__(self):
        self.closed, self.error = set(), None

    def retired(self, window, generation):
        if self.error:
            raise self.error
        return (window, generation) in self.closed


class RetentionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix='synthetic-launches-')
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.ledger, self.wall = Windows(), time.time()
        self.retention = Retention(self.directory, custody=lambda path: path)

    def write(self, name, *, state='exited', days=15, closed=True, drop=(), **changes):
        window = str(uuid.uuid4())
        if closed:
            self.ledger.closed.add((window, 1))
        record = {'window_id': window, 'generation': 1, 'state': state, 'manager_pid': GONE,
                  'proxy_pid': GONE, 'proxy_start': 1, 'broker_pid': GONE, 'broker_start': 1,
                  'server': {'pid': GONE, 'start': 1, 'uid': 0},
                  'original_child': {'pid': GONE, 'start': 1, 'wait_status': None}, **changes}
        for key in drop:
            del record[key]
        self.raw(name, json.dumps(record), days)

    def raw(self, name, text, days=15):
        path = self.directory / (name + '.json')
        path.write_text(text)
        os.utime(path, (self.wall - days * DAY_S,) * 2)

    def prune(self, now=0):
        output = io.StringIO()
        with redirect_stderr(output):
            removed = self.retention.prune(self.ledger, now=now, wall=self.wall)
        return removed, output.getvalue()

    def names(self):
        return {path.stem for path in self.directory.glob('*.json')}

    def test_retention_is_14_days_for_exited_and_90_for_every_other_state(self):
        self.write('exited-15')
        self.write('exited-13', days=13)
        others = ('claimed', 'spawned', 'unknown', 'quarantined')
        for state in others:
            self.write(state + '-91', state=state, days=91)
            self.write(state + '-89', state=state, days=89)
        self.assertEqual(self.prune()[0], 5)
        self.assertEqual(self.names(), {'exited-13', *(state + '-89' for state in others)})

    def test_each_other_condition_alone_keeps_the_file(self):
        me = process(os.getpid())
        alive = {'pid': me['pid'], 'start': me['start']}
        self.write('window-open', closed=False)
        self.write('this-manager', manager_pid=os.getpid())
        self.write('proxy', proxy_pid=alive['pid'], proxy_start=alive['start'])
        self.write('broker', broker_pid=alive['pid'], broker_start=alive['start'])
        self.write('server', server=alive)
        self.write('child', original_child=alive)
        self.write('child-without-start', original_child={'pid': me['pid'], 'start': None})
        kept = self.names()
        self.assertEqual(self.prune(), (0, ''))
        self.assertEqual(self.names(), kept)

    def test_a_reused_pid_and_a_launch_without_broker_do_not_keep_a_file(self):
        me = process(os.getpid())
        self.write('reused', proxy_pid=me['pid'], proxy_start=me['start'] + 1)
        self.write('no-broker', state='claimed', days=91, drop=('broker_pid', 'broker_start', 'original_child'))
        self.assertEqual(self.prune()[0], 2)

    def test_unreadable_or_unexpected_files_stay_and_are_only_counted(self):
        self.raw('truncated', '{')
        self.raw('list', '[]')
        self.raw('duplicate', '{"state":"exited","state":"exited"}')
        self.raw('large', '"' + 'x' * 40000 + '"')
        self.write('new-state', state='archived', days=400)
        self.write('no-manager', drop=('manager_pid',))
        self.write('half-broker', drop=('broker_start',))
        self.write('text-pid', proxy_pid='1')
        self.write('no-server', drop=('server',))
        (self.directory / 'dangling.json').symlink_to(self.directory / 'absent')
        os.utime(self.directory / 'dangling.json', (0, 0), follow_symlinks=False)
        kept = set(os.listdir(self.directory))
        self.assertEqual(self.prune(), (0, 'manager launch retention: removed=0 kept_unverified=10\n'))
        self.assertEqual(set(os.listdir(self.directory)), kept)

    def test_failed_checks_keep_files_and_never_raise(self):
        self.write('old')
        self.ledger.error = RuntimeError('synthetic')
        self.assertEqual(self.prune()[0], 0)
        self.ledger.error = None
        for target, error in (('read_small', PermissionError()), ('read_small', OSError(24, 'synthetic')),
                              ('metadata', PermissionError()), ('os.scandir', OSError(5, 'synthetic'))):
            with self.subTest(target=target), patch('codex_service.launch.' + target, side_effect=error):
                self.retention = Retention(self.directory, custody=lambda path: path)
                self.assertEqual(self.prune(), (0, 'manager launch retention: removed=0 kept_unverified=1\n'))
        self.assertEqual(self.names(), {'old'})

        def refuse(_):
            raise ValueError('synthetic custody')
        self.retention = Retention(self.directory, custody=refuse)
        self.assertEqual(self.prune()[0], 0)
        self.assertEqual(self.names(), {'old'})

    def test_a_backlog_goes_in_bounded_steps_with_one_scan_per_hour(self):
        for number in range(PRUNE_BATCH + 5):
            self.write(f'old-{number}')
        self.write('young', days=1)
        with patch('codex_service.launch.os.scandir', wraps=os.scandir) as scans:
            self.assertEqual(self.prune(now=10), (PRUNE_BATCH, ''))
            self.assertEqual(self.prune(now=10.25),
                             (5, f'manager launch retention: removed={PRUNE_BATCH + 5} kept_unverified=0\n'))
            self.write('later')
            self.assertEqual(self.prune(now=11)[0], 0)
            self.assertEqual(scans.call_count, 1)
            self.assertEqual(self.prune(now=10 + PRUNE_EVERY_S)[0], 1)
        self.assertEqual(self.names(), {'young'})

    def test_a_file_changed_after_the_scan_stays(self):
        for number in range(PRUNE_BATCH + 1):
            self.write(f'old-{number:03}')
        self.prune()
        last, = self.names()
        os.utime(self.directory / (last + '.json'))
        self.assertEqual(self.prune(now=1)[0], 0)
        self.assertEqual(self.names(), {last})

    def test_a_live_process_is_seen_until_it_ends(self):
        child = subprocess.Popen([sys.executable, '-I', '-S', '-c', 'input()'], stdin=subprocess.PIPE)
        self.addCleanup(child.wait)
        start = process(child.pid)['start']
        self.assertFalse(launch.gone(child.pid, start))
        child.communicate(b'\n')
        self.assertTrue(launch.gone(child.pid, start))

    def test_the_manager_tick_prunes_unless_the_manager_is_closed(self):
        self.write('old')
        manager = SimpleNamespace(closed=True, ledger=self.ledger, released_launch_windows=set(),
                                  launcher=SimpleNamespace(children={}, retention=self.retention))
        with redirect_stderr(io.StringIO()):
            manager_launch_release.prune(manager)
            self.assertEqual(self.names(), {'old'})
            manager.closed = False
            manager_launch_release.prune(manager)
        self.assertEqual(self.names(), set())


if __name__ == '__main__':
    unittest.main()
