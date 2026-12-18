"""Replay the scoped Core and external receipt join through the scheduled paths."""
from contextlib import closing
from datetime import datetime, timezone
from functools import partial
import hashlib
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
import unittest
from unittest.mock import patch

from test_w1_11e_rewrites import CHAT, OTHER, load, projected

ROOT = Path(__file__).resolve().parents[2]
NOW = 1_800_000_000


def stamp(at):
    return datetime.fromtimestamp(at, timezone.utc).isoformat().replace('+00:00', 'Z')


def sha(value):
    return hashlib.sha256(value.encode()).hexdigest()


def database(path, schema):
    with closing(sqlite3.connect(path)) as db:
        db.executescript(schema)


class DeliveryEvidenceReplay(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.slo = self.root / 'slo'
        self.report = self.root / 'report'
        for path in (self.slo, self.report, self.root / 'bindings', self.root / 'ledgers'):
            path.mkdir()
        (self.root / 'monitor.json').write_text(json.dumps({'activation_at': stamp(NOW - 3600)}))
        (self.root / 'bindings/fixture.json').write_text(json.dumps(dict(remote_thread_id='fixture',
             conversation_id=CHAT, public_thread_id='public-thread', chat_id='fixture-chat', excluded_public_ids=[])))
        self.ledger = self.root / 'ledgers/fixture.sqlite3'
        self.v1 = self.root / 'v1.sqlite3'
        self.relay = self.root / 'relay.sqlite3'
        database(self.ledger, '''CREATE TABLE inputs(public_id,data);
                                 CREATE TABLE exports(export_id,input_id,message,outcome,ack,kind,source_key);''')
        database(self.v1, 'CREATE TABLE orkestr_thread_messages(thread_id,role,source,data,position,created_at);')
        database(self.relay, '''CREATE TABLE routed(id,message_id,thread_id);
                               CREATE TABLE reply_payloads(id,chunks);
                               CREATE TABLE reply_receipts(id,provider_ids);
                               CREATE TABLE replies(id,state);''')
        database(self.root / 'transport.sqlite3', 'CREATE TABLE group_input_quote(id,from_me,resolved);')
        database(self.root / 'timer-proofs.sqlite3', '''CREATE TABLE timer_notification_proofs(
            id,thread_id,chat_id,parent_id,answer_id,state);
            CREATE TABLE timer_notification_receipts(id,provider_ids);''')
        self.rows = []
        self.projections = {
            'conversations': [dict(conversation_id=CHAT, name='Synthetic chat', archived=False,
                                   settings={'honor_no_reply': True})],
            'posts': [],
            'windows': [dict(conversation_id=CHAT, state='active')],
        }

    def insert(self, public, at, index):
        event, message = f'event-{index}', f'message-{index}'
        remote, key = f'remote-{index}', f'intake-{index}'
        self.rows.append(dict(event_id=event, message_id=message, sequence=index, request_key=key,
                              runs=[dict(role='deep', run_id=f'deep-{index}', state='succeeded')]))
        with closing(sqlite3.connect(self.ledger)) as db, db:
            data = dict(public_id=public, remote_id=remote, keys={'message': key}, phase='completed',
                        author={'role': 'owner', 'id': 'synthetic'},
                        intake=dict(status='accepted', event_id=event, message_id=message, sequence=index))
            db.execute('INSERT INTO inputs VALUES(?,?)', (public, json.dumps(data)))
        with closing(sqlite3.connect(self.v1)) as db, db:
            db.execute('INSERT INTO orkestr_thread_messages VALUES(?,?,?,?,?,?)',
                       ('public-thread', 'user', 'whatsapp', json.dumps(dict(id=public, createdAt=stamp(at))),
                        index, stamp(at)))
        with closing(sqlite3.connect(self.relay)) as db, db:
            db.execute('INSERT INTO routed VALUES(?,?,?)', (f'route-{index}', public, 'public-thread'))
        return remote

    def export(self, public, remote, at, index, *, kind='final'):
        export = f'{kind}-{index}'
        local = f'local-{export}'
        sender = f'route-{index}'
        request = 'reply:' + sha(f'{sender}:{local}:0')
        outbox = 'scoped-relay:' + sha(request)[:40]
        ids = [f'provider-{export}']
        with closing(sqlite3.connect(self.relay)) as db, db:
            db.execute('INSERT INTO reply_payloads VALUES(?,?)', (sha(f'{sender}:{local}'), '["fixture"]'))
            db.execute('INSERT INTO reply_receipts VALUES(?,?)', (request, json.dumps(ids)))
            db.execute('INSERT INTO replies VALUES(?,?)', (request, 'sent'))
        ack = dict(outcome='delivered', parentPublicMessageId=public, localMessageId=local,
                   outboxJobId=outbox, connectorMessageIds=ids, deliveredAt=stamp(at))
        with closing(sqlite3.connect(self.ledger)) as db, db:
            db.execute('INSERT INTO exports VALUES(?,?,?,?,?,?,?)',
                       (export, remote, json.dumps({'sourceInputId': remote}), 'delivered',
                        json.dumps(ack), kind, export))
        data = dict(id=local, role='assistant', parentMessageId=public, remoteMessageId=export,
                    remoteThreadId='fixture', phase='progress' if kind == 'progress' else 'final',
                    deliveryState='delivered', mirrorOutboxJobId=outbox, whatsappMessageIds=ids,
                    deliveredAt=stamp(at))
        with closing(sqlite3.connect(self.v1)) as db, db:
            db.execute('INSERT INTO orkestr_thread_messages VALUES(?,?,?,?,?,?)',
                       ('public-thread', 'assistant', 'adapter', json.dumps(data), index + 10, stamp(at)))

    def fast_reply(self, when):
        self.rows[1]['runs'].append(dict(role='fast', run_id='fast-fixture', state='succeeded'))
        with closing(sqlite3.connect(self.ledger)) as db, db:
            data = json.loads(db.execute("SELECT data FROM inputs WHERE public_id='public-final'").fetchone()[0])
            data['first_response'] = dict(remote_id='fast-remote', run_id='fast-fixture', export_id='fast-export')
            db.execute("UPDATE inputs SET data=? WHERE public_id='public-final'", (json.dumps(data),))
            pseudo = dict(public_id='fast-parent', remote_id='fast-remote',
                          first_response_for=dict(input_id='remote-2', run_id='fast-fixture'))
            db.execute('INSERT INTO inputs VALUES(?,?)', ('fast-parent', json.dumps(pseudo)))
            db.execute('INSERT INTO exports VALUES(?,?,?,?,?,?,?)',
                       ('fast-export', 'fast-remote', '{}', 'delivered', None, 'final', 'quick:fixture'))
        base = 'timer:' + sha(json.dumps(['public-thread', 'fast-parent'], separators=(',', ':'))) + ':0'
        with closing(sqlite3.connect(self.root / 'timer-proofs.sqlite3')) as db, db:
            db.execute('INSERT INTO timer_notification_proofs VALUES(?,?,?,?,?,?)',
                       (base, 'public-thread', 'fixture-chat', 'fast-parent', 'fast-answer', 'sent'))
            db.execute('INSERT INTO timer_notification_receipts VALUES(?,?)', (base, '["fixture-fast-provider"]'))
        parent = dict(id='fast-parent', source='orkestr-v2-timer', role='user', remoteMessageId='fast-remote',
                      remoteThreadId='fixture', timerId='fast')
        answer = dict(id='fast-answer', role='assistant', parentMessageId='fast-parent', remoteMessageId='fast-export',
                      remoteThreadId='fixture', phase='final', deliveryState='delivered',
                      mirrorOutboxJobId='scoped-relay:' + sha(base)[:40],
                      whatsappMessageIds=['fixture-fast-provider'], deliveredAt=stamp(when))
        with closing(sqlite3.connect(self.v1)) as db, db:
            for index, value in enumerate((parent, answer), start=20):
                db.execute('INSERT INTO orkestr_thread_messages VALUES(?,?,?,?,?,?)',
                           ('public-thread', value['role'], 'adapter', json.dumps(value), index, stamp(when)))

    def fetch(self, route, query):
        self.assertEqual(route, 'delivery-intakes')
        self.assertEqual(query['conversation'], CHAT)
        if 'after' not in query:
            return dict(items=self.rows[:1], next_after=1)
        return dict(items=self.rows[1:], next_after=None, resume_cursor=None)

    def test_scheduled_paths_carry_incidents_and_require_exact_receipts(self):
        missing = self.insert('public-breach', NOW - 900, 1)
        delivered = self.insert('public-final', NOW - 800, 2)
        self.export('public-final', delivered, NOW - 710, 2)
        self.fast_reply(NOW - 770)
        self.export('public-breach', missing, NOW - 700, 1, kind='progress')
        self.insert('public-coordinator', NOW - 420, 3)
        self.projections['posts'] = [dict(conversation_id=CHAT, post_id=OTHER, author='coordinator',
                                   created_ms=(NOW - 360) * 1000, delivered_ms=(NOW - 350) * 1000,
                                   inbox_parent={'status': 'sequence_anchor', 'message_id': 'message-3'})]
        product = load('platform.delivery-slo')
        latency = load('platform.latency-report')
        pages = projected(self.projections)
        deltas = []
        with patch.object(sys, 'path', [str(ROOT / 'compat'), *sys.path]), \
                patch.object(product, 'pages', pages), \
                patch.object(product, 'collect', partial(product.collect, fetch=self.fetch)), \
                patch.object(latency, 'pages', pages), \
                patch.object(latency, 'collect', partial(latency.collect, fetch=self.fetch)):
            carried = dict(incidents={}, activation_at=stamp(NOW - 1800),
                           last_daily=datetime.now(timezone.utc).date().isoformat())
            (self.slo / 'state.json').write_text(json.dumps(carried))
            first = product.reconcile(NOW, self.root, self.slo, lambda msg, wake: deltas.append((msg, wake)))
            self.assertEqual(first['counts'], {'missing_final_over_10min': 1, 'delivered_on_time': 2})
            self.assertEqual(len([wake for _, wake in deltas if wake]), 1)
            latest = json.loads((self.slo / 'latest.json').read_bytes())['records']
            self.assertEqual(latest[0]['last_verified_work_progress_at'], NOW - 700)
            self.assertEqual(latest[2]['evidence']['coordinator_post'], OTHER)
            product.reconcile(NOW + 1, self.root, self.slo, lambda msg, wake: deltas.append((msg, wake)))
            self.assertEqual(len([wake for _, wake in deltas if wake]), 1)

            self.export('public-breach', missing, NOW + 5, 1)
            reopened = load('platform.delivery-slo')
            with patch.object(reopened, 'pages', pages), \
                    patch.object(reopened, 'collect', partial(reopened.collect, fetch=self.fetch)):
                reopened.reconcile(NOW + 6, self.root, self.slo, lambda msg, wake: deltas.append((msg, wake)))
            state = json.loads((self.slo / 'state.json').read_bytes())
            self.assertTrue(state['incidents']['fixture:public-breach']['resolved'])
            self.assertTrue(any('verified recoveries=1' in msg and not wake for msg, wake in deltas))

            notices = []
            latency.publish(NOW + 6, self.root, self.report, lambda args: notices.append(args))
            [report] = self.report.glob('*.md')
            markdown = report.read_text()
            self.assertIn('inputs=3 quick=1 finals=3 finals>10min=1', markdown)
            self.assertEqual(notices[0][notices[0].index('--body') + 1], markdown)

            self.rows[1]['event_id'] = 'another-core-event'
            withheld = product.reconcile(NOW + 10, self.root, self.slo, lambda *_args, **_kw: None)
            self.assertEqual(withheld['counts'], {})
            self.assertEqual(len(withheld['source_errors']), 1)


if __name__ == '__main__':
    unittest.main()
