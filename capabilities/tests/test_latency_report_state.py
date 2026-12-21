"""The scheduled latency report publishes once per Berlin date, keyed by capability state."""
from datetime import datetime
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from zoneinfo import ZoneInfo

from test_w1_11e_rewrites import load

BERLIN = ZoneInfo('Europe/Berlin')
# 2026-12-18 20:00 Berlin, the scheduled slot.
SLOT = datetime(2026, 12, 18, 20, 0, tzinfo=BERLIN).timestamp()
DAY = 86_400


class LatencyReportState(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.evidence = root / 'evidence'
        self.state = root / 'state'
        self.evidence.mkdir()
        self.state.mkdir()
        (self.evidence / 'monitor.json').write_text(json.dumps({'activation_at': '2026-12-01T00:00:00Z'}))
        self.watch = load('platform.latency-report')
        self.collected = []
        for name, value in (('collect', self.collect), ('render_report', self.render)):
            patcher = patch.object(self.watch, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.notices = []

    def collect(self, root, since, now, pages, config):
        self.collected.append(now)
        return {}, {}, {}

    def render(self, audit, fast, alias, names, now, since, coordinator):
        return f'report for {now}\n', 'Daily latency', 'summary'

    def publish(self, now):
        return self.watch.publish(now, self.evidence, self.state, self.notices.append)

    def recorded(self):
        return json.loads((self.state / 'state.json').read_bytes())

    def test_missing_state_publishes_once_and_records_the_berlin_date(self):
        self.publish(SLOT)
        self.assertEqual(len(self.notices), 1)
        self.assertEqual(self.recorded(), {'format': 'orkestr-latency-report-state-v1',
                                           'last_report_date': '2026-12-18', 'last_report_at': SLOT})
        self.assertTrue((self.state / '2026-12-18.md').is_file())
        self.assertEqual(self.publish(SLOT + 60), None)
        self.assertEqual(len(self.notices), 1)
        self.assertEqual(self.collected, [SLOT])
        self.assertEqual(oct((self.state / 'state.json').stat().st_mode & 0o777), '0o600')

    def test_same_berlin_date_skips_and_the_next_date_publishes(self):
        # The cut seeds the date of the newest legacy report.
        (self.state / 'state.json').write_text(json.dumps({
            'format': 'orkestr-latency-report-state-v1', 'last_report_date': '2026-12-18',
            'last_report_at': SLOT - 30}))
        self.assertIsNone(self.publish(SLOT))
        # 00:30 Berlin on the same date is 23:30 UTC the day before; the Berlin date decides.
        self.assertIsNone(self.publish(SLOT - 19 * 3600 - 30 * 60))
        self.assertEqual(self.notices, [])
        self.publish(SLOT + DAY)
        self.assertEqual(len(self.notices), 1)
        self.assertEqual(self.recorded()['last_report_date'], '2026-12-19')
        self.assertEqual(self.recorded()['last_report_at'], SLOT + DAY)
        self.publish(SLOT + DAY + 120)
        self.assertEqual(len(self.notices), 1)

    def test_corrupt_or_foreign_state_publishes_once(self):
        for raw in (b'{not json', b'[]', json.dumps({'format': 'other', 'last_report_date': '2026-12-18'}).encode(),
                    json.dumps({'format': 'orkestr-latency-report-state-v1'}).encode()):
            with self.subTest(raw=raw):
                self.notices.clear()
                (self.state / 'state.json').write_bytes(raw)
                self.publish(SLOT)
                self.publish(SLOT + 60)
                self.assertEqual(len(self.notices), 1)
                self.assertEqual(self.recorded()['last_report_date'], '2026-12-18')

    def test_failed_notice_records_nothing(self):
        def refused(args):
            raise OSError('owner_notice_refused')
        with self.assertRaises(OSError):
            self.watch.publish(SLOT, self.evidence, self.state, refused)
        self.assertFalse((self.state / 'state.json').exists())
        self.publish(SLOT + 60)
        self.assertEqual(len(self.notices), 1)


if __name__ == '__main__':
    unittest.main()
