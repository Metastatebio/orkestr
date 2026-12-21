"""Model-switch W1 call parity using the pinned adapter and fixture processes."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from codex_service import capability_gateway as gateway
from codex_service import model_switch_runner as runner
from codex_service.contract import Refused

ROOT = Path(__file__).resolve().parents[1]
ADAPTER = Path(os.environ.get('ORKESTR_ADAPTER_SOURCE', ROOT / 'compat/v1_runtime'))
SPEC = importlib.util.spec_from_file_location('adapter_switch_tool', ADAPTER / 'switch_tool.py')
ADAPTER_TOOL = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ADAPTER_TOOL)
FIXTURES = ROOT / 'tests/contracts/whatsapp/v1/egress'
CONVERSATION = '8d3c7d1e-1111-4222-8333-444455556666'
OWNER = '11111111-1111-4111-8111-111111111111'
CALL = '22222222-2222-4222-8222-222222222222'


def command_args():
    fixtures = json.loads((FIXTURES / 'commands.json').read_text())
    for case in fixtures['cases']:
        for call in case.get('tool_calls', []):
            if call['args'] != ['--history']:
                yield call['args'], call['kind']


class ModelSwitchRunner(unittest.TestCase):
    def test_adapter_argv_and_subprocess_outputs(self):
        switcher = ADAPTER_TOOL.Switcher(tool='/fixture/orkestr-model-switch')
        switcher.trusted = lambda: True
        calls = list(command_args())
        self.assertTrue(calls)
        calls.append((['--layer', 'deep', '--scope', CONVERSATION, '--from', 'test-model',
                       '--to', 'default', '--reason', 'model-unavailable:' + CALL], 'recovery'))
        with patch.object(runner.subprocess, 'run') as process:
            for args, kind in calls:
                with self.subTest(kind=kind, args=args):
                    seconds = runner.timeout({'args': args}, CONVERSATION)
                    self.assertEqual(seconds, ADAPTER_TOOL.TIMEOUTS[kind])
                    process.return_value = SimpleNamespace(returncode=5, stdout='plan\n', stderr='refused\n')
                    expected = switcher.call(args, kind)
                    adapter_call = process.call_args
                    got = runner.run(args, seconds, 'a' * 64, tool=Path(switcher.tool),
                                     check=lambda *_: True)
                    self.assertEqual(process.call_args, adapter_call)
                    self.assertEqual(got, dict(zip(('code', 'stdout', 'stderr'), expected)))

    def test_history_orders_and_skips_records_like_the_adapter(self):
        with tempfile.TemporaryDirectory() as directory:
            records = Path(directory)
            (records / 'older.json').write_text('{"at":"2026-01","kind":"switch"}')
            (records / 'newer.json').write_text('{"at":"2026-02","kind":"switch"}')
            (records / 'tie.json').write_text('{"at":"2026-02","kind":"switch"}')
            (records / 'invalid.json').write_text('{')
            for path in records.iterdir():
                path.chmod(0o600)
            adapter = ADAPTER_TOOL.Switcher(records=records)
            self.assertEqual(runner.history(records, uid=os.geteuid()), {'records': adapter.history()})
            (records / 'link.json').symlink_to(records / 'older.json')
            self.assertEqual(len(runner.history(records, uid=os.geteuid())['records']), 3)

    def test_fake_core_claim_runs_only_for_the_configured_owner(self):
        class FakeCore:
            starts = 0

            def core_call(self, path, body, *, deadline=None):
                if path == gateway.CORE_CALL_CLAIM:
                    return {'claim': claim}
                self.settlement = body
                return {'settled': True}

        with tempfile.TemporaryDirectory() as directory:
            audit = gateway.Audit(Path(directory) / 'audit')
            schema = json.loads((ROOT / 'capabilities/orkestr.whatsapp-model-switch/schemas/run.json').read_text())
            evidence = {'version': '0.1.0'}
            package = SimpleNamespace(
                id=runner.CAPABILITY, state=None, secrets=(), version='0.1.0', evidence=evidence,
                operation=lambda op: {'name': op, 'permissions': [runner.PERMISSIONS[op]]},
                schema=lambda _: schema,
            )

            def snapshot(*_):
                path = Path(directory) / 'snapshot'
                path.mkdir()
                return SimpleNamespace(directory=path, retained=False)

            package.snapshot = snapshot
            installed = SimpleNamespace(get=lambda *_: package)
            systemd = gateway.SystemdRunner({
                'systemd_run': '/usr/bin/systemd-run', 'systemctl': '/usr/bin/systemctl',
                'model_switch': {'owner': OWNER, 'tool_sha256': 'a' * 64},
            }, custody=lambda _: None)
            core = FakeCore()

            def run(plan, _snapshot, invocation, conversation, argv, *_):
                self.assertTrue(plan.model_switch)
                self.assertEqual((invocation, conversation), (CALL, CONVERSATION))
                self.assertEqual(json.loads(argv), {'args': ['--status', '--json']})
                core.starts += 1
                return 'succeeded', {'code': 0, 'stdout': '{}', 'stderr': ''}

            systemd.run = run
            dispatch = gateway.Gateway(core, installed, systemd, audit)
            for owner, expected in ((CALL, 'failed'), (OWNER, 'succeeded')):
                with self.subTest(owner=owner):
                    claim = {'id': CALL, 'owner': owner, 'conversation': CONVERSATION,
                             'capability': runner.CAPABILITY, 'operation': 'run',
                             'arguments': {'args': ['--status', '--json']}, 'package': evidence,
                             'deadline_ms': int(time.time() * 1000) + 10_000, 'claim': CALL}
                    dispatch.run_core_call()
                    self.assertEqual(core.settlement['outcome'], expected)
                    self.assertEqual(core.starts, int(owner == OWNER))

    def test_fixed_root_runner_checks_owner_and_rejects_non_adapter_argv(self):
        systemd = gateway.SystemdRunner({
            'systemd_run': '/usr/bin/systemd-run', 'systemctl': '/usr/bin/systemctl',
            'model_switch': {'owner': OWNER, 'tool_sha256': 'a' * 64},
        }, custody=lambda _: None)
        package = SimpleNamespace(
            id=runner.CAPABILITY, state=None, secrets=(),
            operation=lambda op: {'permissions': [runner.PERMISSIONS[op]]},
        )
        args = {'args': ['--status', '--json']}
        with self.assertRaisesRegex(Refused, 'capability_model_switch_unavailable'):
            systemd.prepare_model_switch(package, 'run', args, CONVERSATION, CALL)
        for argv in (['--status', '--json', '--all'],
                     ['--revert', '../other', '--dry-run'],
                     ['--layer', 'deep', '--to', 'sample', '--scope', CALL, '--dry-run'],
                     ['--layer', 'deep', '--to', 'sample', '--scope', 'codex',
                      '--summary-file', '/tmp/summary', '--dry-run']):
            with self.subTest(argv=argv), self.assertRaisesRegex(Refused, 'capability_schema_invalid'):
                systemd.prepare_model_switch(package, 'run', {'args': argv}, CONVERSATION, OWNER)
        plan = systemd.prepare_model_switch(package, 'run', args, CONVERSATION, OWNER)
        deadline = int(time.time() * 1000) + 5000
        _, command = systemd.command(plan, SimpleNamespace(gate=Path('/fixture/admission')),
                                     (), CALL, CONVERSATION, deadline, 5000)
        self.assertEqual(command[-10:], [
            '--', '/usr/bin/python3', '-I', '-S', '-B', str(Path(runner.__file__).resolve()),
            'run', CONVERSATION, str(deadline), 'a' * 64,
        ])
        self.assertNotIn('--status', command)
