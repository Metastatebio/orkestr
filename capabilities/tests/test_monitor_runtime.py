"""Check custody and fail-closed boundaries for the alert monitor runners."""
from argparse import Namespace
import hashlib
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import struct
import sys
import time
from tempfile import TemporaryDirectory
from unittest import TestCase, main
from unittest.mock import patch

CAPS = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(CAPS / package / 'bin') for package in
                ('platform.owner-notify', 'platform.window-queue-watch')]
from custody import deliver_digest, open_router
from evidence import Evidence
from post_policy import render_digest
from receipt_transport import LEGACY_NOTICE, DeliveryQueue, LegacyHandoffTransport, ReceiptTransport
from router import DELIVERY_RESULT_LIMIT, DeliveryPending, delivery_result, delivery_size, render_batch, route_fallback

DIGEST_TARGET = '00000000-0000-0000-0000-000000000001'


def load_ingress():
    loader = SourceFileLoader('owner_notice_ingress', str(CAPS / 'platform.owner-notify/bin/notice-ingress'))
    module = module_from_spec(spec_from_loader(loader.name, loader))
    loader.exec_module(module)
    return module


def core_valid(text):
    """Core's post text rule: no control characters besides tab, newline and carriage return."""
    return bool(text.strip()) and not any(
        (ord(char) < 32 or 0x7f <= ord(char) <= 0x9f) and char not in '\n\r\t' for char in text)


class RootPeer:
    """The Root gateway's reply frame on the private ingress socket."""

    def __init__(self, frame):
        self.frame, self.replies = json.dumps(frame).encode(), []

    def settimeout(self, _seconds):
        pass

    def getsockopt(self, *_args):
        return struct.pack('3i', os.getpid(), 0, 0)

    def recv(self, _limit):
        return self.frame

    def sendall(self, raw):
        self.replies.append(raw)


def notice(key, severity='warn'):
    return Namespace(key=key, severity=severity, title='Fixture alert', summary='Fixture observation',
                     body='', link='', email_subject='', impact='None', action='Review the observation.')


def digest_fixture(root, count=15):
    """Queue the reviewed oversize daily digest: 15 items of about 500 bytes each."""
    queue = DeliveryQueue(root / 'delivery', 'fixture', DIGEST_TARGET)
    transport = ReceiptTransport(queue.submit, queue.lookup)
    router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
    config = {'threadId': 'fixture'}
    for index in range(count):
        args = notice(f'fixture:digest:{index}', 'info')
        args.route = 'digest'
        args.summary = ('Evidence ' * 70) + str(index)
        assert router.enqueue(args, config).startswith('digest (queued')
    return queue, transport, config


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

    def test_scheduled_digest_posts_bounded_parts_and_settles_each_receipt(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            queue, transport, config = digest_fixture(root)
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            items = router.policy.pending_digest()
            self.assertGreater(delivery_size(render_digest(items)), DELIVERY_RESULT_LIMIT)

            texts, events, remaining = [], set(), len(items)
            for index in range(len(items) + 1):
                # Reopen from durable state before every pass.
                router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
                if deliver_digest(router, config):
                    self.assertIsNone(queue.claim())
                    break
                batch = queue.claim()
                self.assertIsNotNone(batch)
                effect = batch['effect']
                self.assertLess(len(delivery_result(effect, DIGEST_TARGET)), DELIVERY_RESULT_LIMIT)
                self.assertNotIn(effect['event_id'], events)
                events.add(effect['event_id'])
                texts.append(effect['text'])
                # Without an acknowledgement, a retry replays the same part.
                self.assertFalse(deliver_digest(router, config))
                self.assertEqual(queue.claim(), batch)
                part = json.loads((root / 'pending-digest.json').read_bytes())['parts'][index]
                self.assertEqual(part['text'], effect['text'])
                self.assertEqual(len(router.policy.pending_digest()), remaining)
                post = f'00000000-0000-0000-0000-{index + 1:012x}'
                queue.committed(effect['event_id'], post)
                queue.committed(effect['event_id'], post)
                remaining -= len(part['items'])
            else:
                self.fail('scheduled digest did not settle')
            self.assertGreater(len(texts), 1)
            self.assertTrue(texts[0].startswith('\U0001f5d2️ Daily digest '))
            self.assertIn(', part 1 of %d · 15 items in 15 cases' % len(texts), texts[0])
            combined = '\n'.join(texts)
            for index in range(15):
                self.assertEqual(combined.count('#C-%04d · ' % (index + 1)), 1)
            self.assertEqual(router.policy.pending_digest(), [])
            self.assertFalse((root / 'pending-digest.json').exists())
            custody = json.loads((root / 'custody.json').read_bytes())
            self.assertEqual([run['items'] for run in custody['digest_runs']],
                             [text.count('#C-') for text in texts])

    def test_pending_digest_part_leaves_room_for_later_notices(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            queue, transport, config = digest_fixture(root)
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            self.assertFalse(deliver_digest(router, config))
            urgent = notice('fixture:critical', 'crit')
            urgent.title = 'Critical notice during the digest'
            router.enqueue(urgent, config)
            late = notice('fixture:digest:late', 'info')
            late.route = 'digest'
            late.summary = 'Late digest observation'
            router.enqueue(late, config)

            texts = []
            for _ in range(32):
                router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
                flushed = router.flush(config, 0, False)
                # Like the daily schedule, only the frozen digest is retried.
                settled = not (root / 'pending-digest.json').exists() or deliver_digest(router, config)
                batch = queue.claim()
                if batch is None:
                    self.assertEqual((flushed, settled), (0, True))
                    break
                texts.append(batch['effect']['text'])
                queue.committed(batch['effect']['event_id'], f'00000000-0000-0000-0000-{len(texts):012x}')
            else:
                self.fail('owner notices did not drain')
            self.assertEqual(sum(urgent.title in text for text in texts), 1)
            self.assertGreater(sum('Daily digest' in text for text in texts), 1)
            # A digest item queued after the freeze waits for the next digest.
            [pending] = router.policy.pending_digest()
            self.assertIn(late.summary, pending['lines'])
            self.assertNotIn(late.summary, '\n'.join(texts))
            for name in ('frozen-batch.json', 'pending-digest.json'):
                self.assertFalse((root / name).exists())

    def test_immediate_receipts_settle_every_digest_part_in_one_pass(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            _, _, config = digest_fixture(root)
            posted = []

            def submit(channel, attempt, destination, payload):
                posted.append(payload['text'])
                return dict(channel=channel, attempt=attempt, destination=destination, status='committed',
                            provider_id=f'00000000-0000-0000-0000-{len(posted):012x}')

            router = open_router(root, [], [], {'unit': 'fixture.service'},
                                 ReceiptTransport(submit, lambda channel, attempt: None))
            self.assertTrue(deliver_digest(router, config))
            self.assertGreater(len(posted), 1)
            for index, text in enumerate(posted, 1):
                self.assertIn(', part %d of %d · ' % (index, len(posted)), text)
                self.assertLess(delivery_size(text), DELIVERY_RESULT_LIMIT)
            self.assertEqual(router.policy.pending_digest(), [])

    def test_oversize_digest_items_are_shortened_into_their_own_parts(self):
        from custody import digest_parts

        first = dict(case_id='#C-0001', count=1, first_at='2026-12-19T00:00:00Z',
                     last_at='2026-12-19T00:00:00Z', lines=json.dumps(['"⚠' * 3000] * 4))
        second = dict(first, case_id='#C-0002')
        parts = digest_parts([first, second], now=1_800_000_000)
        self.assertEqual([owned for owned, _ in parts], [[first], [second]])
        for index, (_, text) in enumerate(parts, 1):
            self.assertIn(', part %d of 2 · 2 items in 2 cases' % index, text)
            self.assertLess(delivery_size(text), DELIVERY_RESULT_LIMIT)
            self.assertTrue(text.endswith('…'))

    def test_retry_splits_a_previously_frozen_oversize_digest(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            queue, transport, config = digest_fixture(root)
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            items = router.policy.pending_digest()
            text = render_digest(items, now=1_800_000_000)
            ref = router.provenance.record('orkestr-notify (digest)', router.context, None,
                                           text=text, status='queued', transport='digest')
            pending = root / 'pending-digest.json'
            pending.write_text(json.dumps({'items': items, 'ref': ref, 'text': text, 'at': 1_800_000_000}))
            self.assertFalse(deliver_digest(router, config))
            batch = queue.claim()
            self.assertIsNotNone(batch)
            plan = json.loads(pending.read_bytes())
            self.assertGreater(len(plan['parts']), 1)
            self.assertEqual(plan['at'], 1_800_000_000)
            self.assertEqual(batch['effect']['text'], plan['parts'][0]['text'])
            self.assertTrue(all(delivery_size(part['text']) < DELIVERY_RESULT_LIMIT for part in plan['parts']))
            self.assertEqual(sorted(item['id'] for part in plan['parts'] for item in part['items']),
                             sorted(item['id'] for item in items))
            custody = json.loads((root / 'custody.json').read_bytes())
            self.assertEqual(custody['refs'][ref]['status'], 'replaced')

    def test_control_characters_never_reach_core_and_later_notices_drain(self):
        ingress = load_ingress()
        producer = {'unit': 'orkestr-cap-timer.service', 'severities': ['info', 'warn', 'crit'],
                    'key_prefixes': ['v2-timer']}
        raw = ('{"key":"v2-timer-long-pause:abc","severity":"info","title":"A chat has a \\u0007long timer pause",'
               '"summary":"Timers of Chat\\u001b[1m X are paused","body":"x","impact":"i","action":"a",'
               '"email-subject":"s"}').encode()
        args = ingress.notice(raw, producer)
        self.assertEqual(args.summary, 'Timers of Chat\ufffd[1m X are paused')
        self.assertEqual(args.title, 'A chat has a \ufffdlong timer pause')
        with self.assertRaisesRegex(ValueError, 'owner_notice_scope'):
            ingress.notice(raw.replace(b'u001b', b'u0000'), producer)
        with TemporaryDirectory() as directory:
            root = Path(directory)
            queue = DeliveryQueue(root / 'delivery', 'thread', DIGEST_TARGET)
            router = open_router(root, [], [], {'unit': 'fixture.service'},
                                 ReceiptTransport(queue.submit, queue.lookup))
            config = {'threadId': 'thread'}
            args.route = 'immediate'
            router.enqueue(args, config)
            # A notice written by another enqueue path is cleaned when it is rendered.
            raw_notice = notice('v2-timer-stall:raw')
            raw_notice.title = 'Stalled\x1b[0m timer'
            raw_notice.route = 'immediate'
            router.enqueue(raw_notice, config)
            self.assertEqual(router.flush(config, 0, False), 1)
            first = queue.claim()
            self.assertTrue(core_valid(first['effect']['text']), first['effect']['text'])
            self.assertIn('Chat\ufffd[1m X', first['effect']['text'])
            urgent = notice('v2-timer-stall:many', 'crit')
            urgent.title, urgent.route = 'LATER CRIT', 'immediate'
            router.enqueue(urgent, config)
            texts = []
            for index in range(6):
                status = router.flush(config, 0, False)
                batch = queue.claim()
                if batch is None and status == 0:
                    break
                self.assertTrue(core_valid(batch['effect']['text']))
                texts.append(batch['effect']['text'])
                queue.committed(batch['effect']['event_id'], f'00000000-0000-0000-0000-{index + 1:012x}')
                self.assertEqual(router.flush(config, 0, False), 0)
            self.assertEqual(texts[0], first['effect']['text'])
            self.assertEqual(sum('LATER CRIT' in text for text in texts), 1)
            self.assertIsNone(queue.claim())
            self.assertFalse((root / 'frozen-batch.json').exists())

    def test_core_refusal_hands_the_batch_to_the_legacy_router_and_drains_later_notices(self):
        ingress = load_ingress()
        with TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = root / 'legacy-spool'
            legacy.mkdir(mode=0o700)
            queue = DeliveryQueue(root / 'delivery', 'thread', DIGEST_TARGET, legacy_spool=legacy)
            transport = LegacyHandoffTransport(queue.submit, queue.lookup)
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            config = {'threadId': 'thread'}
            refused = notice('v2-timer-long-pause:archived')
            refused.title, refused.route = 'Notice for an archived route thread', 'immediate'
            router.enqueue(refused, config)
            self.assertEqual(router.flush(config, 0, False), 1)
            first = queue.claim()
            urgent = notice('v2-timer-stall:many', 'crit')
            urgent.title, urgent.route = 'LATER CRIT', 'immediate'
            router.enqueue(urgent, config)
            # Core refused the effect because its route thread is archived or restricted.
            peer = RootPeer({'event_id': first['effect']['event_id'], 'status': 'rejected'})
            ingress.handle(peer, {}, None, queue)
            self.assertEqual(peer.replies, [ingress.ACCEPTED])
            # A refusal cannot replace a settled receipt.
            conflict = RootPeer({'event_id': first['effect']['event_id'], 'post_id': DIGEST_TARGET})
            ingress.handle(conflict, {}, None, queue)
            self.assertEqual(conflict.replies, [ingress.REFUSED])

            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            self.assertEqual(router.flush(config, 0, False), 0)
            [handed] = legacy.glob('*.json')
            item = json.loads(handed.read_bytes())
            self.assertEqual(item['severity'], 'warn')
            self.assertEqual(item['rendered'], LEGACY_NOTICE + first['effect']['text'])
            self.assertEqual(set(item), {'key', 'severity', 'title', 'body', 'rendered', 'link', 'at'})
            self.assertEqual(router.flush(config, 0, False), 1)
            later = queue.claim()
            self.assertIn('LATER CRIT', later['effect']['text'])
            queue.committed(later['effect']['event_id'], '00000000-0000-0000-0000-000000000002')
            self.assertEqual(router.flush(config, 0, False), 0)
            self.assertIsNone(queue.claim())
            self.assertEqual(len(list(legacy.glob('*.json'))), 1)

            # A refused digest part goes the same way and its items settle.
            args = notice('v2-timer-digest:one', 'info')
            args.route = 'digest'
            router.enqueue(args, config)
            self.assertFalse(deliver_digest(router, config))
            part = queue.claim()
            queue.rejected(part['effect']['event_id'])
            self.assertTrue(deliver_digest(router, config))
            self.assertEqual(router.policy.pending_digest(), [])
            self.assertEqual(len(list(legacy.glob('*.json'))), 2)
            self.assertIsNone(queue.claim())

    def test_legacy_spool_item_appears_only_when_complete(self):
        import receipt_transport

        with TemporaryDirectory() as directory:
            root = Path(directory)
            legacy = root / 'legacy-spool'
            legacy.mkdir(mode=0o700)
            queue = DeliveryQueue(root / 'delivery', 'thread', DIGEST_TARGET, legacy_spool=legacy)
            attempt, payload = 'd' * 64, {'text': 'Refused owner notice', 'severity': 'crit'}
            sync = os.fsync

            def interrupted(fd):
                raise OSError('synthetic interrupted write')

            # An interrupted write leaves nothing the legacy flush could read.
            with patch.object(receipt_transport.os, 'fsync', side_effect=interrupted):
                with self.assertRaises(DeliveryPending):
                    queue.submit('legacy', attempt, 'legacy-owner-router', payload)
            self.assertEqual(list(legacy.iterdir()), [])
            self.assertIsNone(queue.lookup('legacy', attempt))

            published = []
            rename = os.rename

            def observed(source, target, **kwargs):
                self.assertEqual(list(legacy.glob('*.json')), [])
                [pending] = legacy.iterdir()
                self.assertFalse(pending.name.endswith('.json'))
                published.append(json.loads(pending.read_bytes()))
                return rename(source, target, **kwargs)

            with patch.object(receipt_transport.os, 'rename', side_effect=observed):
                receipt = queue.submit('legacy', attempt, 'legacy-owner-router', payload)
            self.assertEqual(receipt['status'], 'delivered')
            [item] = legacy.iterdir()
            self.assertEqual(item.name, 'capability-refused-%s.json' % attempt)
            self.assertEqual(json.loads(item.read_bytes()), published[0])
            self.assertEqual(published[0]['severity'], 'crit')
            self.assertEqual(item.stat().st_mode & 0o777, 0o600)
            # A replay before the legacy flush claims it keeps one item.
            queue.hand_off(attempt, 'legacy-owner-router', payload)
            self.assertEqual([path.name for path in legacy.iterdir()], [item.name])
            self.assertIs(os.fsync, sync)

    def test_delivery_queue_drops_settled_receipts_after_retention(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            queue = DeliveryQueue(root / 'delivery', 'thread', DIGEST_TARGET)
            transport = ReceiptTransport(queue.submit, queue.lookup)
            router = open_router(root, [], [], {'unit': 'fixture.service'}, transport)
            config = {'threadId': 'thread'}
            router.enqueue(notice('fixture:first'), config)
            router.flush(config, 0, False)
            first = queue.claim()
            queue.committed(first['effect']['event_id'], DIGEST_TARGET)
            self.assertEqual(router.flush(config, 0, False), 0)
            [settled] = queue.path.glob('*.json')
            self.assertIsNone(queue.claim())
            self.assertTrue(settled.exists())
            old = time.time() - 7200
            os.utime(settled, (old, old))
            self.assertIsNone(queue.claim())
            self.assertFalse(settled.exists())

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
