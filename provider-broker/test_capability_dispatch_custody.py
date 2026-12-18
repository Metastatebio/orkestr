"""Regression fixtures for the Root-only dispatch guard and source custody."""
import json
import os
from pathlib import Path
import socket
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
import uuid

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
            entry.begin(call, snapshot, 'a' * 64, 'b' * 64, None)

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
        self.assertFalse((journal_path / invocation / 'grant').exists())
        self.assertFalse((journal_path / invocation / 'broker').exists())
        dispatch.Journal(journal_path, core, runner).reconcile()
        self.assertEqual(len(core.settle), 2)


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
