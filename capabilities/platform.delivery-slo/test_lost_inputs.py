import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.dont_write_bytecode = True
import lost_inputs as li  # noqa: E402


def ts(value):
    return value if isinstance(value, (int, float)) else None


def export(refusal=None, kind=None, outcome='delivered', delivered_at=1500):
    message = dict(phase='final_answer')
    if refusal:
        message.update(kind='notice', refusal=refusal)
    elif kind:
        message['kind'] = kind
    ack = dict(outcome=outcome, deliveredAt=delivered_at) if outcome else None
    return dict(message=message, outcome=outcome, ack=ack)


class Refusal(unittest.TestCase):
    def test_refused_input_with_a_delivered_notice(self):
        head = dict(refused=dict(reason='window_setup_failed', phase='running', atMs=1))
        got = li.refusal_of(head, [export(refusal='window_setup_failed')], ts)
        self.assertEqual(got, dict(reason='window_setup_failed', notice='delivered', notice_at=1500))

    def test_notice_not_yet_acknowledged_or_missing(self):
        head = dict(refused=dict(reason='deep_run_cancelled'))
        self.assertEqual(li.refusal_of(head, [export(refusal='deep_run_cancelled', outcome='uncertain')], ts)['notice'],
                         'uncertain')
        self.assertEqual(li.refusal_of(head, [], ts)['notice'], 'none')
        # A real answer export is not the refusal notice.
        self.assertEqual(li.refusal_of(head, [export()], ts)['notice'], 'none')

    def test_not_refused(self):
        self.assertIsNone(li.refusal_of(dict(phase='completed'), [export()], ts))
        self.assertIsNone(li.refusal_of(dict(refused=True), [], ts))


class LocalReplies(unittest.TestCase):
    def test_only_delivered_real_reply_copies(self):
        inputs = {
            'p1': dict(remote_id='copy-1', origin='timer', local_reply_for=dict(source='thread_bridge_message')),
            'p2': dict(remote_id='copy-2', origin='timer', local_reply_for=dict(source='thread_bridge_message')),
            'p3': dict(remote_id='copy-3', origin='timer', local_reply_for=dict(source='cli')),
            'p4': dict(remote_id='timer-4', origin='timer'),                       # an ordinary timer answer
            'p5': dict(remote_id='copy-5', origin='timer', local_reply_for=dict(source='cli')),
        }
        finals = {'copy-1': [export(delivered_at=2000)],
                  'copy-2': [export(refusal='window_setup_failed', delivered_at=2100)],   # a copied notice
                  'copy-3': [export(outcome='uncertain', delivered_at=2200)],             # not delivered
                  'timer-4': [export(delivered_at=2300)],
                  'copy-5': [export(delivered_at=1900)]}
        self.assertEqual(li.local_reply_times(inputs, finals, ts), [1900, 2000])


class Overtaken(unittest.TestCase):
    def rows(self):
        lost = dict(arrived=1000, delivered=None, author='a')
        rows = [lost,
                dict(arrived=900, delivered=950, author='a'),       # earlier input: never overtakes
                dict(arrived=1100, delivered=4000, author='b'),     # someone else's answer
                dict(arrived=1200, delivered=None, author='a')]     # re-sent but itself lost
        return lost, rows

    def test_open_without_a_later_reply(self):
        lost, rows = self.rows()
        self.assertIsNone(li.overtaken_at(lost, rows, [], now=20000))

    def test_the_same_authors_later_answered_input_overtakes(self):
        lost, rows = self.rows()
        rows.append(dict(arrived=1300, delivered=1800, author='a'))
        self.assertEqual(li.overtaken_at(lost, rows, [], now=20000), 1800)

    def test_a_copied_connected_assistant_reply_overtakes(self):
        lost, rows = self.rows()
        self.assertEqual(li.overtaken_at(lost, rows, [500, 1700, 2500], now=20000), 1700)

    def test_only_within_the_window_and_before_now(self):
        lost, rows = self.rows()
        late = lost['arrived'] + li.OVERTAKEN_WINDOW_S + 1
        self.assertIsNone(li.overtaken_at(lost, rows, [late], now=late + 10))
        self.assertIsNone(li.overtaken_at(lost, rows, [1700], now=1600))

    def test_split_and_reason_text(self):
        rows = [dict(reason='window_setup_failed', notice='delivered', overtaken_at=1700),
                dict(reason='window_setup_failed', notice='delivered', overtaken_at=None),
                dict(reason='window_setup_failed', notice='none', overtaken_at=1800),
                dict(reason='deep_run_cancelled', notice='delivered', overtaken_at=1900)]
        got = li.split(rows)
        self.assertEqual((got['open'], got['overtaken'], got['noticed']), (1, 3, 3))
        self.assertEqual(li.reasons_text(got['reasons']), 'window_setup_failed x3, deep_run_cancelled')
        self.assertEqual(li.reason(dict(status='input_refused', refusal=dict(reason='deep_run_cancelled'))),
                         'deep_run_cancelled')
        self.assertEqual(li.reason(dict(status='missing_final_over_10min', refusal=None)), 'missing_final_over_10min')


if __name__ == '__main__':
    unittest.main()
