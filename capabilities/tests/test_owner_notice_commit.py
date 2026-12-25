"""Replay an interrupted owner outbox publication against carried episode state."""
from argparse import Namespace
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'platform.owner-notify/bin'))
from custody import open_router


def notice():
    return Namespace(key='fixture:problem', severity='warn', title='Fixture alert',
                     body='', summary='', link='', email_subject='')


class OwnerNoticeCommitTests(unittest.TestCase):
    def test_spool_failure_leaves_retryable_notice_and_episode(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            carried = {'fixture:earlier': {'active': True, 'sent_at': 1}}
            (root / 'state.json').write_text(json.dumps(carried))
            router = open_router(root, [], {}, {}, None)
            with patch.object(router, 'spool_write', side_effect=OSError('synthetic spool failure')):
                with self.assertRaises(OSError):
                    router.enqueue(notice(), {})
            self.assertEqual(router.load_state(), carried)
            self.assertEqual(list(router.spool.glob('*.json')), [])
            self.assertFalse((root / 'custody.json').exists())

            # Restart before retrying. The retry repairs publication and
            # acknowledges the original notice without applying cooldown.
            router = open_router(root, [], {}, {}, None)
            self.assertEqual(router.enqueue(notice(), {}), 'queued (recovered)')
            self.assertTrue(router.enqueue(notice(), {}).startswith('suppressed (cooldown)'))
            self.assertEqual(router.load_state()['fixture:earlier'], carried['fixture:earlier'])
            self.assertTrue(router.load_state()['fixture:problem']['active'])
            [item] = router.spool.glob('*.json')
            self.assertEqual(json.loads(item.read_bytes())['key'], 'fixture:problem')
            self.assertFalse(router.enqueue_journal.exists())


if __name__ == '__main__':
    unittest.main()
