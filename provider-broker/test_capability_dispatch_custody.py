"""Regression fixtures for the Root-only dispatch guard and source custody."""
from argparse import Namespace
import http.server
import json
import os
from pathlib import Path
import socket
import socketserver
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
import uuid

import test_codex_service_managed_capability_gateway as fixtures

from codex_service import capability_dispatch as dispatch
from codex_service import capability_gateway as gateway
from codex_service.contract import Refused


class ReceiptCore:
    def __init__(self):
        self.settle = []
        self.fail_once = True

    def settle_dispatch(self, call, result, stop, credentials):
        self.settle.append((call['invocation'], result, stop, credentials))
        if self.fail_once:
            self.fail_once = False
            raise Refused('capability_core_unavailable')
        return True


class StopRunner:
    unit_name = staticmethod(gateway.unit_name)

    def __init__(self):
        self.empty = False

    def confirm_stopped(self, _unit):
        return self.empty

    def disarm(self, _unit):
        pass


@unittest.skipUnless(os.geteuid() == 0, 'Root custody fixture')
class DispatchCustodyTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir='/run', prefix='orkestr-dispatch-test-')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def test_provider_rejects_replaceable_source_and_wrong_peer(self):
        endpoint = self.root / 'provider'
        replaceable = self.root / 'replaceable'
        replaceable.mkdir(mode=0o777)
        replaceable.chmod(0o777)
        with self.assertRaisesRegex(Refused, 'capability_credentials_custody'):
            dispatch.provider_secret(replaceable / 'provider', {'invocation': 'synthetic'}, 0.1)
        endpoint.write_text('fixture')
        with self.assertRaisesRegex(Refused, 'capability_credentials_unavailable'):
            dispatch.provider_secret(endpoint, {'invocation': 'synthetic'}, 0.1)
        endpoint.unlink()
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as listener:
            listener.bind(str(endpoint))
            endpoint.chmod(0o600)
            listener.listen()
            observed = []
            def answer():
                stream, _ = listener.accept()
                with stream:
                    observed.append(stream.recv(1024))
                    if observed[-1]:
                        stream.sendall(b'synthetic')
            denied = threading.Thread(target=answer)
            denied.start()
            peer = dispatch.struct.pack('3i', 123, 65534, 65534)
            original = socket.socket.getsockopt
            def wrong_uid(stream, level, option, size):
                if level == socket.SOL_SOCKET and option == socket.SO_PEERCRED:
                    return peer
                return original(stream, level, option, size)
            with patch.object(socket.socket, 'getsockopt', wrong_uid):
                with self.assertRaisesRegex(Refused, 'capability_credentials_unavailable'):
                    dispatch.provider_secret(endpoint, {'invocation': 'synthetic'}, 1)
            denied.join(2)
            self.assertEqual(observed, [b''])
            accepted = threading.Thread(target=answer)
            accepted.start()
            self.assertTrue(dispatch.provider_secret(endpoint, {'invocation': 'synthetic'}, 1))
            accepted.join(2)
            self.assertEqual(json.loads(observed[-1]), {'invocation': 'synthetic'})

    def test_restart_retries_same_stop_receipt_only_after_empty_cgroup(self):
        core, runner = ReceiptCore(), StopRunner()
        journal_path = self.root / 'journal'
        journal = dispatch.Journal(journal_path, core, runner)
        invocation = str(uuid.uuid4())
        sandbox = self.root / 'sandbox'
        sandbox.mkdir(mode=0o700)
        gate = sandbox / 'admission'
        gate.touch(mode=0o600)
        snapshot = gateway.Snapshot(sandbox, sandbox / 'root', gate)
        call = {'invocation': invocation, 'deadline_at_ms': dispatch.millis() - 1}
        with journal.open(invocation) as entry:
            entry.begin(call, snapshot, 'a' * 64, None)

        dispatch.Journal(journal_path, core, runner).reconcile()
        self.assertEqual(core.settle, [])
        self.assertFalse(gate.exists())
        self.assertTrue(sandbox.exists())
        runner.empty = True
        dispatch.Journal(journal_path, core, runner).reconcile()
        self.assertEqual(len(core.settle), 1)
        self.assertTrue(sandbox.exists())
        dispatch.Journal(journal_path, core, runner).reconcile()
        self.assertEqual(len(core.settle), 2)
        self.assertTrue(core.settle[0] == core.settle[1])
        self.assertFalse(sandbox.exists())
        self.assertFalse((journal_path / invocation).exists())
        dispatch.Journal(journal_path, core, runner).reconcile()
        self.assertEqual(len(core.settle), 2)

    def test_recovery_scan_is_bounded_with_ten_thousand_old_entries(self):
        journal = dispatch.Journal(self.root / 'journal', None, StopRunner())
        self.addCleanup(lambda: journal.scan.close() if journal.scan is not None else None)
        for index in range(10_000):
            path = journal.path / str(uuid.UUID(int=index, version=4))
            path.mkdir(mode=0o700)
            record = path / 'record.json'
            record.write_text('{"phase":"retired"}')
            record.chmod(0o600)
        samples = []
        for _ in range(4):
            start = time.monotonic()
            journal.reconcile()
            samples.append(time.monotonic() - start)
        self.assertLess(max(samples), 0.050, samples)
        remaining = sum(1 for _ in journal.path.iterdir())
        self.assertLess(remaining, 10_000)
        self.assertGreaterEqual(remaining, 10_000 - 4 * dispatch.RECOVERY_BATCH)


@unittest.skipUnless(os.geteuid() == 0, 'Root custody fixture')
class DispatchGatewayTests(unittest.TestCase):
    def setUp(self):
        self.lab = fixtures.Lab(self)
        self.lab.grant(fixtures.LOOKUP)
        temporary = tempfile.TemporaryDirectory(dir='/run', prefix='orkestr-dispatch-wire-')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        grants = self.root / 'grants'
        grants.mkdir(mode=0o700)
        grant = grants / (fixtures.CONVERSATION + '.grant')
        grant.write_text(fixtures.GRANT + '\n')
        grant.chmod(0o600)
        self.start_status = self.settle_status = 200
        self.settle_calls, self.admissions, self.claims, self.events = [], [], [], []
        self.receipts, self.misses = {}, set()
        self.watcher_scope = None
        self.watcher_core_read = True
        self.operator_alerts = False
        self.alert_status = "committed"
        self.gateway = self.lab.gateway
        test = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                call = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                status, body = test.respond(self.path, self.headers, call)
                raw = json.dumps(body).encode()
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                raw = json.dumps({'capabilities': test.lab.core.granted(fixtures.CONVERSATION),
                                  'next_after': None}).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, *_args):
                pass

        path = self.root / 'core.sock'
        server = socketserver.UnixStreamServer(str(path), Handler)
        path.chmod(0o600)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval': 0.01}, daemon=True)
        thread.start()
        self.addCleanup(server.shutdown)
        self.gateway.core = gateway.CoreHttp(path, grants, 0, selected=1)
        self.journal = dispatch.Journal(self.root / 'journal', self.gateway.core, self.gateway.runner)
        self.addCleanup(lambda: self.journal.scan.close() if self.journal.scan is not None else None)
        self.gateway.journal = self.journal
        for patcher in (patch.object(gateway.CoreHttp, 'DISPATCH_VERSION', 1),
                        patch.object(dispatch, 'broker_credential', return_value='8' * 64),
                        patch.object(dispatch, 'arm')):
            patcher.start()
            self.addCleanup(patcher.stop)

    def respond(self, path, headers, call):
        if path == dispatch.SETTLE:
            self.events.append('settle')
            self.settle_calls.append(call)
            if (not headers.get(dispatch.SETTLE_TOKEN_HEADER)
                    or headers.get(gateway.GRANT_HEADER) or headers.get(dispatch.BROKER_HEADER)):
                return 401, {}
            if self.settle_status != 200:
                return self.settle_status, {}
            receipt = self.receipts.get(call['invocation'])
            if receipt is None:
                self.misses.add(call['invocation'])
                return 200, {'state': 'no_receipt'}
            if headers[dispatch.SETTLE_TOKEN_HEADER] != '7' * 64:
                return 401, {}
            receipt['outcome'] = call['outcome']
            if 'operator_alerts' in call:
                receipt['alert_status'] = self.alert_status
                if self.alert_status == 'refused':
                    receipt['outcome'] = 'failed'
                else:
                    receipt['alert_post_ids'] = {
                        alert['event_id']: str(uuid.uuid5(uuid.NAMESPACE_URL, alert['event_id']))
                        for alert in call['operator_alerts']
                    }
            return 200, receipt
        if path != dispatch.START or not headers.get(gateway.GRANT_HEADER) or not headers.get(dispatch.BROKER_HEADER):
            return 401, {}
        reply = {'dispatch_version': 1}
        if 'watch' in call:
            self.events.append('claim')
            self.claims.append(call['watch'])
            return 200, {**reply, 'claim': {'scope': self.watcher_scope, 'deadline_at_ms': dispatch.millis() + 5000}}
        if call['invocation'] in self.misses:
            return 409, {}
        receipt = self.receipts.get(call['invocation'])
        if receipt is not None:
            self.events.append('replay')
            return 200, {**reply, 'state': 'recorded', 'receipt': receipt}
        if call.get('replay_only'):
            return 200, {**reply, 'state': 'unrecorded'}
        self.events.append('start')
        self.admissions.append(call)
        if self.start_status != 200:
            return self.start_status, {}
        self.receipts[call['invocation']] = {'deadline_at_ms': call['deadline_at_ms'], 'outcome': 'running'}
        return 200, {**reply, 'state': 'start', 'id': call['invocation'], 'operation': call['operation'],
                     'package': call['package'], 'deadline_at_ms': call['deadline_at_ms'], 'credentials': [],
                     'settle_token': '7' * 64, 'core_read': '9' * 64 if self.watcher_scope and self.watcher_core_read else None,
                     'operator_alerts': self.operator_alerts}

    def invoke(self):
        caller = {**fixtures.scope(), 'run_id': fixtures.FOREIGN, 'dispatch_fence': 7}
        return self.lab.serve(gateway.CALL, fixtures.call(), caller=caller)

    def pending(self):
        return list(self.journal.path.iterdir())

    def test_call_runs_once_and_replays_after_journal_pruning(self):
        first = self.invoke()
        self.assertEqual((first['outcome'], first['settled']), ('succeeded', True))
        self.assertEqual(self.pending(), [])
        retry = self.invoke()
        self.assertEqual(retry, {'kind': 'capability_receipt', 'invocation': first['invocation'],
                                 'outcome': 'succeeded', 'replayed': True})
        self.assertEqual(self.events, ['start', 'settle', 'replay'])
        self.assertEqual(len(self.lab.launched()), 1)
        self.assertTrue(self.settle_calls[0]['stop']['cgroup_empty'])
        self.assertEqual(self.pending(), [])
        self.assertEqual(self.lab.audit()[-1]['outcome'], 'replayed')

    def test_missing_start_response_tries_cancel_and_retains_until_core_confirms(self):
        self.start_status = self.settle_status = 503
        with self.assertRaisesRegex(Refused, 'capability_settlement_unknown'):
            self.invoke()
        self.assertEqual(self.events, ['start', 'settle'])
        [path] = self.pending()
        with self.journal.open(path.name, create=False) as entry:
            record = entry.read()
            self.assertEqual(record['phase'], 'stopped')
            self.assertEqual(record['result'], 'cancelled')
            self.assertTrue(dispatch.settlement_digest(record['settle_token']) == self.admissions[0]['recovery_sha256'])
            self.assertEqual({item.name for item in path.iterdir()}, {'record.json'})
            self.assertFalse((Path(record['snapshot']) / 'admission').exists())
        # A router 404 after the deadline is not a committed no-receipt marker.
        self.settle_status = 404
        with patch.object(dispatch, 'millis', return_value=record['call']['deadline_at_ms'] + 1):
            self.journal.reconcile()
        self.assertEqual(self.pending(), [path])
        self.settle_status = 200
        self.journal.reconcile()
        self.assertEqual(self.pending(), [])
        self.assertEqual([call['outcome'] for call in self.settle_calls], ['cancelled'] * 3)
        self.assertEqual(self.lab.launched(), [])

    def test_core_refusal_never_launches_and_prunes_after_no_receipt_confirmation(self):
        self.start_status = 409
        with self.assertRaisesRegex(Refused, 'capability_core_denied'):
            self.invoke()
        self.assertEqual(self.events, ['start', 'settle'])
        self.assertEqual(self.settle_calls[0]['outcome'], 'cancelled')
        self.assertEqual(self.pending(), [])
        self.assertEqual(self.lab.launched(), [])

    def test_settlement_conflict_alerts_once_across_restart_and_keeps_retrying(self):
        self.settle_status = 409
        with patch.object(dispatch.syslog, 'syslog') as alert:
            result = self.invoke()
            self.assertFalse(result['settled'])
            [path] = self.pending()
            self.gateway.core.selected = None
            restarted = dispatch.Journal(self.journal.path, self.gateway.core, self.gateway.runner)
            self.addCleanup(lambda: restarted.scan.close() if restarted.scan is not None else None)
            with patch.object(gateway.threading, 'Thread') as thread:
                recovery = gateway.Gateway(self.gateway.core, self.gateway.installed, self.gateway.runner,
                                           self.gateway.audit, journal=restarted, recovery_only=True)
                self.assertIsNone(recovery.journal)
                thread.assert_called_once_with(target=recovery.reconcile, args=(restarted,),
                                               name='capability-recovery', daemon=True)
            for _ in range(3):
                restarted.reconcile()
            self.assertGreater(len(self.settle_calls), 1)
            self.assertEqual(self.pending(), [path])
            alert.assert_called_once_with(dispatch.syslog.LOG_ERR,
                                          'ALERT orkestr-v2-manager capability_dispatch_settlement_conflict '
                                          f'invocation={path.name} status=409')
            self.settle_status = 200
            restarted.reconcile()
            self.assertEqual(self.pending(), [])

    def test_operator_alert_payload_is_retried_verbatim_without_rerunning(self):
        self.operator_alerts = True
        notice = {'event_id': 'fixture:batch', 'text': '🔔 2 alerts\n\nSample queue\n\nNext notice'}
        runner = self.gateway.runner
        prepare = runner.prepare

        def alert_plan(*args, **kwargs):
            plan = prepare(*args, **kwargs)
            plan.operator_alerts = True
            return plan

        self.settle_status = 503
        with patch.object(runner, 'prepare', side_effect=alert_plan), patch.object(
                runner, 'run', return_value=('succeeded', {'operator_alerts': [notice]})) as run:
            first = self.invoke()
            self.assertFalse(first['settled'])
            self.assertEqual(first['result'], {})
            [pending] = self.pending()
            self.assertEqual((pending / 'record.json').stat().st_mode & 0o777, 0o600)
            self.settle_status = 200
            self.journal.reconcile()
            self.assertEqual(self.settle_calls[0], self.settle_calls[1])
            self.assertEqual(self.settle_calls[1]['operator_alerts'], [notice])
            self.assertEqual(self.pending(), [])
            replay = self.invoke()
            self.assertEqual(replay['alert_status'], 'committed')
            self.assertEqual(replay['alert_post_ids'], {
                notice['event_id']: str(uuid.uuid5(uuid.NAMESPACE_URL, notice['event_id'])),
            })
            run.assert_called_once()
        self.assertNotIn('Sample queue', json.dumps(self.lab.audit()))

    def test_owner_delivery_reply_names_the_refused_effect(self):
        self.operator_alerts = True
        notice = {'event_id': 'owner:' + 'c' * 64, 'text': 'Notice for an archived route thread'}
        runner = self.gateway.runner
        prepare = runner.prepare

        def alert_plan(*args, **kwargs):
            plan = prepare(*args, **kwargs)
            plan.operator_alerts = True
            return plan

        self.alert_status = 'refused'
        with patch.object(gateway, 'OWNER_DELIVERY_WATCHER', fixtures.LOOKUP), \
                patch.object(runner, 'prepare', side_effect=alert_plan), \
                patch.object(runner, 'run', return_value=('succeeded', {'operator_alerts': [notice]})):
            refused = self.invoke()
        self.assertEqual((refused['outcome'], refused['alert_status']), ('failed', 'refused'))
        self.assertEqual(refused['alert_refused'], [notice['event_id']])
        self.assertNotIn('alert_post_ids', refused)

        # A batch the gateway itself refuses is named for the ingress too.
        self.receipts.clear()
        mismatched = {'operator_alerts': [notice], 'owner_delivery_target': fixtures.FOREIGN}
        with patch.object(gateway, 'OWNER_DELIVERY_WATCHER', fixtures.LOOKUP), \
                patch.object(runner, 'prepare', side_effect=alert_plan), \
                patch.object(runner, 'run', return_value=('succeeded', mismatched)):
            invalid = self.lab.serve(gateway.CALL, fixtures.call(), request_key='mcp:mismatched',
                                     caller={**fixtures.scope(), 'run_id': fixtures.FOREIGN, 'dispatch_fence': 7})
        self.assertEqual(invalid['result'], {'kind': 'capability_alert_invalid'})
        self.assertEqual(invalid['alert_refused'], [notice['event_id']])

    def test_operator_alert_rejects_mixed_plain_and_prerendered_fields(self):
        batch = {'event_id': 'fixture:batch', 'text': 'Sample queue'}
        self.assertTrue(dispatch.valid_operator_alerts([batch]))
        self.assertFalse(dispatch.valid_operator_alerts([{**batch, 'severity': 'warn', 'title': 'Also plain'}]))

    def test_watcher_claim_starts_and_settles_same_attempt(self):
        capability = 'example.watcher'
        permissions = ['core:read:conversation', 'fs:read:receipts']
        self.lab.add_package(capability, {'check': {'permissions': permissions,
                                                   'input_schema': 'unused.json'}},
                             permissions, {'unused.json': {}})
        entry = self.lab.entries[capability]
        entry['operations'] = {}
        root = Path(entry['root'])
        manifest = root / gateway.MANIFEST
        reviewed = json.loads(manifest.read_text())
        reviewed.update(kind='watcher', operations=[])
        manifest.write_text(json.dumps(reviewed))
        entry['files'][gateway.MANIFEST]['sha256'] = fixtures.digest(manifest.read_bytes())
        self.lab.write_inventory()
        receipts = self.root / 'receipts.sqlite3'
        receipts.touch()
        unrelated = self.root / 'unrelated.txt'
        unrelated.touch()
        self.gateway.runner.read_only_files = {
            'receipts': {'db.sqlite3': str(receipts)},
            'unrelated': {'other.txt': str(unrelated)},
        }
        with socket.socket(socket.AF_UNIX) as read_peer:
            path = self.root / 'core-read.sock'
            read_peer.bind(str(path))
            os.chown(path, 65534, 65534)
            path.chmod(0o660)
            self.gateway.runner.core_read_peer = {'socket': str(path), 'uid': 65534, 'gid': 65534}
            binding = {'owner': fixtures.OWNER, 'conversation': fixtures.CONVERSATION,
                       'id': capability, 'version': fixtures.VERSION, 'target': str(uuid.uuid4()),
                       'operation': 'check'}
            self.watcher_scope = {'owner': fixtures.OWNER, 'conversation': fixtures.CONVERSATION,
                                  'run': str(uuid.uuid4()), 'fence': 2, 'watcher': str(uuid.uuid4())}
            self.gateway.run_watcher(binding)
        self.assertEqual(self.events, ['claim', 'start', 'settle'])
        self.assertEqual(self.claims, [binding])
        [call] = self.admissions
        self.assertEqual(call['scope'], self.watcher_scope)
        self.assertEqual(call['watcher_target'], binding['target'])
        self.assertIsNone(call['schema_sha256'])
        self.assertEqual(call['argument_sha256'], fixtures.digest(b'{}'))
        self.assertEqual(call['invocation'], self.watcher_scope['run'])
        self.assertEqual(self.settle_calls[0]['invocation'], call['invocation'])
        self.assertEqual(self.settle_calls[0]['outcome'], 'succeeded')
        [unit] = self.lab.launched()
        self.assertTrue(any(argument.startswith('--property=LoadCredential=core-read:') for argument in unit))
        evidence_mounts = [argument for argument in unit if ':/areas/' in argument]
        self.assertEqual(len(evidence_mounts), 1)
        self.assertRegex(evidence_mounts[0],
                         r'^--property=BindReadOnlyPaths=/proc/\d+/fd/\d+:/areas/receipts/db\.sqlite3:norbind$')
        self.assertEqual(self.pending(), [])

    def test_carried_owner_spool_settles_only_after_real_gateway_receipt(self):
        package = Path(__file__).resolve().parents[1] / 'capabilities/platform.owner-notify/bin'
        with patch.object(sys, 'path', [str(package), *sys.path]):
            from custody import open_router
            from receipt_transport import DeliveryQueue, ReceiptTransport
            from router import delivery_result
            from importlib.machinery import SourceFileLoader
            from importlib.util import module_from_spec, spec_from_loader
            loader = SourceFileLoader('fixture_owner_ingress', str(package / 'notice-ingress'))
            ingress = module_from_spec(spec_from_loader(loader.name, loader))
            loader.exec_module(ingress)

        state = self.root / 'router'
        state.mkdir()
        (state / 'state.json').write_text(json.dumps({'carried': {'active': True, 'sent_at': 1}}))
        target = fixtures.CONVERSATION
        conf = {'threadId': 'fixture-thread'}
        queue = DeliveryQueue(state / 'delivery', conf['threadId'], target)
        transport = ReceiptTransport(queue.submit, queue.lookup)
        router = open_router(state, [], {}, {}, transport)
        for index in range(32):
            args = Namespace(key=f'fixture:gateway:{index}', title=f'Fixture outage {index:02}',
                             severity='warn', body='', summary='⚠' * 200, link='', email_subject='')
            self.assertTrue(router.enqueue(args, conf).startswith('queued'))
        self.assertEqual(router.flush(conf, wait=0, retry_only=False), 1)
        batch = queue.claim()
        event = batch['effect']['event_id']
        urgent = Namespace(key='fixture:gateway:urgent', title='Critical owner notice', severity='crit',
                           body='', summary='Review the observation.', link='', email_subject='')
        self.assertTrue(router.enqueue(urgent, conf).startswith('queued'))

        capability = gateway.OWNER_DELIVERY_WATCHER
        permissions = [gateway.OPERATOR_ALERT_PERMISSION, gateway.OWNER_NOTICE_PERMISSION]
        self.lab.add_package(capability, {'watch': {'permissions': permissions,
                                                    'input_schema': 'unused.json'}},
                             permissions, {'unused.json': {}})
        entry = self.lab.entries[capability]
        entry['operations'] = {}
        manifest_path = Path(entry['root']) / gateway.MANIFEST
        manifest = json.loads(manifest_path.read_bytes())
        manifest.update(kind='watcher', operations=[])
        manifest_path.write_text(json.dumps(manifest))
        entry['files'][gateway.MANIFEST]['sha256'] = fixtures.digest(manifest_path.read_bytes())
        self.lab.write_inventory()
        self.gateway.runner.identities[capability] = 'nobody'
        self.watcher_core_read = False
        self.operator_alerts = True
        self.watcher_scope = {'owner': fixtures.OWNER, 'conversation': fixtures.CONVERSATION,
                              'run': str(uuid.uuid4()), 'fence': 2, 'watcher': str(uuid.uuid4())}
        binding = {'owner': fixtures.OWNER, 'conversation': fixtures.CONVERSATION,
                   'id': capability, 'version': fixtures.VERSION, 'target': target, 'operation': 'watch'}

        path = self.root / 'owner-notice.sock'
        runner_result = ('succeeded', {'operator_alerts': [batch['effect']], 'owner_delivery_target': target})
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as server:
            server.bind(str(path))
            os.chown(path, 0, 65534)
            path.chmod(0o660)
            server.listen()
            server.settimeout(4)
            self.gateway.runner.owner_notice_peer = {'socket': str(path), 'gid': 65534}

            # Simulate lost acknowledgment after actual private Core settlement.
            with patch.object(self.gateway, 'confirm_owner_delivery'):
                with patch.object(self.gateway.runner, 'run', return_value=runner_result):
                    first = self.gateway.run_watcher(binding)
            self.assertEqual(first['alert_status'], 'committed')
            self.assertEqual(queue.claim(), batch)

            def confirm():
                peer, _ = server.accept()
                with peer:
                    ingress.handle(peer, {}, router.enqueue, queue)

            def run_with_confirmation():
                worker = threading.Thread(target=confirm)
                worker.start()
                try:
                    return self.gateway.run_watcher(binding)
                finally:
                    worker.join()

            replay = run_with_confirmation()
            self.assertTrue(replay['replayed'])
            self.assertEqual(replay['alert_post_ids'], {event: first['alert_post_ids'][event]})
            self.assertEqual(len(self.settle_calls), 1)

            posted = [batch['effect']]
            for _ in range(32):
                reopened = open_router(state, [], {}, {}, transport)
                self.assertEqual(reopened.flush(conf, wait=0, retry_only=False), 0)
                self.assertIsNone(queue.claim())
                if reopened.flush(conf, wait=0, retry_only=False) == 0:
                    break
                waiting = queue.claim()
                self.assertIsNotNone(waiting)
                effect = waiting['effect']
                self.assertLess(len(delivery_result(effect, target)), gateway.MAX_RESULT)
                self.watcher_scope['run'] = str(uuid.uuid4())
                result = ('succeeded', {'operator_alerts': [effect], 'owner_delivery_target': target})
                with patch.object(self.gateway.runner, 'run', return_value=result):
                    settled = run_with_confirmation()
                self.assertEqual(settled['alert_status'], 'committed')
                self.assertEqual(queue.lookup('core', effect['event_id'].removeprefix('owner:'))['provider_id'],
                                 settled['alert_post_ids'][effect['event_id']])
                posted.append(effect)
            else:
                self.fail('owner notice backlog did not drain through the gateway')

        self.assertGreater(len(posted), 2)
        self.assertIn(urgent.title, posted[1]['text'])
        self.assertIn('carried', reopened.load_state())
        self.assertEqual([call['operator_alerts'] for call in self.settle_calls], [[effect] for effect in posted])
        self.assertEqual(len({effect['event_id'] for effect in posted}), len(posted))
        combined = '\n'.join(effect['text'] for effect in posted)
        for index in range(32):
            self.assertEqual(combined.count(f'Fixture outage {index:02}'), 1)
        self.assertEqual(combined.count(urgent.title), 1)


class DispatchReadinessTests(unittest.TestCase):
    def test_recovery_refuses_an_untrusted_systemctl_before_launch(self):
        def replaceable(_path):
            raise Refused('capability_package_custody')
        runner = gateway.SystemdRunner({'systemd_run': '/runner', 'systemctl': '/control'}, replaceable)
        with patch.object(gateway.subprocess, 'run') as command:
            with self.assertRaisesRegex(Refused, 'capability_package_custody'):
                runner.confirm_stopped(gateway.unit_name(str(uuid.uuid4())))
        command.assert_not_called()

    def test_default_and_wrong_version_are_unavailable(self):
        client = gateway.CoreHttp(Path('/unused'), '/unused', 1)
        self.assertFalse(client.dispatch_available({}))
        client.selected = 1
        self.assertFalse(client.dispatch_available({}))
        scope = {'owner_id': str(uuid.uuid4()), 'conversation_id': str(uuid.uuid4()),
                 'run_id': str(uuid.uuid4()), 'dispatch_fence': 1}
        with patch.object(gateway.CoreHttp, 'DISPATCH_VERSION', 1), \
             patch.object(client, 'dispatch_credentials', return_value=('fixture-grant', 'fixture-bearer')), \
             patch.object(client, '_request', return_value={'dispatch_version': 2}) as call:
            self.assertFalse(client.dispatch_available(scope))
            call.return_value = {'dispatch_version': 1}
            self.assertTrue(client.dispatch_available(scope))
            self.assertTrue(call.call_args.args[1].startswith(dispatch.START))
