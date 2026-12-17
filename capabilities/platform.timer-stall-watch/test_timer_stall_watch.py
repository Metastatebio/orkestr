"""Run with: PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest test_timer_stall_watch (no root, no host state)."""
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
_l = importlib.machinery.SourceFileLoader('tsw', str(Path(__file__).resolve().parent / 'orkestr-timer-stall-watch'))
_s = importlib.util.spec_from_loader('tsw', _l)
tsw = importlib.util.module_from_spec(_s)
_l.exec_module(tsw)

NOW = 1_800_000_000_000
H = 3600_000
DAY = 86400_000
DAILY = json.dumps(['zoned_clock', 'Europe/Berlin', None, 510])
WEEKDAYS = json.dumps(['calendar', 'Europe/Berlin', [1, 2, 3, 4, 5], 540, 1200, 1, [0]])


def make_db(path):
    c = sqlite3.connect(path)
    c.executescript("""
    CREATE TABLE dormant_timers(owner_id,namespace,schedule_json,state,generation,conversation_id,next_due_ms,source_enabled);
    CREATE TABLE durable_timer_authorities(owner_id,namespace,generation,conversation_id,stop_sequence);
    CREATE TABLE production_stop_boundaries(owner_id,conversation_id,event_id);
    CREATE TABLE production_cancellations(event_id,request_key,request_revision);
    CREATE TABLE events(id,sequence);
    CREATE TABLE conversation_directory(row_sequence,conversation_id,name);
    CREATE TABLE tracker_scan_authorities(owner_id,namespace,generation,conversation_id,stop_sequence);
    CREATE TABLE conversation_timer_pauses(owner_id,conversation_id,pause_until_ms,updated_ms);
    CREATE TABLE timer_policies(owner_id,namespace,pause_until_ms,skip_dates_json,skip_timezone);
    """)
    return c


def add(c, ns, due, sched=DAILY, armed=True, state='enabled', stop_seq=0):
    c.execute("INSERT INTO dormant_timers VALUES('o',?,?,?,1,?,?,0)", (ns, sched, state, 'conv-' + ns, due))
    if armed:
        c.execute("INSERT INTO durable_timer_authorities VALUES('o',?,1,?,?)", (ns, 'conv-' + ns, stop_seq))


class Watch(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.db = os.path.join(self.dir.name, 'core.sqlite3')
        self.state = os.path.join(self.dir.name, 'state', 'state.json')
        self.c = make_db(self.db)

    def tearDown(self):
        self.dir.cleanup()

    def stalled(self):
        self.c.commit()
        con = sqlite3.connect(f'file:{self.db}?mode=ro', uri=True)
        return tsw.evaluate(con, NOW)

    def test_armed_on_time_is_silent(self):
        add(self.c, 'a', NOW + H)
        add(self.c, 'b', NOW - 40 * H)  # 1.67 periods late: still within 2
        self.assertEqual(self.stalled()[0], [])

    def test_overdue_more_than_two_periods(self):
        add(self.c, 'a', NOW - 49 * H)
        self.assertEqual(self.stalled()[0], [('a', 1, 'next_due_overdue')])

    def test_weekday_calendar_period_is_three_days(self):
        add(self.c, 'a', NOW - 5 * DAY, WEEKDAYS)  # Fri-Mon gap is 3 days, so 6 days allowed
        self.assertEqual(self.stalled()[0], [])
        add(self.c, 'b', NOW - 7 * DAY, WEEKDAYS)
        self.assertEqual([s[0] for s in self.stalled()[0]], ['b'])

    def test_paused_until_2100_is_silent(self):
        add(self.c, 'a', NOW - 30 * DAY)
        add(self.c, 'b', NOW - 30 * DAY, armed=False)
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-a',4102444800000,0)")
        self.c.execute("INSERT INTO timer_policies VALUES('o','b',4102444800000,'[]',NULL)")
        stalled, counts = self.stalled()
        self.assertEqual(stalled, [])
        self.assertEqual(counts['paused'], 2)

    def test_pause_ended_recently_is_not_late(self):
        add(self.c, 'a', NOW - 30 * DAY)
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-a',?,0)", (NOW - H,))
        self.assertEqual(self.stalled()[0], [])

    def test_skip_date(self):
        add(self.c, 'a', NOW - 30 * DAY)
        self.c.execute("INSERT INTO timer_policies VALUES('o','a',NULL,?,'UTC')", (json.dumps(['2027-01-15']),))
        self.assertEqual(self.stalled()[0], [])  # NOW is 2027-01-15 UTC

    def test_not_armed_or_stop_boundary_mismatch(self):
        add(self.c, 'a', NOW + H, armed=False)
        add(self.c, 'b', NOW + H, stop_seq=0)
        self.c.execute("INSERT INTO production_stop_boundaries VALUES('o','conv-b','e1')")
        self.c.execute("INSERT INTO events VALUES('e1',1406)")
        self.assertEqual(sorted(self.stalled()[0]), [('a', 1, 'controller_not_armed'), ('b', 1, 'controller_not_armed')])

    def stop(self, conv, event, seq, key=None, revision=None, cancellation=True):
        self.c.execute("INSERT INTO production_stop_boundaries VALUES('o',?,?)", ('conv-' + conv, event))
        self.c.execute("INSERT INTO events VALUES(?,?)", (event, seq))
        if cancellation:
            self.c.execute("INSERT INTO production_cancellations VALUES(?,?,?)", (event, key, revision))

    def test_system_stops_do_not_revoke(self):
        # ORK-878 (otcan/orkestr #757): the same families Core's stop_revoked() treats as not the owner's.
        families = [('isolated-runtime-shutdown', None), ('work-deadline', None), ('release-724-a', 3),
                    ('forced-release-724', 3), ('lead-cleanup', 3), ('lead:ork878', 3),
                    ('platform/maintenance', 3), ('release_train/740', 3)]
        for i, (key, revision) in enumerate(families):
            add(self.c, f's{i}', NOW + H, stop_seq=10)
            self.stop(f's{i}', f'e{i}', 20, key, revision)
        self.assertEqual(self.stalled()[0], [])

    def test_owner_stops_revoke(self):
        # Guarded web-UI UUID, a guarded public key that reads like a runtime key, an upper-case UUID, and a
        # boundary without a cancellation record: all count as the owner's (fail closed).
        owner = [('6f9619ff-8b86-4011-b42d-00c04fc964ff', 2), ('isolated-runtime-shutdown', 2),
                 ('6F9619FF-8B86-4011-B42D-00C04FC964FF', 2), ('Release-724', 2)]
        for i, (key, revision) in enumerate(owner):
            add(self.c, f'o{i}', NOW + H, stop_seq=10)
            self.stop(f'o{i}', f'e{i}', 20, key, revision)
        add(self.c, 'n', NOW + H, stop_seq=10)
        self.stop('n', 'en', 20, cancellation=False)
        self.assertEqual(sorted(s[0] for s in self.stalled()[0]), ['n', 'o0', 'o1', 'o2', 'o3'])

    def test_owner_stop_before_cut_and_system_after_stays_armed(self):
        add(self.c, 'a', NOW + H, stop_seq=10)
        self.stop('a', 'e1', 10, '6f9619ff-8b86-4011-b42d-00c04fc964ff', 2)  # the enable cut itself
        self.stop('a', 'e2', 30, 'release-724-a', 3)
        add(self.c, 'b', NOW + H, stop_seq=10)
        self.stop('b', 'e3', 20, 'release-724-b', 3)
        self.stop('b', 'e4', 30, '6f9619ff-8b86-4011-b42d-00c04fc964ff', 2)  # owner Stop after a system one
        self.assertEqual(self.stalled()[0], [('b', 1, 'controller_not_armed')])

    def test_cut_ahead_of_every_boundary_is_not_armed(self):
        add(self.c, 'a', NOW + H, stop_seq=5)
        add(self.c, 'b', NOW + H, stop_seq=50)
        self.stop('b', 'e1', 40, None, None)
        self.assertEqual(sorted(s[0] for s in self.stalled()[0]), ['a', 'b'])

    def test_tracker_scan_authority_survives_system_stop(self):
        add(self.c, 'a', NOW + H, armed=False)
        add(self.c, 'b', NOW + H, armed=False)
        self.c.execute("INSERT INTO tracker_scan_authorities VALUES('o','a',1,'conv-a',0)")
        self.c.execute("INSERT INTO tracker_scan_authorities VALUES('o','b',1,'conv-b',0)")
        self.stop('a', 'e1', 7, 'isolated-runtime-shutdown', None)
        self.stop('b', 'e2', 7, '6f9619ff-8b86-4011-b42d-00c04fc964ff', 2)
        self.assertEqual([s[0] for s in self.stalled()[0]], ['b'])

    def test_disabled_timers_ignored(self):
        add(self.c, 'a', NOW - 99 * DAY, armed=False, state='disabled')
        self.assertEqual(self.stalled()[0], [])

    def test_dedupe_and_recovery(self):
        add(self.c, 'a', NOW - 99 * DAY)
        self.c.commit()
        calls = []
        runner = lambda cmd, **k: calls.append(cmd)
        self.assertEqual(tsw.run(self.db, self.state, False, NOW, runner)[1], 1)
        self.assertEqual(tsw.run(self.db, self.state, False, NOW + H, runner)[1], 0)
        self.assertEqual(len(calls), 1)
        self.assertIn('v2-timer-stall:a:1', calls[0])
        self.assertEqual(tsw.run(self.db, self.state, False, NOW + 13 * H, runner)[1], 1)  # renotify after 12 h
        self.c.execute("UPDATE dormant_timers SET next_due_ms=?", (NOW + 14 * H,))
        self.c.commit()
        tsw.run(self.db, self.state, False, NOW + 14 * H, runner)
        self.assertEqual(json.loads(Path(self.state).read_text()), {})

    def test_dry_run_sends_and_writes_nothing(self):
        add(self.c, 'a', NOW - 99 * DAY)
        self.c.commit()
        calls = []
        counts, sent, _ = tsw.run(self.db, self.state, True, NOW, lambda *a, **k: calls.append(a))
        self.assertEqual((counts['stalled'], sent, calls), (1, 0, []))
        self.assertFalse(os.path.exists(self.state))

    def test_interval_and_utc_clock_periods(self):
        add(self.c, 'a', NOW - 3 * H, json.dumps(['interval', H]))       # 3 periods late
        add(self.c, 'b', NOW - 90 * 60_000, json.dumps(['interval', H]))  # 1.5 periods: fine
        add(self.c, 'c', NOW - 3 * DAY, json.dumps(['utc_clock', False, 600]))
        add(self.c, 'd', NOW - 10 * DAY, json.dumps(['utc_clock', True, 600]))
        add(self.c, 'e', NOW - 15 * DAY, json.dumps(['utc_clock', True, 600]))
        self.assertEqual(sorted(s[0] for s in self.stalled()[0]), ['a', 'c', 'e'])

    def test_stale_due_on_skipped_date_still_alerts(self):
        add(self.c, 'a', NOW - 10 * DAY)
        add(self.c, 'b', NOW - 2 * DAY)
        self.c.execute("INSERT INTO timer_policies VALUES('o','a',NULL,?,'UTC')", (json.dumps(['2027-01-05']),))  # NOW-10d
        self.c.execute("INSERT INTO timer_policies VALUES('o','b',NULL,?,'UTC')", (json.dumps(['2027-01-13']),))  # due day of b
        self.assertEqual([s[0] for s in self.stalled()[0]], ['a'])

    def test_tracker_scan_authority_counts_as_armed(self):
        add(self.c, 'a', NOW + H, armed=False)
        add(self.c, 'b', NOW + H, armed=False)
        self.c.execute("INSERT INTO tracker_scan_authorities VALUES('o','a',1,'conv-a',0)")
        self.c.execute("INSERT INTO tracker_scan_authorities VALUES('o','b',1,'conv-b',0)")
        self.c.execute("INSERT INTO production_stop_boundaries VALUES('o','conv-b','e1')")
        self.c.execute("INSERT INTO events VALUES('e1',7)")
        self.assertEqual([s[0] for s in self.stalled()[0]], ['b'])

    def test_notify_failure_does_not_abort_and_state_is_written(self):
        add(self.c, 'a', NOW - 99 * DAY)
        add(self.c, 'b', NOW - 99 * DAY)
        self.c.commit()
        import subprocess
        def runner(cmd, **k):
            if 'v2-timer-stall:a:1' in cmd:
                raise subprocess.CalledProcessError(1, cmd)
        counts, sent, failed = tsw.run(self.db, self.state, False, NOW, runner)
        self.assertEqual((sent, failed), (1, 1))
        self.assertEqual(list(json.loads(Path(self.state).read_text())), ['b:1'])

    def test_many_stalls_collapse_into_one_alert(self):
        for i in range(8):
            add(self.c, f'n{i}', NOW - 99 * DAY)
        self.c.commit()
        calls = []
        counts, sent, failed = tsw.run(self.db, self.state, False, NOW, lambda cmd, **k: calls.append(cmd))
        self.assertEqual((sent, failed, len(calls)), (1, 0, 1))
        self.assertIn('v2-timer-stall:many', calls[0])
        self.assertEqual(tsw.run(self.db, self.state, False, NOW + H, lambda *a, **k: calls.append(1))[1], 0)

    def test_unavailable_core_is_skipped_run(self):
        self.assertEqual(tsw.run(os.path.join(self.dir.name, 'missing.sqlite3'), self.state, False, NOW)[1:], (0, 0))

    def test_long_pause_one_info_line_per_day_and_stall_logic_unchanged(self):
        add(self.c, 'a', NOW - 30 * DAY)
        add(self.c, 'b', NOW - 30 * DAY)
        add(self.c, 'c', NOW - 30 * DAY)
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-a',4102444800000,?)", (NOW - 3 * DAY,))
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-b',?,?)", (NOW + 10 * DAY, NOW))  # short
        self.c.execute("INSERT INTO conversation_directory VALUES(1,'conv-a','Chat A')")
        self.c.commit()
        calls = []
        runner = lambda cmd, **k: calls.append(cmd)
        counts, sent, failed = tsw.run(self.db, self.state, False, NOW, runner)
        self.assertEqual((counts['long_pauses'], counts['stalled'], sent), (1, 1, 1))  # c stalls (warn); sent counts stall alerts only
        info = [c for c in calls if 'v2-timer-long-pause:conv-a' in c]
        self.assertEqual(len(info), 1)
        self.assertEqual(info[0][info[0].index('--severity') + 1], 'info')
        self.assertIn('Chat A', ' '.join(info[0]))
        self.assertFalse([c for c in calls if 'v2-timer-long-pause:conv-b' in c])
        tsw.run(self.db, self.state, False, NOW + H, runner)
        self.assertEqual(len([c for c in calls if 'long-pause' in ' '.join(c)]), 1)  # deduped
        tsw.run(self.db, self.state, False, NOW + DAY + H, runner)
        self.assertEqual(len([c for c in calls if 'long-pause' in ' '.join(c)]), 2)  # next day

    def test_long_pause_without_enabled_timers_and_dry_run_silent(self):
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-z',4102444800000,?)", (NOW,))
        add(self.c, 'a', NOW + H)
        self.c.execute("INSERT INTO conversation_timer_pauses VALUES('o','conv-a',4102444800000,?)", (NOW,))
        self.c.commit()
        calls = []
        counts, sent, _ = tsw.run(self.db, self.state, True, NOW, lambda *a, **k: calls.append(a))
        self.assertEqual((counts['long_pauses'], sent, calls), (1, 0, []))


if __name__ == '__main__':
    unittest.main()
