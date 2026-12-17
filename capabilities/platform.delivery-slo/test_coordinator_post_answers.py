import os
import sqlite3
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.dont_write_bytecode = True
import coordinator_receipts as cr  # noqa: E402
import delivery_evidence as de  # noqa: E402


def core():
    db = sqlite3.connect(':memory:')
    db.row_factory = sqlite3.Row
    db.execute('CREATE TABLE conversation_posts (conversation_id TEXT, author TEXT, created_ms INT, delivered_ms INT)')
    for row in [('c1', 'operator', 1_000_000, 1_000_100), ('c1', 'coordinator', 1_300_000, 1_310_000),
                ('c1', 'coordinator', 1_900_000, None), ('c2', 'coordinator', 1_200_000, 1_200_000)]:
        db.execute('INSERT INTO conversation_posts VALUES (?,?,?,?)', row)
    return db


class CoordinatorPostAnswers(unittest.TestCase):
    def test_only_coordinator_posts_same_conversation(self):
        self.assertEqual(cr.coordinator_post_times(core(), 'c1'), [1310.0, 1900.0])
        self.assertEqual(cr.coordinator_post_times(core(), 'c2'), [1200.0])
        self.assertEqual(cr.coordinator_post_times(core(), 'c3'), [])

    def test_since_excludes_old_posts(self):
        self.assertEqual(cr.coordinator_post_times(core(), 'c1', since=1500), [1900.0])

    def test_proof_is_first_post_after_input(self):
        self.assertEqual(cr.coordinator_post_proof([1310.0, 1900.0], 1500, 3000)['delivered_at'], 1900.0)
        self.assertEqual(cr.coordinator_post_proof([1310.0, 1900.0], 1000, 3000)['delivered_at'], 1310.0)
        self.assertIsNone(cr.coordinator_post_proof([1310.0], 2000, 3000))       # only an earlier post
        self.assertIsNone(cr.coordinator_post_proof([5000.0], 2000, 3000))       # post still in the future
        self.assertIsNone(cr.coordinator_post_proof([], 2000, 3000))

    def row(self, proof, no_reply=True, **extra):
        base = dict(key='k', binding='b', public_id='p', remote_id='r', arrived_at=1000, author_key=None,
                    honor_no_reply=True, addressed_to_bot=False, same_author_followup=False, proof=proof,
                    terminal_problem=None, no_reply=no_reply, coordinator_final_pending=False)
        base.update(extra)
        return base

    def test_attached_chat_no_reply_becomes_delivered(self):
        # collect() sets no_reply only while the proof is unverified, so a coordinator post clears it.
        proof = cr.coordinator_post_proof([1310.0], 1000, 3000)
        result = de.evaluate(self.row(proof, no_reply=False), 3000)
        self.assertEqual(result['status'], 'delivered_on_time')
        self.assertFalse(result['breach'])
        self.assertEqual(result['latency_seconds'], 310.0)

    def test_without_post_unexpected_no_reply_stays_a_breach(self):
        result = de.evaluate(self.row({}, addressed_to_bot=True), 3000)
        self.assertEqual(result['status'], 'unexpected_no_reply')
        self.assertTrue(result['breach'])


if __name__ == '__main__':
    unittest.main()
