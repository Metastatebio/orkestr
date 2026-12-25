"""Replay the scoped Core and external receipt join through the scheduled paths."""
from contextlib import closing
from datetime import datetime, timezone
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from types import ModuleType
import unittest
from unittest.mock import patch

from test_w1_11e_rewrites import CHAT, OTHER, ROOT, load, projected

NOW = 1_800_000_000
HOST = os.environ.get('ORKESTR_PARITY_HOST_CHECKOUT')
READER = os.environ.get('ORKESTR_DELIVERY_EVIDENCE_SERVER')
COORDINATOR_ORACLE = ('d26411482e6b4e33c2c7b9b255f25b103109a300:'
                      'host/capabilities/delivery-slo/coordinator_receipts.py')
MOUNT = '/areas/delivery-evidence'


def stamp(at):
    return datetime.fromtimestamp(at, timezone.utc).isoformat().replace('+00:00', 'Z')


def sha(value):
    return hashlib.sha256(value.encode()).hexdigest()


def database(path, schema):
    with closing(sqlite3.connect(path)) as db:
        db.executescript(schema)


def copy_dependency(source, target):
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, target)
    target.chmod(0o555 if os.access(source, os.X_OK) else 0o444)
    return target


class DeliveryEvidenceReplay(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if READER is None:
            raise unittest.SkipTest('build orkestr-v2-server and set ORKESTR_DELIVERY_EVIDENCE_SERVER')
        if not Path(READER).is_file():
            raise ValueError('ORKESTR_DELIVERY_EVIDENCE_SERVER must name the built server')
        if os.getuid() != 0:
            raise unittest.SkipTest('the delivery evidence replay requires an isolated chroot')
        sandbox = tempfile.TemporaryDirectory()
        cls.addClassCleanup(sandbox.cleanup)
        cls.sandbox = Path(sandbox.name)
        cls.sandbox.chmod(0o755)
        dependencies = tempfile.TemporaryDirectory(prefix='orkestr-delivery-replay-', dir='/var/lib')
        cls.addClassCleanup(dependencies.cleanup)
        sources = Path(dependencies.name)
        server = copy_dependency(Path(READER), sources / 'server')
        with server.open('rb') as binary:
            digest = hashlib.file_digest(binary, 'sha256').hexdigest()
        with patch.object(sys, 'path', [str(ROOT.parent / 'provider-broker'), *sys.path]):
            from codex_service.capability_gateway import DELIVERY_MOUNTS, DELIVERY_READER, SystemdRunner, _root_custody
            from codex_service.contract import Refused

            class FixtureRunner(SystemdRunner):
                def delivery_runtime_files(self):
                    paths = super().delivery_runtime_files()
                    # Preserve the old image failure in the CI log while
                    # running the replay against controlled fixture sources.
                    for source in paths.values():
                        host = interpreter if source == self.delivery_python else source.resolve(strict=True)
                        try:
                            _root_custody(host)
                        except Refused:
                            info = host.stat()
                            print(f'Host runtime custody refused {host} (uid={info.st_uid}, '
                                  f'mode={info.st_mode & 0o777:o}, links={info.st_nlink})', flush=True)
                    return {target: copy_dependency(source, sources / target.relative_to('/'))
                            for target, source in paths.items()}

            cls.manifest = cls.sandbox / DELIVERY_MOUNTS
            cls.reader = '/' + DELIVERY_READER
            runner = FixtureRunner({'systemd_run': '/usr/bin/systemd-run', 'systemctl': '/usr/bin/systemctl'},
                                   delivery_reader=(server, digest))
            interpreter = runner.delivery_python.resolve(strict=True)
            runner.delivery_python = copy_dependency(interpreter, sources / interpreter.name)
            runner.delivery_runtime(cls.sandbox, [])

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = self.sandbox / MOUNT.lstrip('/')
        self.root.mkdir(parents=True)
        self.addCleanup(shutil.rmtree, self.root)
        delivery = load('platform.delivery-slo')
        reader = patch.dict(delivery.collect.__globals__, spawn_reader=self.spawn_evidence)
        reader.start()
        self.addCleanup(reader.stop)
        self.slo = Path(temp.name) / 'slo'
        self.report = Path(temp.name) / 'report'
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

    def mount_identities(self):
        mounts = {}
        for path in self.root.rglob('*'):
            if path.is_file() and not path.is_symlink():
                info = path.stat()
                mounts['/' + str(path.relative_to(self.sandbox))] = [info.st_dev, info.st_ino]
        self.manifest.write_text(json.dumps(mounts))

    def enter_sandbox(self):
        os.chroot(self.sandbox)
        os.chdir('/')
        os.setgroups([])
        os.setgid(65534)
        os.setuid(65534)

    def spawn_evidence(self, path, actions):
        self.mount_identities()
        argv = ['/usr/sbin/chroot', '--userspec=65534:65534', '--groups=65534', str(self.sandbox),
                self.reader, '--read-delivery-evidence', '/' + str(path.relative_to(self.sandbox))]
        return os.posix_spawn(argv[0], argv, {}, file_actions=actions)

    def run_reader(self, path, requests=b'{"query":"probe"}\n'):
        return subprocess.run([self.reader, '--read-delivery-evidence', path], input=requests,
                              capture_output=True, timeout=15, preexec_fn=self.enter_sandbox)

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
        self.timer_reply(pseudo, 'fast-export', when, timerId='fast')

    def timer_reply(self, pseudo, export, when, **attributes):
        public, remote = pseudo['public_id'], pseudo['remote_id']
        local, ids = public + '-answer', [export + '-provider']
        with closing(sqlite3.connect(self.ledger)) as db, db:
            db.execute('INSERT INTO inputs VALUES(?,?)', (public, json.dumps(pseudo)))
            db.execute('INSERT INTO exports VALUES(?,?,?,?,?,?,?)',
                       (export, remote, '{}', 'delivered', None, 'final', export))
        base = 'timer:' + sha(json.dumps(['public-thread', public], separators=(',', ':'))) + ':0'
        with closing(sqlite3.connect(self.root / 'timer-proofs.sqlite3')) as db, db:
            db.execute('INSERT INTO timer_notification_proofs VALUES(?,?,?,?,?,?)',
                       (base, 'public-thread', 'fixture-chat', public, local, 'sent'))
            db.execute('INSERT INTO timer_notification_receipts VALUES(?,?)', (base, json.dumps(ids)))
        parent = dict(id=public, source='orkestr-v2-timer', role='user', remoteMessageId=remote,
                      remoteThreadId='fixture', **attributes)
        answer = dict(id=local, role='assistant', parentMessageId=public, remoteMessageId=export,
                      remoteThreadId='fixture', phase='final', deliveryState='delivered',
                      mirrorOutboxJobId='scoped-relay:' + sha(base)[:40],
                      whatsappMessageIds=ids, deliveredAt=stamp(when))
        with closing(sqlite3.connect(self.v1)) as db, db:
            for index, value in enumerate((parent, answer), start=20):
                db.execute('INSERT INTO orkestr_thread_messages VALUES(?,?,?,?,?,?)',
                           ('public-thread', value['role'], 'adapter', json.dumps(value), index, stamp(when)))
        return base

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
        with patch.object(product, 'pages', pages), \
                patch.object(product, 'collect', partial(product.collect, fetch=self.fetch)), \
                patch.object(latency, 'pages', pages), \
                patch.object(latency, 'collect', partial(latency.collect, fetch=self.fetch)):
            carried = dict(incidents={}, activation_at=stamp(NOW - 1800),
                           last_daily=datetime.now(timezone.utc).date().isoformat())
            (self.slo / 'state.json').write_text(json.dumps(carried))
            first = product.reconcile(NOW, self.root, self.slo, lambda msg, wake: deltas.append((msg, wake)))
            self.assertEqual(first['counts'], {'missing_final_over_10min': 1, 'delivered_on_time': 2})
            self.assertEqual(len([wake for _, wake in deltas if wake]), 1)
            latest_bytes = (self.slo / 'latest.json').read_bytes()
            # Golden bytes captured by running the same fixture on the reviewed watcher.
            self.assertEqual(hashlib.sha256(latest_bytes).hexdigest(),
                             '24a370bdf456fb73205878081dd4087c095e06691dde3fc828854673d4b8a1be')
            self.assertEqual(hashlib.sha256(json.dumps(deltas).encode()).hexdigest(),
                             '0fe2523b572c5d43087f5428c05980bff3956f26c0c6cbe4d95cfbdecf60a3e0')
            latest = json.loads(latest_bytes)['records']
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
            self.assertEqual(hashlib.sha256(report.read_bytes()).hexdigest(),
                             'f0496cc187e911a6c489a364a668c75f25cebdb34779ac9cff91d7a8a41de360')
            markdown = report.read_text()
            self.assertIn('inputs=3 quick=1 finals=3 finals>10min=1', markdown)
            self.assertEqual(notices[0][notices[0].index('--body') + 1], markdown)

            self.rows[1]['event_id'] = 'another-core-event'
            withheld = product.reconcile(NOW + 10, self.root, self.slo, lambda *_args, **_kw: None)
            self.assertEqual(withheld['counts'], {})
            self.assertEqual(len(withheld['source_errors']), 1)

    def test_refreshed_bundle_has_the_same_receipts_and_refuses_stale_evidence(self):
        remote = self.insert('public-bundle', NOW - 120, 1)
        self.export('public-bundle', remote, NOW - 100, 1)
        product = load('platform.delivery-slo')
        expected = product.receipt_counts(self.root, NOW - 600, NOW)
        self.assertEqual(expected['verified_finals'], 1)
        bundle = self.root / 'adapter-evidence.sqlite3'
        database(bundle, '''CREATE TABLE bindings(binding_id,data,modified_at,available);
            CREATE TABLE inputs(binding_id,public_id,data);
            CREATE TABLE exports(binding_id,export_id,input_id,message,outcome,ack,kind,source_key);''')
        with closing(sqlite3.connect(bundle)) as db, db:
            db.execute('INSERT INTO bindings VALUES(?,?,?,1)',
                       ('fixture', (self.root / 'bindings/fixture.json').read_text(), NOW))
            db.execute('ATTACH DATABASE ? AS ledger', (str(self.ledger),))
            for table in ('inputs', 'exports'):
                db.execute(f"INSERT INTO {table} SELECT 'fixture',* FROM ledger.{table}")
                db.execute(f"INSERT INTO {table} SELECT 'other',* FROM ledger.{table}")
            db.execute("UPDATE exports SET outcome='failed' WHERE binding_id='other'")
        self.assertEqual(product.receipt_counts(self.root, NOW - 600, NOW), expected)
        os.utime(bundle, (1, 1))
        with self.assertRaisesRegex(ValueError, 'adapter_evidence_stale'):
            product.receipt_counts(self.root, NOW - 600, NOW)
        os.utime(bundle, None)
        self.assertEqual(load('platform.latency-report').receipt_counts(self.root, NOW - 600, NOW), expected)

    def test_read_only_evidence_opens_with_or_without_wal_sidecars(self):
        from delivery_input import EvidenceReader, OperationalError

        wal = self.relay.with_name('relay.sqlite3-wal')
        shm = self.relay.with_name('relay.sqlite3-shm')
        first = ['fixture-route', 'fixture-message']
        with closing(sqlite3.connect(self.relay)) as writer:
            writer.execute('PRAGMA journal_mode=WAL')
            writer.execute("INSERT INTO routed VALUES('fixture-route','fixture-message','fixture-thread')")
            writer.commit()
            self.assertTrue(wal.exists())
            before = [file.read_bytes() for file in (self.relay, wal, shm)]
            db = EvidenceReader(self.relay)
            self.assertEqual(db.rows('routes', 'fixture-thread'), [first])
            with self.assertRaises(OperationalError):
                db.rows('inputs')
            self.assertEqual([file.read_bytes() for file in (self.relay, wal, shm)], before)
        self.assertFalse(wal.exists())
        self.assertFalse(shm.exists())
        self.assertEqual(db.rows('routes', 'fixture-thread'), [first])
        self.assertFalse(wal.exists())
        self.assertFalse(shm.exists())

    def test_checkpoint_can_complete_between_reads(self):
        from delivery_input import EvidenceReader

        with closing(sqlite3.connect(self.relay, timeout=0)) as writer:
            writer.execute('PRAGMA journal_mode=WAL')
            writer.execute("INSERT INTO routed VALUES('first','one','fixture-thread')")
            writer.commit()
            reader = EvidenceReader(self.relay)
            with closing(reader.stream('routes', 'fixture-thread')) as rows:
                self.assertEqual(next(rows), ['first', 'one'])
                with closing(sqlite3.connect(self.relay, timeout=0)) as checkpointer:
                    self.assertEqual(checkpointer.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchone(), (0, 0, 0))
                writer.execute("INSERT INTO routed VALUES('second','two','fixture-thread')")
                writer.commit()
                self.assertEqual(list(rows), [])
            self.assertEqual(reader.rows('routes', 'fixture-thread'), [['first', 'one'], ['second', 'two']])

    def test_outside_wal_database_is_refused_without_writes(self):
        outside = self.sandbox / 'outside'
        outside.mkdir(mode=0o777)
        outside.chmod(0o777)
        self.addCleanup(shutil.rmtree, outside)
        with closing(sqlite3.connect(self.relay)) as writer:
            writer.execute('PRAGMA journal_mode=WAL')
            writer.execute("INSERT INTO routed VALUES('fixture-route','fixture-message','fixture-thread')")
            writer.commit()
            for name in ('relay.sqlite3', 'relay.sqlite3-wal'):
                shutil.copyfile(self.root / name, outside / name)
                (outside / name).chmod(0o666)
            self.mount_identities()
            before = {path.name: path.read_bytes() for path in outside.iterdir()}
            result = self.run_reader('/outside/relay.sqlite3', b'{"query":"routes","args":"fixture-thread"}\n')
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b'')
            self.assertEqual({path.name: path.read_bytes() for path in outside.iterdir()}, before)

    def test_mounted_identity_and_path_must_match(self):
        self.mount_identities()
        paths = ('/areas/delivery-evidence/./relay.sqlite3', '/areas/delivery-evidence//relay.sqlite3')
        for path in paths:
            result = self.run_reader(path)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, b'')
        moved = self.root / 'moved.sqlite3'
        self.relay.rename(moved)
        self.relay.symlink_to(moved.name)
        result = self.run_reader(MOUNT + '/relay.sqlite3')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')
        self.relay.unlink()
        shutil.copyfile(moved, self.relay)
        result = self.run_reader(MOUNT + '/relay.sqlite3')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')
        ledgers = self.ledger.parent
        moved_ledgers = self.root / 'moved-ledgers'
        ledgers.rename(moved_ledgers)
        ledgers.symlink_to(moved_ledgers.name, target_is_directory=True)
        result = self.run_reader(MOUNT + '/ledgers/fixture.sqlite3')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')

    def test_oversized_requests_and_results_fail_closed(self):
        self.mount_identities()
        query = b'{"query":"routes","args":"fixture-thread"}\n'
        path = MOUNT + '/relay.sqlite3'
        request = b'{"query":"routes","args":"' + b'x' * 131_072 + b'"}\n'
        result = self.run_reader(path, request + query)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')
        result = self.run_reader(path, query + query)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')
        with closing(sqlite3.connect(self.relay)) as writer, writer:
            writer.execute("INSERT INTO routed VALUES(zeroblob(2097153), 'message','fixture-thread')")
        result = self.run_reader(path, query)
        self.assertEqual([json.loads(line) for line in result.stdout.splitlines()],
                         [{'error': 'OperationalError'}])
        with closing(sqlite3.connect(self.relay)) as writer, writer:
            writer.execute('DELETE FROM routed')
            writer.execute("""WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<=100000)
                              INSERT INTO routed SELECT i, 'message', 'fixture-thread' FROM n""")
        result = self.run_reader(path, query)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn(b'\nnull\n', result.stdout)
        self.assertLessEqual(len(result.stdout.splitlines()), 100_000)

    def test_runner_supplies_only_the_required_python_files(self):
        for package in ('platform.delivery-slo', 'platform.latency-report'):
            destination = self.sandbox / 'bin'
            shutil.copytree(ROOT / package / 'bin', destination)
            try:
                for args in (['/bin/health'], ['/bin/watch', '--help']):
                    result = subprocess.run(args, capture_output=True, timeout=15, preexec_fn=self.enter_sandbox)
                    self.assertEqual(result.returncode, 0, result.stderr.decode())
            finally:
                shutil.rmtree(destination)
        result = subprocess.run(['/usr/bin/python3', '-I', '-S', '-B', '-c', 'import sqlite3'],
                                capture_output=True, timeout=15, preexec_fn=self.enter_sandbox)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"No module named 'sqlite3'", result.stderr)

    def test_explicit_coordinator_reply_follows_scoped_input_and_provider_proof(self):
        public = '00000000-0000-0000-0000-000000000003'
        post_key = 'coordinator-input:' + public + ':answer'
        self.insert(public, NOW - 1050, 1)
        self.insert('newer-public-input', NOW - 900, 2)
        pseudo = dict(public_id='coordinator-parent', remote_id='coordinator-remote', post={'id': OTHER})
        delivered = NOW - 500
        proof_id = self.timer_reply(pseudo, 'coordinator-export', delivered, postAuthor='coordinator')
        post = dict(conversation_id=CHAT, post_id=OTHER, author='coordinator', request_key=post_key,
                    created_ms=delivered * 1000, delivered_ms=delivered * 1000, after_sequence=2,
                    inbox_parent={'status': 'explicit_unverified'})
        self.projections['posts'] = [post]
        product = load('platform.delivery-slo')
        latency = load('platform.latency-report')
        pages = projected(self.projections)
        deltas = []
        with patch.object(product, 'pages', pages), \
                patch.object(product, 'collect', partial(product.collect, fetch=self.fetch)), \
                patch.object(latency, 'pages', pages), \
                patch.object(latency, 'collect', partial(latency.collect, fetch=self.fetch)):
            (self.slo / 'state.json').write_text(json.dumps(dict(
                incidents={}, activation_at=stamp(NOW - 1800),
                last_daily=datetime.now(timezone.utc).date().isoformat())))
            summary = product.reconcile(NOW, self.root, self.slo, lambda msg, wake: deltas.append((msg, wake)))
            self.assertEqual(summary['counts'], {'delivered_on_time': 1, 'missing_final_over_10min': 1})
            linked, newer = json.loads((self.slo / 'latest.json').read_bytes())['records']
            self.assertEqual(linked['public_id'], public)
            self.assertEqual(linked['evidence']['coordinator_post'], OTHER)
            self.assertEqual(linked['evidence']['provider_receipts'], 1)
            self.assertEqual(newer['public_id'], 'newer-public-input')
            self.assertEqual(newer['status'], 'missing_final_over_10min')
            state = json.loads((self.slo / 'state.json').read_bytes())
            self.assertEqual(set(state['incidents']), {'fixture:newer-public-input'})
            self.assertEqual(sum(bool(wake) for _, wake in deltas), 1)
            notices = []
            latency.publish(NOW, self.root, self.report, notices.append)
            [report] = self.report.glob('*.md')
            self.assertIn('inputs=2 quick=0 finals=1', report.read_text())
            self.assertEqual(len(notices), 1)

            if HOST:
                self.assert_pinned_coordinator_proof(post, pseudo, linked['evidence'])

            def assert_both_missing():
                counts = product.reconcile(NOW, self.root, self.slo, lambda *_args, **_kw: None)['counts']
                self.assertEqual(counts, {'missing_final_over_10min': 2})

            # A syntactically valid public ID outside this binding does not
            # inherit the newer Core sequence anchor, even with a proof.
            post['request_key'] = 'coordinator-input:00000000-0000-0000-0000-000000000004:answer'
            assert_both_missing()
            post['request_key'] = post_key + ':extra'
            assert_both_missing()
            post['request_key'] = post_key
            # A Core delivered timestamp alone cannot verify the explicit link.
            with closing(sqlite3.connect(self.root / 'timer-proofs.sqlite3')) as db, db:
                db.execute('DELETE FROM timer_notification_receipts WHERE id=?', (proof_id,))
            assert_both_missing()

    def assert_pinned_coordinator_proof(self, post, pseudo, evidence):
        namespace = ModuleType('pinned_coordinator_receipts')
        source = subprocess.check_output(['git', '-C', HOST, 'show', COORDINATOR_ORACLE])
        exec(compile(source, COORDINATOR_ORACLE, 'exec'), namespace.__dict__)
        from delivery_input import EvidenceReader, source_rows, timestamp

        v1 = EvidenceReader(self.v1)
        ledger = EvidenceReader(self.ledger)
        with closing(sqlite3.connect(':memory:')) as core, \
                closing(sqlite3.connect(self.root / 'timer-proofs.sqlite3')) as receipts:
            receipts.row_factory = sqlite3.Row
            core.row_factory = sqlite3.Row
            core.executescript('''CREATE TABLE conversation_posts(conversation_id,author,id,after_sequence,request_key);
                                  CREATE TABLE reasoning_inbox(conversation_id,message_id,sequence);''')
            core.execute('INSERT INTO conversation_posts VALUES(?,?,?,?,?)',
                         (CHAT, 'coordinator', OTHER, post['after_sequence'], post['request_key']))
            core.executemany('INSERT INTO reasoning_inbox VALUES(?,?,?)',
                             [(CHAT, row['message_id'], row['sequence']) for row in self.rows])
            binding = json.loads((self.root / 'bindings/fixture.json').read_bytes())
            inputs, exports, parents, imports, _ = source_rows(v1, ledger, 'public-thread', NOW - 86_400)
            self.assertEqual(namespace.coordinator_posts(core, CHAT, inputs), {'message-1': {OTHER}})
            [final] = exports[pseudo['remote_id'], 'final']
            self.assertEqual(namespace.post_receipt(final, imports, pseudo, binding, parents, receipts, timestamp),
                             evidence)


if __name__ == '__main__':
    unittest.main()
