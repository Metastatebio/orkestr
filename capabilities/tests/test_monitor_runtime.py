"""Check custody and fail-closed boundaries for the alert monitor runners."""
from argparse import Namespace
import hashlib
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from unittest import TestCase, main

CAPS = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(CAPS / package / 'bin') for package in
                ('platform.owner-notify', 'platform.window-queue-watch')]
from custody import open_router
from evidence import Evidence
from receipt_transport import ReceiptTransport


def notice(key, severity='warn'):
    return Namespace(key=key, severity=severity, title='Fixture alert', summary='Fixture observation',
                     body='', link='', email_subject='', impact='None', action='Review the observation.')


class MonitorRuntime(TestCase):
    def test_owner_case_and_digest_custody_survive_reopening(self):
        with TemporaryDirectory() as root:
            router = open_router(root, [], [], {'unit': 'fixture.service'}, None)
            args = notice('fixture:digest', 'info')
            args.route = 'digest'
            result = router.enqueue(args, {})
            self.assertTrue(result.startswith('digest (queued'))
            resumed = open_router(root, [], [], {'unit': 'fixture.service'}, None)
            [item] = resumed.policy.pending_digest()
            self.assertEqual(item['case_id'], '#C-0001')
            self.assertEqual(len(json.loads(item['refs'])), 1)

    def test_fallback_waits_for_terminal_evidence_and_keeps_the_batch_fixed(self):
        with TemporaryDirectory() as root:
            config = {'threadId': 'fixture-thread', 'chatId': 'fixture-chat', 'emailTo': 'fixture@example.invalid'}
            receipts, attempts = {}, []

            def submit(channel, identifier, destination, payload):
                attempts.append((channel, payload))
                receipt = {'channel': channel, 'attempt': identifier, 'destination': destination,
                           'status': 'accepted'}
                receipts[channel, identifier] = receipt
                return receipt

            transport = ReceiptTransport(submit, lambda channel, item: receipts.get((channel, item)))
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            router.enqueue(notice('fixture:first'), config)
            self.assertEqual(router.flush(config, 0, False), 1)
            self.assertEqual([attempt[0] for attempt in attempts], ['core'])
            router.enqueue(notice('fixture:new'), config)
            [core] = receipts.values()
            core['status'] = 'rejected'
            self.assertEqual(router.flush(config, 0, False), 1)
            self.assertEqual([attempt[0] for attempt in attempts], ['core', 'whatsapp'])
            whatsapp = next(r for r in receipts.values() if r['channel'] == 'whatsapp')
            whatsapp.update(status='delivered', provider_id='fixture-message-id')
            self.assertEqual(router.flush(config, 0, False), 0)
            self.assertFalse((Path(root) / 'frozen-batch.json').exists())
            self.assertEqual(len(list((Path(root) / 'spool').glob('*.json'))), 1)

    def test_window_capsule_cannot_advance_a_different_checkpoint(self):
        with TemporaryDirectory() as root:
            state = Path(root) / 'state.json'
            state.write_text('{"seen":[]}')
            digest = hashlib.sha256(state.read_bytes()).hexdigest()
            path = Path(root) / 'evidence.json'
            path.write_text(json.dumps({'format': 'orkestr-window-evidence-v1', 'checkpoint': digest,
                                        'captured_ms': 1000, 'journal': {'from_cursor': None, 'items': [],
                                                                         'cursor': None}}))
            path.chmod(0o600)
            evidence = Evidence(path, state, clock=lambda: 1_000_000_000, uid=os.geteuid())
            self.assertEqual(evidence.journal(None, {})['items'], [])
            state.write_text('{"seen":[],"journal_cursor":"next"}')
            with self.assertRaisesRegex(ValueError, 'checkpoint'):
                evidence.journal(None, {})


if __name__ == '__main__':
    main()
