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
from receipt_transport import DeliveryQueue, ReceiptTransport
from router import DELIVERY_RESULT_LIMIT, delivery_result, render_batch, route_fallback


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

    def test_burst_drains_in_bounded_batches_and_critical_notice_moves_ahead(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            config = {'threadId': 'fixture-thread'}
            target = '00000000-0000-0000-0000-000000000001'
            queue = DeliveryQueue(root / 'delivery', config['threadId'], target)
            transport = ReceiptTransport(queue.submit, queue.lookup)
            router = open_router(root, [], {}, {}, transport)
            for index in range(32):
                args = notice(f'fixture:burst:{index}')
                args.title = f'Burst warning {index:02}'
                args.route = 'immediate'
                # Include multibyte and escaped characters in the encoded result.
                args.summary = ('⚠"\\' * 40 + '\n') * 3
                self.assertTrue(router.enqueue(args, config).startswith('queued'))
            queued = [json.loads(path.read_bytes()) for path in router.spool.glob('*.json')]
            self.assertGreater(len(render_batch(queued).encode()), 20_000)
            self.assertEqual(router.flush(config, 0, False), 1)
            first = queue.claim()
            self.assertIsNotNone(first)
            urgent = notice('fixture:critical', 'crit')
            urgent.title = 'Later critical owner notice'
            router.enqueue(urgent, config)

            texts, events = [], set()
            for index in range(33):
                router = open_router(root, [], {}, {}, transport)
                status = router.flush(config, 0, False)
                batch = queue.claim()
                if batch is None and status == 0:
                    break
                self.assertIsNotNone(batch)
                effect = batch['effect']
                self.assertLess(len(delivery_result(effect, target)), DELIVERY_RESULT_LIMIT)
                self.assertNotIn(effect['event_id'], events)
                events.add(effect['event_id'])
                texts.append(effect['text'])
                if index == 0:
                    self.assertEqual(batch, first)
                    self.assertNotIn(urgent.title, effect['text'])
                if index == 1:
                    self.assertIn(urgent.title, effect['text'])
                # Retry from durable state with no acknowledgement for this effect.
                self.assertEqual(router.flush(config, 0, False), 1)
                self.assertEqual(queue.claim(), batch)
                post = f'00000000-0000-0000-0000-{index + 1:012x}'
                queue.committed(effect['event_id'], post)
                queue.committed(effect['event_id'], post)
                self.assertEqual(router.flush(config, 0, False), 0)
            else:
                self.fail('owner notice backlog did not drain')
            self.assertGreater(len(texts), 2)
            combined = '\n'.join(texts)
            for index in range(32):
                self.assertEqual(combined.count(f'Burst warning {index:02}'), 1)
            self.assertEqual(combined.count(urgent.title), 1)
            for name in ('spool', 'retry', 'inflight'):
                self.assertEqual(list((root / name).glob('*.json')), [])

    def test_single_oversize_notice_reserves_room_for_route_fallback(self):
        from router import bounded_batch

        target = 'fixture-other-thread'
        item = dict(severity='crit', rendered='🚨' + ('"⚠' * 4000))
        [bounded] = bounded_batch([item], target)
        text = route_fallback(target) + render_batch([bounded])
        self.assertLess(len(delivery_result(dict(event_id='owner:' + '0' * 64, text=text),
                                            '00000000-0000-0000-0000-000000000001')),
                        DELIVERY_RESULT_LIMIT)
        self.assertTrue(bounded['rendered'].endswith('…'))
        self.assertTrue(bounded['rendered'].startswith('🚨'))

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
