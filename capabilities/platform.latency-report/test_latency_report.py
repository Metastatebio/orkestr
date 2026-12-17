import json
import os
import sqlite3
import sys
import tempfile
import types
import unittest
from contextlib import closing
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
# latency_report imports the host-only delivery_evidence module; the test needs just ro() and closing().
stub = types.ModuleType('delivery_evidence')
stub.closing = closing
stub.ro = lambda path: _ro(path)


def _ro(path):
    db = sqlite3.connect('file:%s?mode=ro' % path, uri=True)
    db.row_factory = sqlite3.Row
    return db


sys.modules['delivery_evidence'] = stub
sys.path.insert(0, HERE)
import latency_report  # noqa: E402


def row(binding, arrived, status, evidence=None, latency=None):
    return dict(binding=binding, remote_id='r%d' % arrived, arrived_at=arrived, status=status,
                evidence=evidence or {}, latency_seconds=latency)


class CoordinatorAnswers(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        d = Path(self.dir.name)
        (d / 'bindings').mkdir()
        (d / 'bindings' / 'b1.json').write_text(json.dumps(dict(conversation_id='c1')))
        (d / 'bindings' / 'b2.json').write_text(json.dumps(dict(conversation_id='c2')))
        db = sqlite3.connect(d / 'core.sqlite3')
        db.execute('CREATE TABLE conversation_posts (conversation_id TEXT, author TEXT, created_ms INT, delivered_ms INT)')
        for conv, author, created, delivered in [
                ('c1', 'operator', 1_000_000, 1_000_100),   # alert: never an answer
                ('c1', 'coordinator', 1_300_000, 1_310_000),
                ('c1', 'coordinator', 1_900_000, None),
                ('c2', 'coordinator', 1_200_000, 1_200_000)]:
            db.execute('INSERT INTO conversation_posts VALUES (?,?,?,?)', (conv, author, created, delivered))
        db.commit()
        db.close()
        self.config = dict(bindings_dir=str(d / 'bindings'), core_store=str(d / 'core.sqlite3'))

    def tearDown(self):
        self.dir.cleanup()

    def test_only_coordinator_posts_delivery_time_preferred(self):
        got = latency_report.coordinator_answers(self.config, {'b1', 'b2'}, since=0)
        self.assertEqual(got['b1'], [1310.0, 1900.0])
        self.assertEqual(got['b2'], [1200.0])

    def test_window_start_excludes_old_posts(self):
        got = latency_report.coordinator_answers(self.config, {'b1'}, since=1500)
        self.assertEqual(got['b1'], [1900.0])

    def test_build_counts_first_post_after_input_as_final(self):
        audit = dict(records=[row('b1', 1000, 'unexpected_no_reply'),     # answered at 1310 -> 310 s
                              row('b1', 1500, 'legitimate_no_reply'),     # answered at 1900 -> 400 s
                              row('b1', 2000, 'unexpected_no_reply'),     # no later post: still lost
                              row('b2', 1000, 'delivered_on_time', dict(delivered_at=1050), 50)])
        chats = latency_report.build(audit, {}, {}, {'b1': 'Rust', 'b2': 'Other'}, now=3000,
                                     coordinator={'b1': [1310.0, 1900.0], 'b2': [1200.0]})
        rust = next(c for c in chats if c['name'] == 'Rust')
        self.assertEqual((rust['inputs'], rust['lost'], rust['silent'], rust['final']['count']), (3, 1, 0, 2))
        self.assertEqual(rust['final']['max'], 400)
        other = next(c for c in chats if c['name'] == 'Other')
        self.assertEqual(other['final']['p50'], 50)   # a real delivered final is not replaced by a post

    def test_without_coordinator_posts_unchanged(self):
        audit = dict(records=[row('b1', 1000, 'unexpected_no_reply')])
        chats = latency_report.build(audit, {}, {}, {'b1': 'Rust'}, now=3000)
        self.assertEqual(chats[0]['lost'], 1)


def refused(binding, arrived, reason, author='owner', notice='delivered'):
    value = row(binding, arrived, 'input_refused')
    value.update(author_key=author, refusal=dict(reason=reason, notice=notice, notice_at=arrived + 600))
    return value


def answered(binding, arrived, delivered, author='owner'):
    value = row(binding, arrived, 'delivered_on_time', dict(delivered_at=delivered), delivered - arrived)
    value['author_key'] = author
    return value


class LostSplit(unittest.TestCase):
    """The 27 Nov shape: five refused inputs, each with its notice delivered."""

    def setUp(self):
        records = [
            refused('m', 10_000, 'window_setup_failed'), refused('m', 11_000, 'window_setup_failed'),
            answered('m', 11_500, 13_000),                       # the same author's later input answered
            refused('d', 20_000, 'continuation_admission_requires_review'),   # nothing later: open
            refused('r', 30_000, 'window_setup_failed'), answered('r', 30_018, 30_600),
            refused('p', 40_000, 'deep_run_cancelled'),
            answered('p', 41_000, 41_500, author='member'),      # someone else's answer does not count
            answered('p', 42_000, 42_500)]                       # the owner re-sent it and got the answer
        self.audit = dict(records=records, source_errors=[], local_replies={'d': [5_000]})
        names = dict(m='Moteks', d='Dance', r='Radar', p='PA')
        self.chats = latency_report.build(self.audit, {}, {}, names, now=60_000)

    def chat(self, name):
        return next(c for c in self.chats if c['name'] == name)

    def test_per_chat_split(self):
        moteks = self.chat('Moteks')
        self.assertEqual(moteks['lost'], 2)
        self.assertEqual(moteks['lost_split']['reasons'], {'window_setup_failed': 2})
        self.assertEqual((moteks['lost_split']['open'], moteks['lost_split']['noticed']), (0, 2))
        self.assertEqual([r['overtaken_at'] for r in moteks['lost_rows']], [13_000, 13_000])
        self.assertEqual(self.chat('Dance')['lost_split']['open'], 1, 'a reply before the input never overtakes it')
        self.assertEqual(self.chat('PA')['lost_rows'][0]['overtaken_at'], 42_500)
        self.assertEqual(self.chats[0]['name'], 'Dance', 'open lost inputs sort first')

    def test_connected_assistant_reply_overtakes(self):
        self.audit['local_replies'] = {'d': [20_700]}
        chats = latency_report.build(self.audit, {}, {}, dict(m='M', d='Dance', r='R', p='P'), now=60_000)
        dance = next(c for c in chats if c['name'] == 'Dance')
        self.assertEqual(dance['lost_split']['open'], 0)

    def test_report_and_summary_show_reasons_notices_and_open(self):
        report = latency_report.markdown(self.chats, self.audit, 0, 60_000)
        self.assertIn('lost=5 (open=1 overtaken=4 notice_sent=5)', report)
        self.assertIn('## Lost inputs by reason', report)
        self.assertIn('- window_setup_failed: 3 (notice sent 3, overtaken 3, open 0)', report)
        self.assertIn('LOST (continuation_admission_requires_review; notice sent; open, no final after', report)
        self.assertIn('LOST (deep_run_cancelled; notice sent; overtaken by a reply at', report)
        _, text = latency_report.summary(self.chats, self.audit, 60_000)
        head = text.splitlines()[0]
        self.assertIn('lost 5 (open 1, notices 5/5; window_setup_failed x3, '
                      'continuation_admission_requires_review, deep_run_cancelled)', head)
        self.assertIn('Moteks', text)
        self.assertIn('lost:2[window_setup_failed x2]', text)
        self.assertIn('lost:1[continuation_admission_requires_review] open:1', text)

    def test_no_lost_keeps_the_old_summary(self):
        audit = dict(records=[answered('m', 1000, 1100)], source_errors=[])
        chats = latency_report.build(audit, {}, {}, {'m': 'Moteks'}, now=3000)
        _, text = latency_report.summary(chats, audit, 3000)
        self.assertIn('lost 0, chats 1', text)
        self.assertNotIn('lost:', text)


if __name__ == '__main__':
    unittest.main()
