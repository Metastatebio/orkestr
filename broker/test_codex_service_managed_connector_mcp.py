"""connector.thread-bridge through the grant-gated capability gateway (ORK-921 W4-06).

The package carries the V1 thread-bridge MCP tools as operations with their V1
input schemas. These tests install it into the W1-04 gateway lab (fake Core,
fake systemd-run, disposable directories) and check that:

- the package schemas equal the V1 snapshot and every operation has an
  inventory row in docs/architecture/v1-connector-mcp-switch.tsv;
- an ungranted or revoked chat discovers and executes zero operations;
- three authorized non-owner probes pass the whole gate and reach the runner;
- invalid arguments, Core writes and long waits refuse before any runner.

Synthetic fixtures only. No provider, account, Core database or unit is touched.
"""
import csv
import json
from pathlib import Path
import unittest

from codex_service import capability_gateway as gateway
from codex_service.contract import Refused
from test_codex_service_managed_capability_gateway import CONVERSATION, FOREIGN, PROVIDERS, VERSION, Lab, scope

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / 'capabilities' / 'connector.thread-bridge'
INVENTORY = ROOT / 'docs' / 'architecture' / 'v1-connector-mcp-switch.tsv'
CAPABILITY = 'connector.thread-bridge'
READ_RUNNER = {'core_read_peer': {'socket': '/run/orkestr/core-read-fixture.sock', 'uid': 65534, 'gid': 65534}}


def manifest_operations():
    """Operations, permissions and schema paths parsed from orkestr.yaml.

    The manifest uses one flow list per field, so a line parser is enough and
    keeps this test free of a YAML dependency.
    """
    operations, current = {}, None
    for line in (PACKAGE / 'orkestr.yaml').read_text().splitlines():
        stripped = line.strip()
        if stripped.startswith('- name: '):
            current = stripped[len('- name: '):]
            operations[current] = {}
        elif current and stripped.startswith('permissions: ['):
            operations[current]['permissions'] = [p.strip() for p in stripped[len('permissions: ['):-1].split(',')]
        elif current and stripped.startswith('input_schema: '):
            operations[current]['input_schema'] = stripped[len('input_schema: '):]
        elif not line.startswith(' '):
            current = None
    return operations


def capability_permissions():
    for line in (PACKAGE / 'orkestr.yaml').read_text().splitlines():
        if line.startswith('permissions: ['):
            return [p.strip() for p in line[len('permissions: ['):-1].split(',')]
    raise AssertionError('capability permissions missing')


OPERATIONS = manifest_operations()
SNAPSHOT = json.loads((PACKAGE / 'fixtures' / 'v1-tool-schemas.json').read_text())['tools']
PROBES = json.loads((PACKAGE / 'fixtures' / 'probes.json').read_text())
SOURCE = json.loads((PACKAGE / 'v1-source.json').read_text())


def schema(name):
    return json.loads((PACKAGE / OPERATIONS[name]['input_schema']).read_text())


def lab(case, runner=READ_RUNNER):
    value = Lab(case, runner_config=runner)
    value.add_package(CAPABILITY, OPERATIONS, capability_permissions(),
                      {row['input_schema']: schema(name) for name, row in OPERATIONS.items()})
    value.write_inventory()
    value.core.register(CAPABILITY, package=value.entries[CAPABILITY]['package'])
    return value


def call(operation, arguments):
    return {'id': CAPABILITY, 'version': VERSION, 'operation': operation, 'arguments': arguments}


def inventory_rows():
    with INVENTORY.open(newline='') as handle:
        return list(csv.DictReader(handle, delimiter='\t'))


class ContractTests(unittest.TestCase):
    def test_package_schemas_equal_the_v1_snapshot(self):
        self.assertEqual(sorted(OPERATIONS), sorted(SNAPSHOT))
        for name in OPERATIONS:
            with self.subTest(operation=name):
                self.assertEqual(schema(name), SNAPSHOT[name]['input_schema'])
                gateway.check_schema(schema(name))
        self.assertRegex(SOURCE['legacy_commit'], r'^[0-9a-f]{40}$')
        self.assertTrue(SOURCE['source_files'])
        for row in SOURCE['source_files']:
            self.assertRegex(row['sha256'], r'^[0-9a-f]{64}$')

    def test_every_operation_has_exactly_one_v1_oauth_scope(self):
        scoped = [name for names in SOURCE['oauth_scope_per_operation'].values() for name in names]
        self.assertEqual(sorted(scoped), sorted(OPERATIONS))
        read_only = {name for name, row in SNAPSHOT.items() if row['read_only_hint']}
        self.assertLessEqual(read_only, set(SOURCE['oauth_scope_per_operation']['threads:read']))

    def test_inventory_rows_cover_every_operation_with_a_disposition(self):
        rows = inventory_rows()
        self.assertTrue(rows)
        for row in rows:
            with self.subTest(row=row['surface'] + ':' + row['operation']):
                self.assertIn(row['disposition'], ('port', 'retire', 'keep'))
                self.assertTrue(row['reason'])
                self.assertRegex(row['count'], r'^(\d+|n/a)$')
                if row['disposition'] == 'retire':
                    self.assertTrue(row['count'] == '0' or row['reason'].startswith('zero successful'), row)
        bridge = {row['operation']: row for row in rows if row['surface'] == 'thread_bridge_mcp'
                  and row['kind'] == 'tool'}
        self.assertEqual(sorted(bridge), sorted(OPERATIONS))
        for name, row in bridge.items():
            self.assertEqual(row['disposition'], 'port', name)
            self.assertEqual(row['v2_route'], CAPABILITY + '.' + name)

    def test_probe_fixtures_match_the_schemas(self):
        self.assertEqual(len(PROBES['authorized']), 3)
        self.assertNotIn('owner', json.dumps(PROBES['principal']).lower().replace('non-owner', ''))
        for row in PROBES['authorized'] + PROBES['valid']:
            with self.subTest(row=row):
                gateway.validate_arguments(schema(row['operation']), row['arguments'])
        for row in PROBES['invalid']:
            with self.subTest(row=row), self.assertRaises(Refused):
                gateway.validate_arguments(schema(row['operation']), row['arguments'])


class GrantGateTests(unittest.TestCase):
    def assert_nothing_ran(self, value, reason, arguments, provider='codex', caller=None, authorized=False):
        with self.assertRaisesRegex(Refused, reason):
            value.serve(gateway.CALL, arguments, provider, caller=caller)
        self.assertEqual(value.launched(), [], reason)
        if not authorized:
            self.assertEqual([c for c in value.core.authorize_calls if c[1]['id'] == CAPABILITY], [], reason)
        self.assertEqual(value.core.finished, [], reason)

    def test_ungranted_chat_discovers_and_executes_zero_operations(self):
        for provider in PROVIDERS:
            value = lab(self)
            value.grant(CAPABILITY, conversation=FOREIGN)
            listed = value.serve(gateway.LIST, {}, provider)
            self.assertNotIn(CAPABILITY, [row['id'] for row in listed['capabilities']])
            with self.assertRaisesRegex(Refused, 'capability_not_found'):
                value.serve(gateway.DESCRIBE, {'id': CAPABILITY}, provider)
            for row in PROBES['authorized'] + PROBES['valid']:
                with self.subTest(provider=provider, operation=row['operation']):
                    self.assert_nothing_ran(value, 'capability_not_found', call(row['operation'], row['arguments']),
                                            provider)

    def test_revoked_grant_discovers_and_executes_zero_operations(self):
        value = lab(self)
        value.grant(CAPABILITY)
        listed = value.serve(gateway.LIST, {})['capabilities']
        self.assertEqual([row['id'] for row in listed], [CAPABILITY])
        self.assertEqual(sorted(listed[0]['operations']), sorted(OPERATIONS))
        value.core.grants[CONVERSATION].discard(CAPABILITY)
        self.assertEqual(value.serve(gateway.LIST, {})['capabilities'], [])
        with self.assertRaisesRegex(Refused, 'capability_not_found'):
            value.serve(gateway.DESCRIBE, {'id': CAPABILITY})
        for row in PROBES['authorized']:
            self.assert_nothing_ran(value, 'capability_not_found', call(row['operation'], row['arguments']))
        # A revoke that lands while Core authorizes the call still runs nothing.
        value = lab(self)
        value.grant(CAPABILITY)
        value.core.revoke_on_authorize = True
        probe = PROBES['authorized'][0]
        self.assert_nothing_ran(value, 'capability_not_found', call(probe['operation'], probe['arguments']),
                                authorized=True)
        # A disabled or unhealthy capability is hidden even if Core's view leaked it.
        for field, state in (('lifecycle', 'disabled'), ('health', 'failed')):
            value = lab(self)
            value.grant(CAPABILITY)
            value.core.leaky = True
            value.core.rows[CAPABILITY][field] = state
            self.assertEqual(value.serve(gateway.LIST, {})['capabilities'], [])
            self.assert_nothing_ran(value, 'capability_not_found', call(probe['operation'], probe['arguments']))

    def test_three_authorized_non_owner_probes_pass_the_gate(self):
        for provider in PROVIDERS:
            value = lab(self)
            value.grant(CAPABILITY)
            described = value.serve(gateway.DESCRIBE, {'id': CAPABILITY}, provider)
            self.assertEqual({row['name']: row['input_schema'] for row in described['operations']},
                             {name: SNAPSHOT[name]['input_schema'] for name in OPERATIONS})
            for index, row in enumerate(PROBES['authorized']):
                with self.subTest(provider=provider, probe=row['id']):
                    result = value.serve(gateway.CALL, call(row['operation'], row['arguments']), provider,
                                         request_key='mcp:' + row['id'])
                    self.assertEqual(result['result']['operation'], row['operation'])
                    self.assertEqual(result['result']['conversation'], CONVERSATION)
                    self.assertEqual(len(value.launched()), index + 1)
            self.assertEqual([c for c, _ in value.core.authorize_calls], [CONVERSATION] * 3)
            audit = [row for row in value.audit() if row.get('capability') == CAPABILITY]
            self.assertTrue(audit)
            # The audit keeps the argument digest, never the arguments.
            text = json.dumps(audit)
            self.assertNotIn('fixture-thread-1', text)
            self.assertNotIn('thread_id', text)

    def test_invalid_arguments_refuse_before_core_authorization(self):
        value = lab(self)
        value.grant(CAPABILITY)
        for row in PROBES['invalid']:
            with self.subTest(row=row):
                self.assert_nothing_ran(value, 'capability_arguments_invalid', call(row['operation'], row['arguments']))
        # A chat named in the arguments cannot redirect the call to another conversation.
        self.assert_nothing_ran(value, 'capability_arguments_invalid',
                                call('read_thread', {'thread_id': 'fixture-thread-1', 'conversation_id': FOREIGN}))
        result = value.serve(gateway.CALL, call('read_thread', {'thread_id': 'fixture-thread-1'}),
                             caller=scope('claude'))
        self.assertEqual(result['result']['conversation'], CONVERSATION)

    def test_operations_the_w1_runner_cannot_execute_refuse_before_authorization(self):
        # Core writes (comment, send, file hand-off) and file-store reads have no
        # W1 runner mapping. They stay fail-closed until Core serves them natively.
        value = lab(self)
        value.grant(CAPABILITY)
        unsupported = {name for name, row in OPERATIONS.items()
                       if any(not p.startswith('core:read:') for p in row['permissions'])}
        self.assertEqual(unsupported, {'comment_on_thread', 'send_message', 'send_file_to_thread',
                                       'list_thread_files', 'get_thread_file'})
        for row in PROBES['valid']:
            if row['operation'] in unsupported:
                with self.subTest(operation=row['operation']):
                    self.assert_nothing_ran(value, 'capability_permission_unsupported',
                                            call(row['operation'], row['arguments']))
        # Without a Core read peer even the read operations refuse.
        value = lab(self, runner=None)
        value.grant(CAPABILITY)
        probe = PROBES['authorized'][1]
        self.assert_nothing_ran(value, 'capability_permission_unsupported', call(probe['operation'], probe['arguments']))

    def test_wait_for_reply_exceeds_the_runner_deadline(self):
        # V1 waits up to 45 s; the W1 gateway caps a call at 25 s. The wait has
        # to be served by Core's own route, not by a runner.
        self.assertEqual(SNAPSHOT['wait_for_reply']['input_schema']['properties']['timeout_seconds']['maximum'], 45)
        with self.assertRaisesRegex(Refused, 'capability_gateway_timeout'):
            gateway.Gateway(None, None, None, None, timeout_ms=45000)


if __name__ == '__main__':
    unittest.main()
