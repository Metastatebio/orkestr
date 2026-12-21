"""Grant-gated orkestr_capability.{list,describe,call} (ORK-921 W1-04).

Synthetic fixtures only: a fake Core with the Store's authorization rules, a
fake systemd-run that executes the package entry in place, and disposable
package, inventory, grant and audit directories. No provider, account,
credential, Core database or systemd unit is touched.
"""
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import socket
import socketserver
import sqlite3
import stat
import struct
import sys
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from codex_service import capability_gateway as gateway
from codex_service import managed_capabilities
from codex_service.contract import Refused, canonical
from codex_service.managed_advertisement import claude_options, codex_options
from codex_service.managed_http import Peer, tools

CONVERSATION = '11111111-1111-4111-8111-111111111111'
FOREIGN = '22222222-2222-4222-8222-222222222222'
OWNER = '33333333-3333-4333-8333-333333333333'
SECRET_VALUE = 'synthetic-credential-value-never-copied'
GRANT = 'ab' * 32
LOOKUP = 'example.lookup'
PUBLISH = 'example.publish'
VERSION = '1.2.3'
PROVIDERS = ('codex', 'claude')


def scope(provider='codex', conversation=CONVERSATION):
    return {'owner_id': OWNER, 'conversation_id': conversation, 'session_id': 'session-synthetic',
            'generation': 1, 'incarnation': 'incarnation-synthetic', 'provider': provider,
            'window_id': '44444444-4444-4444-8444-444444444444', 'caller_pid': 4242}


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def evidence(version=VERSION, seed='1'):
    return {'version': version, 'manifest_sha256': seed * 64, 'source_commit': 'c' * 40,
            'package_sha256': 'd' * 64, 'release_lock_sha256': 'e' * 64}


LOOKUP_SCHEMA = {'$schema': 'https://json-schema.org/draft/2020-12/schema', 'type': 'object',
                 'properties': {'sample_id': {'type': 'string', 'pattern': '^fixture-[0-9]+$', 'maxLength': 32},
                                'sleep_ms': {'type': 'integer', 'minimum': 0, 'maximum': 60000}},
                 'required': ['sample_id'], 'additionalProperties': False}
PUBLISH_SCHEMA = {'type': 'object', 'properties': {'site': {'type': 'string', 'maxLength': 64}},
                  'required': ['site'], 'additionalProperties': False}

# The entry echoes what the runner gave it: its environment and the argument
# digest, never the arguments or credential bytes.
ENTRY = '''#!%s -ISB
import hashlib, json, os, sys, time
raw = sys.stdin.buffer.read()
value = json.loads(raw)
if value.get('sleep_ms'):
    time.sleep(value['sleep_ms'] / 1000)
print(json.dumps({'argument_sha256': hashlib.sha256(raw).hexdigest(),
                  'conversation': os.environ.get('ORKESTR_CAPABILITY_CONVERSATION'),
                  'operation': os.environ.get('ORKESTR_CAPABILITY_OPERATION')}))
''' % sys.executable

# Stands in for systemd-run: records argv, runs the entry with the --setenv
# environment and the same stdin/stdout, propagates the exit status.
FAKE_SYSTEMD_RUN = '''#!%s -ISB
import json, os, subprocess, sys
argv = sys.argv[1:]
gate = next(value.split('=', 2)[2] for value in argv if value.startswith('--property=ConditionPathExists='))
if not os.path.isfile(gate):
    sys.exit(1)
with open(%r, 'a') as log:
    log.write(json.dumps(argv) + '\\n')
split = argv.index('--')
env = {'PATH': '/usr/bin:/bin'}
for item in argv[:split]:
    if item.startswith('--setenv='):
        key, value = item[len('--setenv='):].split('=', 1)
        env[key] = value
root = next(value.split('=', 2)[2] for value in argv if value.startswith('--property=RootDirectory='))
entry = root + argv[split + 1]
os.execve(entry, [entry], env)
'''

FAKE_SYSTEMCTL = '''#!%s -ISB
import json, sys
with open(%r, 'a') as log:
    log.write(json.dumps(sys.argv[1:]) + '\\n')
if sys.argv[1] == 'show':
    print('LoadState=loaded\\nActiveState=inactive\\nJob=\\nControlGroup=')
'''

FAKE_NFT = '''#!%s -ISB
import sys
with open(%r, 'ab') as log:
    log.write(sys.stdin.buffer.read())
'''


class FakeCore:
    """Core's running-agent view and `authorize_capability_call` rules."""

    def __init__(self):
        self.rows = {}
        self.grants = {CONVERSATION: set()}
        self.packages = {}
        self.receipts = {}
        self.granted_calls = []
        self.authorize_calls = []
        self.finished = []
        self.leaky = False
        self.revoke_on_authorize = False

    def dispatch_available(self, conversation):
        return True

    def register(self, capability, version=VERSION, lifecycle='active', health='healthy', package=None):
        self.rows[capability] = {'id': capability, 'version': version, 'owner': 'thread:example-owner',
                                 'kind': 'host_tool', 'lifecycle': lifecycle, 'health': health,
                                 'last_run_at_ms': None}
        self.packages[capability] = package or evidence(version)

    def granted(self, conversation):
        self.granted_calls.append(conversation)
        result = []
        for capability in sorted(self.grants.get(conversation, ())):
            row = self.rows[capability]
            if self.leaky or (row['lifecycle'] == 'active' and row['health'] == 'healthy'):
                result.append(dict(row))
        return result

    def authorize(self, conversation, call):
        self.authorize_calls.append((conversation, call))
        if call['request_id'] in self.receipts:
            receipt = self.receipts[call['request_id']]
            if receipt['outcome'] == 'denied':
                raise Refused('capability_not_found')
            return {'state': 'recorded', 'outcome': receipt['outcome']}
        if self.revoke_on_authorize:
            self.grants[conversation].discard(call['id'])
        row = self.rows.get(call['id'])
        allowed = (row is not None and call['id'] in self.grants.get(conversation, ())
                   and row['version'] == call['version'] and row['lifecycle'] == 'active'
                   and row['health'] == 'healthy' and self.packages[call['id']] == call['installed_package'])
        self.receipts[call['request_id']] = {'outcome': 'running' if allowed else 'denied'}
        if not allowed:
            raise Refused('capability_not_found')
        return {'state': 'start', 'id': call['request_id'], 'operation': call['operation'],
                'package': call['installed_package'],
                'deadline_at_ms': int(time.time() * 1000) + call['timeout_ms']}

    def finish(self, invocation, outcome):
        self.finished.append((invocation, outcome))
        self.receipts[invocation]['outcome'] = outcome


class Lab:
    def __init__(self, case, runner_config=None, custody=lambda path: None):
        self.temporary = tempfile.TemporaryDirectory(prefix='capability-gateway-')
        case.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.launches = self.root / 'systemd-run.log'
        self.stops = self.root / 'systemctl.log'
        self.nft = self.root / 'nft.log'
        self.accepted = self.root / 'accepted-releases.json'
        self.area = self.root / 'area'
        self.area.mkdir()
        for name, body in (('systemd-run', FAKE_SYSTEMD_RUN % (sys.executable, str(self.launches))),
                           ('systemctl', FAKE_SYSTEMCTL % (sys.executable, str(self.stops))),
                           ('nft', FAKE_NFT % (sys.executable, str(self.nft)))):
            path = self.root / name
            path.write_text(body)
            path.chmod(0o755)
        self.inventory = self.root / 'installed.json'
        self.entries = {}
        self.add_package(LOOKUP, {'lookup': {'permissions': ['fs:read:fixture-data'],
                                             'input_schema': 'schemas/lookup.json'}},
                         permissions=['fs:read:fixture-data'], schemas={'schemas/lookup.json': LOOKUP_SCHEMA})
        self.add_package(PUBLISH, {'publish': {'permissions': ['net:egress:fixture-site', 'credential:read:granted'],
                                               'input_schema': 'schemas/publish.json'},
                                   'refresh': {'permissions': ['core:read:bindings'],
                                               'input_schema': 'schemas/publish.json'}},
                         permissions=['net:egress:fixture-site', 'credential:read:granted', 'core:read:bindings'],
                         secrets=['fixture-site-token'], schemas={'schemas/publish.json': PUBLISH_SCHEMA})
        self.write_inventory()
        config = {'systemd_run': str(self.root / 'systemd-run'), 'systemctl': str(self.root / 'systemctl'),
                  'areas': {'fixture-data': str(self.area)},
                  'egress': {'fixture-site': {'address': '192.0.2.17', 'port': 443}},
                  'identities': {PUBLISH: 'orkestr-cap-fixture'},
                  'credential_socket': '/run/orkestr-credentials/socket'}
        config.update(runner_config or {})
        self.core = FakeCore()
        self.core.register(LOOKUP, package=self.entries[LOOKUP]['package'])
        self.core.register(PUBLISH, package=self.entries[PUBLISH]['package'])
        self.audit_dir = self.root / 'audit'
        runner = gateway.SystemdRunner(config, custody)
        runner.nft = str(self.root / 'nft')
        runner.dedicated_identity = lambda user: (61234, 61234)
        runner.empty_cgroup = lambda unit: True
        self.gateway = gateway.Gateway(self.core, gateway.Installed(self.inventory, custody, self.accepted),
                                       runner, gateway.Audit(self.audit_dir),
                                       timeout_ms=5000)

    def add_package(self, capability, operations, permissions, schemas, secrets=()):
        root = self.root / 'packages' / capability / VERSION
        files = {}
        for relative, schema in schemas.items():
            path = root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(schema))
            files[relative] = {'sha256': digest(path.read_bytes()), 'executable': False}
        for name in operations:
            path = root / 'bin' / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(ENTRY)
            path.chmod(0o755)
            files['bin/' + name] = {'sha256': digest(path.read_bytes()), 'executable': True}
        reviewed = {'id': capability, 'version': VERSION, 'schema_version': 1, 'kind': 'host_tool',
                    'permissions': list(permissions), 'secrets': list(secrets), 'state': None,
                    'operations': [{'name': name, **operation} for name, operation in operations.items()]}
        manifest = root / gateway.MANIFEST
        manifest.write_bytes(canonical(reviewed))
        files[gateway.MANIFEST] = {'sha256': digest(manifest.read_bytes()), 'executable': False}
        artifact = {**evidence(), 'package_sha256': digest(capability.encode())}
        self.entries[capability] = {'version': VERSION, 'root': str(root), 'package': artifact,
                                    'permissions': list(permissions), 'secrets': list(secrets), 'state': None,
                                    'operations': operations, 'files': files}

    def write_inventory(self):
        packages = []
        for capability, entry in self.entries.items():
            package = entry['package']
            package['manifest_sha256'] = entry['files'][gateway.MANIFEST]['sha256']
            payload = digest(canonical({'id': capability, **{key: entry[key] for key in
                                       ('version', 'permissions', 'secrets', 'state', 'operations', 'files')}}))
            packages.append({'sha256': package['package_sha256'], 'source_sha': package['source_commit'],
                             'payload_sha256': payload})
        self.accepted.write_text(json.dumps({'current': {'lock_sha256': evidence()['release_lock_sha256'],
                                                         'packages': packages}}))
        self.inventory.write_text(json.dumps({'format': gateway.INVENTORY_FORMAT, 'capabilities': self.entries}))

    def grant(self, *capabilities, conversation=CONVERSATION):
        self.core.grants.setdefault(conversation, set()).update(capabilities)

    def launched(self):
        if not self.launches.exists():
            return []
        return [json.loads(line) for line in self.launches.read_text().splitlines()]

    def audit(self):
        rows = []
        for path in sorted(self.audit_dir.glob('*.jsonl')):
            rows.extend(json.loads(line) for line in path.read_text().splitlines())
        return rows

    def job(self, tool, arguments, provider='codex', request_key='mcp:fixture', caller=None):
        value = gateway.Job(self.gateway, tool, caller or scope(provider), arguments, request_key,
                            int(time.time() * 1000) + 20000)
        value.thread.start()
        value.thread.join(30)
        return value

    def serve(self, tool, arguments, provider='codex', request_key='mcp:fixture', caller=None):
        job = self.job(tool, arguments, provider, request_key, caller)
        if job.error is not None:
            raise Refused(job.error)
        return job.value


def call(capability=LOOKUP, operation='lookup', arguments=None, version=VERSION):
    return {'id': capability, 'version': version, 'operation': operation,
            'arguments': {'sample_id': 'fixture-7'} if arguments is None else arguments}


class AdvertisementTests(unittest.TestCase):
    def test_fixed_tools_carry_no_capability_metadata_and_both_providers_share_the_surface(self):
        definitions = gateway.advertisements()
        self.assertEqual([tool['name'] for tool in definitions], list(gateway.NAMES))
        text = json.dumps(definitions)
        for private in (LOOKUP, PUBLISH, CONVERSATION, OWNER, 'conversation_id', 'chat', 'role'):
            self.assertNotIn(private, text)
        for tool in definitions:
            self.assertFalse(tool['inputSchema']['additionalProperties'])
        ingress = SimpleNamespace(manager=SimpleNamespace(desk=None, package=SimpleNamespace(runtime={})))
        self.assertFalse(set(gateway.NAMES) & {t['name'] for t in tools(ingress, scope())})
        ingress.gateway = Lab(self).gateway
        for provider in PROVIDERS:
            registered = tools(ingress, scope(provider))
            self.assertTrue(set(gateway.NAMES) <= {t['name'] for t in registered})
            manifest = managed_capabilities.manifest(scope(provider), registered)
            rows = {row['tool']: row for row in manifest['capabilities']}
            self.assertTrue(rows[gateway.CALL]['requires_operation_authorization'])
            self.assertFalse(rows[gateway.LIST]['requires_operation_authorization'])
            self.assertNotIn(LOOKUP, json.dumps(manifest))
        # Both providers reach the one managed MCP server that carries these tools.
        from unittest.mock import patch
        package = SimpleNamespace(runtime={'managed_operations': True}, identity_split=True,
                                  beta={'managed_host': {}})
        context = {'role': 'deep', 'setup': {'role': 'deep'}, 'managed_mcp_url': 'http://127.0.0.1:19345/mcp'}
        with patch('codex_service.identity.launch_context', return_value=context):
            self.assertIn('orkestr_managed', codex_options(package)[1])
            context['role'] = 'claude'
            self.assertIn('orkestr_managed', json.loads(claude_options(package)[1])['mcpServers'])


class DiscoveryTests(unittest.TestCase):
    def test_list_and_describe_show_only_this_conversations_current_grants(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.grant(PUBLISH, conversation=FOREIGN)
        for provider in PROVIDERS:
            listed = lab.serve(gateway.LIST, {}, provider)
            self.assertEqual([row['id'] for row in listed['capabilities']], [LOOKUP])
            self.assertEqual(listed['capabilities'][0]['operations'], ['lookup'])
            self.assertTrue(listed['capabilities'][0]['callable'])
            self.assertTrue(listed['capabilities'][0]['registry_eligible'])
            self.assertEqual(listed['conversation_id'], CONVERSATION)
            described = lab.serve(gateway.DESCRIBE, {'id': LOOKUP}, provider)
            self.assertEqual(described['operations'], [{'name': 'lookup', 'input_schema': LOOKUP_SCHEMA}])
            self.assertTrue(described['callable'])
            for hidden in ({'id': PUBLISH}, {'id': 'example.unknown'}):
                with self.assertRaisesRegex(Refused, 'capability_not_found'):
                    lab.serve(gateway.DESCRIBE, hidden, provider)
            text = json.dumps([listed, described])
            for private in (PUBLISH, FOREIGN, OWNER, str(lab.root), 'session-synthetic'):
                self.assertNotIn(private, text)
        foreign = lab.serve(gateway.LIST, {}, caller=scope('codex', FOREIGN))
        self.assertEqual([row['id'] for row in foreign['capabilities']], [PUBLISH])
        self.assertEqual(lab.launched(), [])
        self.assertEqual(lab.core.authorize_calls, [])

    def test_revocation_and_disable_apply_on_the_next_request_without_a_cache(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        self.assertEqual(len(lab.serve(gateway.LIST, {})['capabilities']), 1)
        lab.core.grants[CONVERSATION].clear()
        self.assertEqual(lab.serve(gateway.LIST, {})['capabilities'], [])
        with self.assertRaisesRegex(Refused, 'capability_not_found'):
            lab.serve(gateway.CALL, call())
        lab.grant(LOOKUP)
        lab.core.leaky = True
        lab.core.rows[LOOKUP]['lifecycle'] = 'disabled'
        self.assertEqual(lab.serve(gateway.LIST, {})['capabilities'], [])
        self.assertEqual(len(lab.core.granted_calls), 4, 'every request reads Core again')
        self.assertEqual(lab.launched(), [])

    def test_installed_version_drift_is_listed_as_not_callable(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.core.register(LOOKUP, version='1.3.0')
        row = lab.serve(gateway.LIST, {})['capabilities'][0]
        self.assertEqual((row['version'], row['callable'], row['operations'], row['reason']),
                         ('1.3.0', False, [], 'capability_installed_version_mismatch'))

    def test_release_upgrade_admits_the_current_lock_and_refuses_the_predecessor(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        self.assertEqual(lab.serve(gateway.CALL, call(), request_key='mcp:first-release')['outcome'], 'succeeded')
        # The next release installs the same capability at a higher release version.
        upgraded = '1.2.3000007'
        with patch.object(sys.modules[__name__], 'VERSION', upgraded):
            lab.add_package(LOOKUP, {'lookup': {'permissions': ['fs:read:fixture-data'],
                                                'input_schema': 'schemas/lookup.json'}},
                            permissions=['fs:read:fixture-data'], schemas={'schemas/lookup.json': LOOKUP_SCHEMA})
        lab.entries[LOOKUP]['package']['version'] = upgraded
        lab.write_inventory()
        lab.core.register(LOOKUP, version=upgraded, package=lab.entries[LOOKUP]['package'])
        result = lab.serve(gateway.CALL, call(version=upgraded), request_key='mcp:second-release')
        self.assertEqual(result['outcome'], 'succeeded')
        with self.assertRaisesRegex(Refused, 'capability_version_mismatch'):
            lab.serve(gateway.CALL, call(), request_key='mcp:previous-release')
        self.assertEqual(len(lab.launched()), 2)

    def test_release_rollback_restores_the_previous_lock_and_inventory(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        previous_entries = json.loads(json.dumps(lab.entries))
        previous_lock = json.loads(lab.accepted.read_text())['current']
        self.assertEqual(lab.serve(gateway.CALL, call(), request_key='mcp:previous')['outcome'], 'succeeded')
        upgraded = '1.2.3000007'
        with patch.object(sys.modules[__name__], 'VERSION', upgraded):
            lab.add_package(LOOKUP, {'lookup': {'permissions': ['fs:read:fixture-data'],
                                                'input_schema': 'schemas/lookup.json'}},
                            permissions=['fs:read:fixture-data'], schemas={'schemas/lookup.json': LOOKUP_SCHEMA})
        package = lab.entries[LOOKUP]['package']
        package.update(version=upgraded, release_lock_sha256='f' * 64, package_sha256='9' * 64)
        lab.write_inventory()
        release_lock = {**json.loads(lab.accepted.read_text())['current'], 'lock_sha256': 'f' * 64}
        lab.accepted.write_text(json.dumps({'current': release_lock, 'previous': previous_lock}))
        lab.core.register(LOOKUP, version=upgraded, package=package)
        self.assertEqual(lab.serve(gateway.CALL, call(version=upgraded), request_key='mcp:release')['outcome'],
                         'succeeded')

        # Rollback restores the previous inventory under the previous lock.
        lab.entries = previous_entries
        lab.inventory.write_text(json.dumps({'format': gateway.INVENTORY_FORMAT, 'capabilities': lab.entries}))
        lab.accepted.write_text(json.dumps({'current': previous_lock, 'previous': release_lock}))
        lab.core.register(LOOKUP, package=lab.entries[LOOKUP]['package'])
        self.assertEqual(lab.serve(gateway.CALL, call(), request_key='mcp:rolled-back')['outcome'], 'succeeded')
        with self.assertRaisesRegex(Refused, 'capability_version_mismatch'):
            lab.serve(gateway.CALL, call(version=upgraded), request_key='mcp:release-after-rollback')
        # The restored inventory is refused while the released lock is current.
        lab.accepted.write_text(json.dumps({'current': release_lock, 'previous': previous_lock}))
        with self.assertRaisesRegex(Refused, 'capability_package_changed'):
            lab.serve(gateway.CALL, call(), request_key='mcp:stale-inventory')
        self.assertEqual(len(lab.launched()), 3)

    def test_helper_drift_marks_discovery_not_callable_even_with_a_dispatch_route(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        entry = lab.entries[LOOKUP]
        helper = Path(entry['root']) / 'helper'
        helper.write_bytes(b'original synthetic helper')
        entry['files']['helper'] = {'sha256': digest(helper.read_bytes()), 'executable': False}
        lab.write_inventory()
        self.assertTrue(lab.serve(gateway.LIST, {})['capabilities'][0]['callable'])
        helper.write_bytes(b'changed synthetic helper')
        listed = lab.serve(gateway.LIST, {})['capabilities'][0]
        described = lab.serve(gateway.DESCRIBE, {'id': LOOKUP})
        for row in (listed, described):
            self.assertFalse(row['callable'])
            self.assertTrue(row['registry_eligible'])
            self.assertEqual(row['reason'], 'capability_package_changed')
            self.assertEqual(row['status'], 'not callable: capability_package_changed')
        self.assertEqual(lab.core.authorize_calls, [])
        self.assertEqual(lab.launched(), [])

    def test_list_truncates_to_fit_the_reply_budget_with_refusal_reasons(self):
        lab = Lab(self)
        for index in range(gateway.MAX_LISTED):
            capability = 'example.missing-' + str(index)
            lab.core.register(capability)
            lab.grant(capability)
        listed = lab.serve(gateway.LIST, {})
        self.assertTrue(listed['truncated'])
        self.assertGreater(len(listed['capabilities']), 0)
        self.assertLess(len(listed['capabilities']), gateway.MAX_LISTED)
        self.assertLessEqual(len(canonical(listed)), gateway.MAX_REPLY)
        for row in listed['capabilities']:
            self.assertEqual(row['status'], 'not callable: capability_not_installed')


class CallGateTests(unittest.TestCase):
    def assert_nothing_ran(self, lab, reason, arguments, authorized=False, provider='codex', caller=None):
        with self.assertRaisesRegex(Refused, reason):
            lab.serve(gateway.CALL, arguments, provider, caller=caller)
        self.assertEqual(lab.launched(), [], reason)
        if not authorized:
            self.assertEqual(lab.core.authorize_calls, [], reason)
        self.assertEqual(lab.core.finished, [], reason)
        self.assertEqual(lab.audit()[-1]['outcome'], 'refused')
        self.assertEqual(lab.audit()[-1]['reason'], reason)

    def test_ungranted_revoked_inactive_unhealthy_and_wrong_versions_execute_zero_operations(self):
        for provider in PROVIDERS:
            with self.subTest(provider=provider, case='ungranted'):
                self.assert_nothing_ran(Lab(self), 'capability_not_found', call(), provider=provider)
            with self.subTest(provider=provider, case='revoked'):
                lab = Lab(self)
                lab.grant(LOOKUP)
                lab.core.grants[CONVERSATION].discard(LOOKUP)
                self.assert_nothing_ran(lab, 'capability_not_found', call(), provider=provider)
            for field, value in (('lifecycle', 'disabled'), ('lifecycle', 'installed'), ('health', 'failed'),
                                 ('health', 'stale'), ('kind', 'watcher')):
                with self.subTest(provider=provider, case=field + '=' + value):
                    lab = Lab(self)
                    lab.grant(LOOKUP)
                    lab.core.leaky = True  # Even if Core's view leaked it, the gateway refuses.
                    lab.core.rows[LOOKUP][field] = value
                    self.assert_nothing_ran(lab, 'capability_not_found', call(), provider=provider)
            with self.subTest(provider=provider, case='requested version'):
                lab = Lab(self)
                lab.grant(LOOKUP)
                self.assert_nothing_ran(lab, 'capability_version_mismatch', call(version='1.2.2'), provider=provider)
            with self.subTest(provider=provider, case='installed version'):
                lab = Lab(self)
                lab.grant(LOOKUP)
                lab.core.register(LOOKUP, version='1.3.0')
                self.assert_nothing_ran(lab, 'capability_installed_version_mismatch', call(version='1.3.0'),
                                        provider=provider)
            with self.subTest(provider=provider, case='unknown operation'):
                lab = Lab(self)
                lab.grant(LOOKUP)
                self.assert_nothing_ran(lab, 'capability_operation_not_found', call(operation='delete'),
                                        provider=provider)

    def test_revocation_racing_the_call_is_refused_by_core_before_the_runner(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.core.revoke_on_authorize = True
        self.assert_nothing_ran(lab, 'capability_not_found', call(), authorized=True)
        self.assertEqual(len(lab.core.authorize_calls), 1)

    def test_installed_package_evidence_must_match_the_registered_package(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.core.packages[LOOKUP] = evidence(seed='9')
        self.assert_nothing_ran(lab, 'capability_not_found', call(), authorized=True)

    def test_forged_chat_identity_cannot_change_the_invocation_scope(self):
        for forged in ({'conversation_id': FOREIGN}, {'chat': 'chat:other'}, {'owner_id': OWNER},
                       {'grant': GRANT}, {'role': 'deep'}):
            lab = Lab(self)
            lab.grant(LOOKUP, conversation=FOREIGN)
            with self.subTest(forged=forged), self.assertRaisesRegex(Refused, 'capability_gateway_arguments'):
                gateway.request(gateway.CALL, {**call(), **forged})
            with self.subTest(forged=forged, place='operation arguments'):
                self.assert_nothing_ran(lab, 'capability_not_found',
                                        call(arguments={'sample_id': 'fixture-1', **forged}))
        # The operation schema still refuses a chat field in the arguments
        # when the capability is granted to the attested conversation.
        lab = Lab(self)
        lab.grant(LOOKUP)
        self.assert_nothing_ran(lab, 'capability_arguments_invalid',
                                call(arguments={'sample_id': 'fixture-1', 'conversation_id': FOREIGN}))
        # A successful call carries only the attested conversation to Core and the runner.
        result = lab.serve(gateway.CALL, call())
        self.assertEqual(result['result']['conversation'], CONVERSATION)
        self.assertEqual([c for c, _ in lab.core.authorize_calls], [CONVERSATION])
        self.assertEqual(lab.core.granted_calls[-1], CONVERSATION)

    def test_argument_failure_precedes_core_authorization_and_runner_launch(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        for arguments in ({}, {'sample_id': 'not-a-fixture'}, {'sample_id': 7}, {'sample_id': 'fixture-1', 'x': 1},
                          {'sample_id': 'fixture-1', 'sleep_ms': -1}, {'sample_id': 'fixture-' + '9' * 40}):
            with self.subTest(arguments=arguments):
                self.assert_nothing_ran(lab, 'capability_arguments_invalid', call(arguments=arguments))
        oversized = {'sample_id': 'x' * (gateway.MAX_ARGUMENTS + 1)}
        with self.assertRaisesRegex(Refused, 'capability_arguments_bound'):
            gateway.request(gateway.CALL, call(arguments=oversized))

    def test_pattern_must_match_the_whole_argument(self):
        schema = {'type': 'string', 'pattern': '^wa-[0-9a-f]{20}$'}
        gateway.validate_arguments(schema, 'wa-' + '0' * 20)
        for value in ('wa-' + '0' * 20 + '\n', 'x-wa-' + '0' * 20, 'wa-' + '0' * 21):
            with self.subTest(value=value), self.assertRaisesRegex(Refused, 'capability_arguments_invalid'):
                gateway.validate_arguments(schema, value)
        # An unanchored pattern is held to the whole string too.
        with self.assertRaisesRegex(Refused, 'capability_arguments_invalid'):
            gateway.validate_arguments({'type': 'string', 'pattern': 'fixture'}, 'fixture-7')
        lab = Lab(self)
        lab.grant(LOOKUP)
        self.assert_nothing_ran(lab, 'capability_arguments_invalid', call(arguments={'sample_id': 'fixture-7\n'}))

    def test_unmapped_permissions_and_missing_credentials_refuse_before_authorization(self):
        lab = Lab(self)
        lab.grant(PUBLISH)
        self.assert_nothing_ran(lab, 'capability_permission_unsupported',
                                call(PUBLISH, 'refresh', {'site': 'fixture'}))
        lab = Lab(self, runner_config={'egress': {}})
        lab.grant(PUBLISH)
        self.assert_nothing_ran(lab, 'capability_permission_unsupported',
                                call(PUBLISH, 'publish', {'site': 'fixture'}))
        lab = Lab(self)
        lab.gateway.runner.credential_socket = None
        lab.grant(PUBLISH)
        self.assert_nothing_ran(lab, 'capability_credentials_unavailable',
                                call(PUBLISH, 'publish', {'site': 'fixture'}))

    def test_changed_installed_schema_or_entry_refuses(self):
        for relative in ('schemas/lookup.json', 'bin/lookup'):
            lab = Lab(self)
            lab.grant(LOOKUP)
            path = Path(lab.entries[LOOKUP]['root']) / relative
            path.write_bytes(path.read_bytes() + b'\n')
            with self.subTest(relative=relative):
                self.assert_nothing_ran(lab, 'capability_package_changed', call())

    def test_unsupported_schema_keywords_refuse(self):
        for schema in ({'type': 'object', 'oneOf': []}, {'type': 'object', '$ref': '#/x'},
                       {'type': 'object', 'pattern': '('}, {'type': 'unknown'}):
            with self.subTest(schema=schema), self.assertRaisesRegex(Refused, 'capability_schema_unsupported'):
                gateway.check_schema(schema)


class DispatchTests(unittest.TestCase):
    def test_granted_call_runs_once_in_a_hardened_unit_and_audits_without_payload(self):
        for provider in PROVIDERS:
            lab = Lab(self)
            lab.grant(LOOKUP, PUBLISH)
            arguments = {'sample_id': 'fixture-12345'}
            result = lab.serve(gateway.CALL, call(arguments=arguments), provider)
            raw = canonical(arguments)
            self.assertEqual(result['outcome'], 'succeeded')
            self.assertTrue(result['settled'])
            self.assertEqual(result['result'], {'argument_sha256': digest(raw), 'conversation': CONVERSATION,
                                                'operation': 'lookup'})
            [argv] = lab.launched()
            invocation = result['invocation']
            self.assertIn('--unit=orkestr-cap-%s.service' % invocation, argv)
            properties = {item[len('--property='):] for item in argv if item.startswith('--property=')}
            for required in ('NoNewPrivileges=yes', 'DynamicUser=yes', 'ProtectSystem=strict', 'ProtectHome=yes',
                             'PrivateNetwork=yes', 'IPAddressDeny=any', 'CapabilityBoundingSet=',
                             'RestrictAddressFamilies=AF_INET AF_INET6'):
                self.assertIn(required, properties)
            self.assertTrue(any(p.startswith('RootDirectory=') for p in properties))
            self.assertTrue(any(p.startswith('TemporaryFileSystem=/tmp:') for p in properties))
            self.assertTrue(any(p.startswith('BindReadOnlyPaths=/proc/') and
                                p.endswith(':/areas/fixture-data:norbind') for p in properties))
            self.assertTrue(any(p.startswith('SystemCallFilter=~socket') for p in properties))
            blocked = next(p.split()[1:] for p in properties if p.startswith('SystemCallFilter=~@privileged'))
            self.assertIn('pidfd_send_signal', blocked)
            self.assertIn('kill', blocked)
            self.assertFalse([p for p in properties if p.startswith(('LoadCredential=', 'ReadWritePaths='))])
            self.assertNotIn('fixture-12345', json.dumps(argv), 'arguments travel on stdin only')
            self.assertEqual(lab.core.finished, [(invocation, 'succeeded')])
            [(conversation, authorized)] = lab.core.authorize_calls
            self.assertEqual((conversation, authorized['arguments'], authorized['timeout_ms']),
                             (CONVERSATION, raw, 5000))
            dispatching, finished = lab.audit()
            self.assertEqual((dispatching['outcome'], finished['outcome']), ('dispatching', 'succeeded'))
            for row in (dispatching, finished):
                self.assertEqual(set(row), set(gateway.Audit.FIELDS))
                self.assertEqual((row['provider'], row['conversation_id'], row['capability'], row['version'],
                                  row['operation'], row['argument_sha256'], row['invocation']),
                                 (provider, CONVERSATION, LOOKUP, VERSION, 'lookup', digest(raw), invocation))
                self.assertIsInstance(row['duration_ms'], int)
            audit_text = ''.join(p.read_text() for p in lab.audit_dir.glob('*.jsonl'))
            for private in ('fixture-12345', GRANT, SECRET_VALUE, str(lab.root)):
                self.assertNotIn(private, audit_text)
            mode = stat.S_IMODE(next(lab.audit_dir.glob('*.jsonl')).stat().st_mode)
            self.assertEqual((stat.S_IMODE(lab.audit_dir.stat().st_mode), mode), (0o700, 0o600))

    def test_credentials_use_only_pinned_invocation_files(self):
        lab = Lab(self)
        runner = lab.gateway.runner
        installed = lab.gateway.installed.get(PUBLISH, VERSION)
        plan = runner.prepare(installed, 'publish')
        invocation = '55555555-5555-4555-8555-555555555555'
        snapshot = installed.snapshot('publish', invocation, lab.audit_dir)
        deadline = int(time.time() * 1000) + 5000
        request = {'invocation': invocation, 'scope': {'conversation': CONVERSATION},
                   'deadline_at_ms': deadline}
        with patch.object(gateway.dispatch, 'provider_secret', return_value=SECRET_VALUE.encode()) as provider:
            with self.assertRaisesRegex(Refused, 'capability_credentials_unavailable'):
                runner.deliver(plan, snapshot, request, {'credentials': ['wrong-name']})
            provider.assert_not_called()
            delivery = runner.deliver(plan, snapshot, request, {'credentials': ['fixture-site-token']})
        _, metadata, _ = provider.call_args.args
        self.assertEqual((metadata['invocation'], metadata['unit'], metadata['name']),
                         (invocation, gateway.unit_name(invocation), 'fixture-site-token'))
        _, argv = runner.command(plan, snapshot, (), invocation, CONVERSATION, deadline, 5000, delivery)
        properties = [item[len('--property='):] for item in argv if item.startswith('--property=')]
        [credential] = [p for p in properties if p.startswith('LoadCredential=')]
        source = snapshot.directory / 'credential-fixture-site-token'
        self.assertEqual(credential, 'LoadCredential=fixture-site-token:' + str(source))
        self.assertEqual(stat.S_IMODE(source.stat().st_mode), 0o600)
        self.assertTrue(source.is_file())
        self.assertIn('User=61234', properties)
        self.assertIn('RestrictAddressFamilies=AF_INET AF_INET6', properties)
        self.assertNotIn(SECRET_VALUE, json.dumps(argv))
        self.assertNotIn(runner.credential_socket, json.dumps(argv))
        runner.firewall(plan.identity[0], plan.endpoints, 1)
        runner.firewall(plan.identity[0], (), 1)
        rules = lab.nft.read_text()
        self.assertIn('meta skuid 61234 ip daddr 192.0.2.17 tcp dport 443 accept', rules)
        self.assertIn('meta skuid 61234 drop', rules)
        self.assertTrue(rules.endswith('delete table inet orkestr_cap_61234\n'))

    def test_transport_retry_is_a_receipt_lookup_and_runs_once(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        first = lab.serve(gateway.CALL, call(), request_key='mcp:retry')
        second = lab.serve(gateway.CALL, call(), request_key='mcp:retry')
        self.assertEqual(second, {'kind': 'capability_receipt', 'invocation': first['invocation'],
                                  'outcome': 'succeeded', 'replayed': True})
        self.assertEqual(len(lab.launched()), 1)
        self.assertEqual(lab.audit()[-1]['outcome'], 'replayed')
        third = lab.serve(gateway.CALL, call(), request_key='mcp:next')
        self.assertNotEqual(third['invocation'], first['invocation'])
        self.assertEqual(len(lab.launched()), 2)

    def test_deadline_stops_exactly_its_own_unit(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        job = gateway.Job(lab.gateway, gateway.CALL, scope(), call(arguments={'sample_id': 'fixture-1',
                                                                              'sleep_ms': 5000}),
                          'mcp:slow', int(time.time() * 1000) + 1500)
        job.thread.start()
        job.thread.join(30)
        self.assertIsNone(job.error)
        self.assertEqual(job.value['outcome'], 'timed_out')
        unit = 'orkestr-cap-%s.service' % job.value['invocation']
        self.assertEqual([json.loads(line) for line in lab.stops.read_text().splitlines()],
                         [['stop', unit], ['show', '--property=LoadState,ActiveState,Job,ControlGroup', unit]])
        self.assertEqual(lab.core.finished, [(job.value['invocation'], 'timed_out')])

    def test_audit_failure_before_dispatch_runs_nothing_and_releases_the_receipt(self):
        lab = Lab(self)
        lab.grant(LOOKUP)

        def broken(**fields):
            raise OSError('synthetic audit failure')
        lab.gateway.audit.record = broken
        job = lab.job(gateway.CALL, call())
        self.assertEqual(job.error, 'capability_audit_unavailable')
        self.assertFalse(job.dispatched)
        self.assertEqual(lab.launched(), [])
        [(conversation, authorized)] = lab.core.authorize_calls
        self.assertEqual(lab.core.finished, [(authorized['request_id'], 'cancelled')])

    def test_unresolved_selectors_never_reach_audit(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        for arguments, reason in ((call(capability=GRANT), 'capability_not_found'),
                                  (call(version='9.8.7'), 'capability_version_mismatch'),
                                  (call(operation=GRANT), 'capability_operation_not_found')):
            with self.subTest(reason=reason), self.assertRaisesRegex(Refused, reason):
                lab.serve(gateway.CALL, arguments)
        rows = lab.audit()
        self.assertNotIn(GRANT, json.dumps(rows))
        self.assertNotIn('9.8.7', json.dumps(rows))
        self.assertTrue(all(row['operation'] is None for row in rows))

    def test_complete_payload_is_verified(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        entry = lab.entries[LOOKUP]
        helper = Path(entry['root']) / 'helper'
        helper.write_bytes(b'original synthetic helper')
        entry['files']['helper'] = {'sha256': digest(helper.read_bytes()), 'executable': False}
        lab.write_inventory()
        helper.write_bytes(b'changed synthetic helper')
        with self.assertRaisesRegex(Refused, 'capability_package_changed'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.core.authorize_calls, [])

    def test_runner_uses_snapshot_when_train_path_changes_after_verification(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        entry = Path(lab.entries[LOOKUP]['root']) / 'bin/lookup'
        authorize = lab.core.authorize

        def replace_then_authorize(conversation, request):
            replacement = entry.with_name('replacement')
            replacement.write_bytes(b'different synthetic entry')
            replacement.chmod(0o755)
            replacement.replace(entry)
            return authorize(conversation, request)

        lab.core.authorize = replace_then_authorize
        self.assertEqual(lab.serve(gateway.CALL, call())['outcome'], 'succeeded')

    def test_package_policy_must_match_accepted_lock(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        record = json.loads(lab.accepted.read_text())
        record['current']['packages'] = []
        lab.accepted.write_text(json.dumps(record))
        with self.assertRaisesRegex(Refused, 'capability_package_changed'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.core.authorize_calls, [])

    def test_qualification_checks_the_accepted_predecessor_without_changing_it(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        candidate = json.loads(lab.accepted.read_bytes())['current']
        previous = {'lock_sha256': '3' * 64, 'packages': []}
        accepted = json.dumps({'current': previous, 'previous': previous})
        lab.accepted.write_text(accepted)
        pending = lab.accepted.with_name('qualifying-releases.json')
        pending.write_text(json.dumps({'current': candidate, 'previous': candidate}))
        with self.assertRaisesRegex(Refused, 'capability_package_changed'):
            lab.serve(gateway.CALL, call())
        pending.write_text(json.dumps({'current': candidate, 'previous': previous}))
        self.assertEqual(lab.serve(gateway.CALL, call())['outcome'], 'succeeded')
        self.assertEqual(lab.accepted.read_text(), accepted)

    def test_inventory_permissions_cannot_change_independently_of_the_lock(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        inventory = json.loads(lab.inventory.read_text())
        inventory['capabilities'][LOOKUP]['permissions'].append('fs:write:fixture-data')
        lab.inventory.write_text(json.dumps(inventory))
        with self.assertRaisesRegex(Refused, 'capability_package_changed'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.core.authorize_calls, [])

    def test_runner_refuses_symlinked_area(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.area.rmdir()
        lab.area.symlink_to(lab.root, target_is_directory=True)
        with self.assertRaisesRegex(Refused, 'capability_runner_area_custody'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.launched(), [])

    def test_owner_delivery_returns_post_ids_and_core_refusals_to_ingress(self):
        committed, refused = 'owner:' + 'a' * 64, 'owner:' + 'b' * 64
        post = '44444444-4444-4444-8444-444444444444'
        sent = []

        class Peer:
            def __init__(self, *_args):
                pass

            def __enter__(self):
                return self

            def __exit__(self, *_exc):
                return False

            def settimeout(self, _seconds):
                pass

            def connect(self, _path):
                pass

            def getsockopt(self, *_args):
                return struct.pack('3i', 1, 0, 0)

            def sendall(self, raw):
                sent.append(json.loads(raw))

            def recv(self, _limit):
                return b'{"status":"accepted"}'

        lab = Lab(self, {'owner_notice_peer': {'socket': '/run/fixture-notice.sock', 'gid': 200}})
        with patch.object(gateway.socket, 'socket', Peer), \
                patch.object(gateway.dispatch, 'protected_directories'):
            lab.gateway.confirm_owner_delivery({'alert_post_ids': {committed: post}, 'alert_refused': [refused]})
        self.assertEqual(sent, [{'event_id': committed, 'post_id': post},
                                {'event_id': refused, 'status': 'rejected'}])
        self.assertEqual(gateway.owner_delivery_events([{'event_id': refused, 'text': 'x'}]), [refused])
        for malformed in ([{'event_id': 'fixture:batch', 'text': 'x'}], [{'text': 'x'}], {'event_id': refused}):
            self.assertEqual(gateway.owner_delivery_events(malformed), [])
    def test_exact_database_mount_skips_sidecars_removed_at_last_close(self):
        folder = tempfile.TemporaryDirectory(prefix='capability-evidence-')
        self.addCleanup(folder.cleanup)
        database = Path(folder.name) / 'evidence.sqlite3'
        files = {'evidence.sqlite3': str(database), 'evidence.sqlite3-wal': str(database) + '-wal',
                 'evidence.sqlite3-shm': str(database) + '-shm'}
        lab = Lab(self, {'areas': {}, 'read_only_files': {'fixture-data': files}})
        lab.grant(LOOKUP)

        def bound(request_key):
            self.assertEqual(lab.serve(gateway.CALL, call(), request_key=request_key)['outcome'], 'succeeded')
            return sorted(item.split(':')[1] for item in lab.launched()[-1]
                          if item.startswith('--property=BindReadOnlyPaths=/proc/'))

        writer = sqlite3.connect(database)
        writer.execute('PRAGMA journal_mode=WAL')
        writer.execute('CREATE TABLE receipts(id)')
        writer.commit()
        self.assertEqual(bound('mcp:open-writer'), ['/areas/fixture-data/' + name for name in sorted(files)])
        writer.close()
        self.assertEqual(sorted(path.name for path in database.parent.iterdir()), ['evidence.sqlite3'])
        self.assertEqual(bound('mcp:closed-writer'), ['/areas/fixture-data/evidence.sqlite3'])
        database.unlink()
        with self.assertRaisesRegex(Refused, 'capability_runner_area_custody'):
            lab.serve(gateway.CALL, call(), request_key='mcp:missing-database')
        self.assertEqual(len(lab.launched()), 2)
        mounts = (('area/db', ('/srv/db', False, gateway._pin_regular_file)),
                  ('area/db-wal', ('/srv/other-wal', False, gateway._pin_regular_file)),
                  ('area/notes', ('/srv/notes', False, gateway._pin_regular_file)))
        self.assertTrue(gateway._removed_sidecar('area/db-shm', '/srv/db-shm', mounts))
        self.assertFalse(gateway._removed_sidecar('area/db-wal', '/srv/other-wal', mounts))
        self.assertFalse(gateway._removed_sidecar('area/notes', '/srv/notes', mounts))

    def test_egress_enforcement_failure_prevents_launch(self):
        lab = Lab(self)
        lab.grant(PUBLISH)
        (lab.root / 'nft').write_text('#!' + sys.executable + ' -ISB\nraise SystemExit(1)\n')
        with self.assertRaisesRegex(Refused, 'capability_egress_unavailable'):
            lab.serve(gateway.CALL, call(PUBLISH, 'publish', {'site': 'fixture'}))
        self.assertEqual(lab.launched(), [])

    def test_schema_validation_has_an_independent_deadline(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        with patch.object(gateway.subprocess, 'run', side_effect=gateway.subprocess.TimeoutExpired([], 1)):
            with self.assertRaisesRegex(Refused, 'capability_schema_validation_timeout'):
                lab.serve(gateway.CALL, call())
        self.assertEqual(lab.core.authorize_calls, [])

    def test_runner_mount_map_rejects_systemd_path_syntax(self):
        for path in ('/srv/data:/other', '/srv/data/%n', '/srv/data\\test'):
            with self.subTest(path=path), self.assertRaises(Refused):
                gateway.validate_runner({'systemd_run': '/usr/bin/systemd-run',
                                         'systemctl': '/usr/bin/systemctl',
                                         'areas': {'fixture': path}})

    def test_egress_labels_require_exact_destination_and_port(self):
        with self.assertRaises(Refused):
            gateway.validate_runner({'systemd_run': '/usr/bin/systemd-run',
                                     'systemctl': '/usr/bin/systemctl',
                                     'egress': ['fixture-site']})

    def test_unconfirmed_stop_cannot_settle(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        (lab.root / 'systemctl').write_text('#!' + sys.executable + ' -ISB\nraise SystemExit(1)\n')
        job = lab.gateway.start(gateway.CALL, scope(), call(arguments={'sample_id': 'fixture-1', 'sleep_ms': 1800}),
                                'mcp:unconfirmed', int(time.time() * 1000) + 600)
        job.thread.join(10)
        self.assertEqual(job.error, 'capability_runner_unknown')
        self.assertEqual(lab.core.finished, [])

    def test_cancel_during_launch_closes_admission_before_unit_creation(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        entered, proceed = threading.Event(), threading.Event()
        launch = gateway.subprocess.Popen

        def delayed(argv, *args, **kwargs):
            if argv[0] == lab.gateway.runner.systemd_run:
                entered.set()
                if not proceed.wait(3):
                    raise AssertionError('the synthetic launcher was never released')
            return launch(argv, *args, **kwargs)

        with patch.object(gateway.subprocess, 'Popen', side_effect=delayed):
            job = lab.gateway.start(gateway.CALL, scope(), call(), 'mcp:cancel-during-start',
                                    time.time_ns() // 1000000 + 5000)
            try:
                self.assertTrue(entered.wait(2))
                job.cancel()
                self.assertFalse(job.gate.exists())
            finally:
                proceed.set()
                job.thread.join(8)
        self.assertIsNone(job.error)
        self.assertEqual(lab.launched(), [])
        self.assertEqual(lab.core.finished, [(job.value['invocation'], 'cancelled')])

    def test_stop_with_populated_cgroup_never_settles(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.gateway.runner.empty_cgroup = lambda unit: False
        job = lab.job(gateway.CALL, call())
        self.assertEqual(job.error, 'capability_runner_unknown')
        self.assertEqual(lab.core.finished, [])
        self.assertEqual(lab.audit()[-1]['outcome'], 'unknown')

    def test_concurrency_bound_refuses_without_running(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        lab.gateway.slots = threading.BoundedSemaphore(1)
        lab.gateway.slots.acquire()
        with self.assertRaisesRegex(Refused, 'capability_gateway_busy'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.launched(), [])


class CoreCallTests(unittest.TestCase):
    def claimed_call(self, core_call, run):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        snapshot = SimpleNamespace(directory=root / 'snapshot', retained=False)
        snapshot.directory.mkdir()
        capability = 'orkestr.coordinator-lanes'
        package = SimpleNamespace(
            id=capability, version=VERSION, evidence=evidence(),
            operation=lambda name: {'name': name},
            schema=lambda _: {'type': 'object', 'additionalProperties': False},
            snapshot=lambda *_: snapshot,
        )
        claim = {
            'id': '55555555-5555-4555-8555-555555555555', 'owner': OWNER,
            'conversation': CONVERSATION, 'capability': capability, 'operation': 'read',
            'arguments': {}, 'package': package.evidence,
            'deadline_ms': int(time.time() * 1000) + 60_000,
            'claim': '66666666-6666-4666-8666-666666666666',
        }
        core = SimpleNamespace(core_call=core_call)
        runner = SimpleNamespace(prepare=lambda *_: SimpleNamespace(), run=run)
        installed = SimpleNamespace(get=lambda *_: package)
        service = gateway.Gateway(core, installed, runner, gateway.Audit(root / 'audit'))
        return service, claim

    def test_claim_returning_during_shutdown_settles_as_cancelled(self):
        settlements = []
        launched = []

        def core_call(path, value, *, deadline=None):
            if path == gateway.CORE_CALL_CLAIM:
                # Close starts while the claim request is still in flight.
                service.close()
                return {'claim': claim}
            settlements.append((path, value))
            return {'settled': True}

        def run(plan, snapshot, invocation, conversation, arguments, deadline, job):
            gateway.require(not job.cancelled.is_set(), 'capability_call_cancelled')
            launched.append(invocation)
            return 'succeeded', {}

        service, claim = self.claimed_call(core_call, run)
        service.run_core_call()
        self.assertEqual(launched, [])
        self.assertEqual(settlements, [(gateway.CORE_CALL_SETTLE, {
            'id': claim['id'], 'claim': claim['claim'], 'outcome': 'cancelled', 'result': None,
        })])

    def test_slow_stop_and_settlement_retry_fit_the_gateway_shutdown_budget(self):
        running = threading.Event()
        clock = SimpleNamespace(now=0.0)
        settlements = []

        def core_call(path, value, *, deadline=None):
            if path == gateway.CORE_CALL_CLAIM:
                return {'claim': claim}
            self.assertEqual(path, gateway.CORE_CALL_SETTLE)
            self.assertEqual(value['outcome'], 'cancelled')
            clock.now += (gateway.CORE_TIMEOUT_S if deadline is None
                          else min(gateway.CORE_TIMEOUT_S, deadline - clock.now))
            settlements.append(clock.now)
            if len(settlements) == 1:
                raise Refused('capability_core_unavailable')
            return {'settled': True}

        def run(plan, snapshot, invocation, conversation, arguments, deadline, job):
            running.set()
            self.assertTrue(job.cancelled.wait(5))
            clock.now += gateway.STOP_BUDGET_S
            return 'cancelled', None

        service, claim = self.claimed_call(core_call, run)
        invocation_lifetime_s = 6
        start_ms = claim['deadline_ms'] - invocation_lifetime_s * 1000
        worker = threading.Thread(target=service.run_core_call)
        service.workers.append(worker)
        with (patch.object(gateway.time, 'monotonic', lambda: clock.now),
              patch.object(gateway.dispatch, 'millis', lambda: start_ms + int(clock.now * 1000))):
            worker.start()
            try:
                self.assertTrue(running.wait(5))
            finally:
                service.close()
        self.assertGreaterEqual(settlements[0], invocation_lifetime_s)
        self.assertLess(settlements[0], service.shutdown_deadline - gateway.SHUTDOWN_JOIN_MARGIN_S)
        self.assertEqual(len(settlements), 2)
        self.assertLess(settlements[-1], service.shutdown_deadline)

    def test_core_call_poller_starts_and_joins_with_gateway(self):
        claimed = threading.Event()
        journal_closed = threading.Event()
        claims = []

        def core_call(path, value):
            claims.append((path, value))
            claimed.set()
            return {'claim': None}

        core = SimpleNamespace(core_call=core_call)
        journal = SimpleNamespace(reconcile=lambda stopping: None, close=journal_closed.set)
        service = gateway.Gateway(core, None, None, None, journal=journal, core_calls=True)
        try:
            self.assertTrue(claimed.wait(5))
        finally:
            service.close()
        self.assertIn((gateway.CORE_CALL_CLAIM, {}), claims)
        self.assertTrue(journal_closed.is_set())
        workers = {worker.name: worker for worker in service.workers}
        self.assertFalse(workers['capability-core-calls'].is_alive())

    def test_scoped_call_rechecks_package_and_returns_large_result(self):
        capability = 'orkestr.coordinator-lanes'
        invocation = '55555555-5555-4555-8555-555555555555'
        claim_id = '66666666-6666-4666-8666-666666666666'
        result = {'file': 'ab' * 4096}
        for matches in (True, False):
            with self.subTest(package_matches=matches), tempfile.TemporaryDirectory() as temporary:
                snapshot = SimpleNamespace(directory=Path(temporary) / 'snapshot', retained=False)
                snapshot.directory.mkdir()
                package = SimpleNamespace(
                    id=capability, version=VERSION, evidence=evidence(),
                    operation=lambda name: {'name': name},
                    schema=lambda _: {'type': 'object', 'additionalProperties': False},
                    snapshot=lambda *_: snapshot,
                )
                settles = []
                started = []
                claim = {'id': invocation, 'owner': OWNER, 'conversation': CONVERSATION, 'capability': capability,
                         'operation': 'read', 'arguments': {}, 'package': evidence(seed='1' if matches else '2'),
                         'deadline_ms': int(time.time() * 1000) + 10_000, 'claim': claim_id}

                def core_call(path, value, *, deadline=None):
                    if path == gateway.CORE_CALL_CLAIM:
                        self.assertEqual(value, {})
                        return {'claim': claim}
                    self.assertEqual(path, gateway.CORE_CALL_SETTLE)
                    settles.append(value)
                    return {'settled': True}

                def run(plan, current_snapshot, call_id, conversation, arguments, *_):
                    self.assertEqual(plan.result_limit, gateway.MAX_CORE_CALL_RESULT)
                    self.assertIs(current_snapshot, snapshot)
                    self.assertEqual((call_id, conversation, arguments), (invocation, CONVERSATION, b'{}'))
                    started.append(call_id)
                    return 'succeeded', result

                runner = SimpleNamespace(prepare=lambda *_: SimpleNamespace(), run=run)
                core = SimpleNamespace(core_call=core_call)
                installed = SimpleNamespace(get=lambda *_: package)
                audit = gateway.Audit(Path(temporary) / 'audit')
                gateway.Gateway(core, installed, runner, audit).run_core_call()
                self.assertEqual(started, [invocation] if matches else [])
                self.assertEqual(settles, [{'id': invocation, 'claim': claim_id,
                                            'outcome': 'succeeded' if matches else 'failed',
                                            'result': result if matches else None}])
                if matches:
                    self.assertFalse(snapshot.directory.exists())


class CoreHttpTests(unittest.TestCase):
    """The production Core client over a peer-authenticated Unix socket."""

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix='cap-core-', dir=Path.home())
        self.addCleanup(self.temporary.cleanup)
        self.grants = Path(self.temporary.name) / 'grants'
        self.grants.mkdir(mode=0o700)
        grant = self.grants / (CONVERSATION + '.grant')
        grant.write_text(GRANT + '\n')
        grant.chmod(0o600)
        self.requests = []
        self.reply = (200, {'capabilities': [{'id': LOOKUP, 'version': VERSION, 'owner': 'thread:example-owner',
                                              'kind': 'host_tool', 'lifecycle': 'active', 'health': 'healthy',
                                              'last_run_at_ms': None, 'future_field': 'ignored'}],
                            'next_after': None})
        lab = self

        class UnixHttpServer(socketserver.UnixStreamServer):
            pass

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                lab.requests.append((self.path, dict(self.headers)))
                status, body = lab.reply
                raw = json.dumps(body).encode()
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, *args):
                pass

        path = Path(self.temporary.name) / gateway.CORE_SOCKET
        self.server = UnixHttpServer(str(path), Handler)
        path.chmod(0o600)
        self.addCleanup(self.server.server_close)
        thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(self.server.shutdown)
        self.core = gateway.CoreHttp(path, str(self.grants), os.geteuid())

    def test_registry_read_uses_only_this_conversations_grant_header(self):
        rows = self.core.granted(CONVERSATION)
        self.assertEqual([row['id'] for row in rows], [LOOKUP])
        self.assertNotIn('future_field', rows[0])
        [(path, headers)] = self.requests
        self.assertEqual(path, '/api/v2/conversations/%s/capabilities?after=0' % CONVERSATION)
        lowered = {k.lower(): v for k, v in headers.items()}
        self.assertEqual(lowered[gateway.GRANT_HEADER], GRANT)
        for refused in ('cookie', 'authorization', 'origin'):
            self.assertNotIn(refused, lowered)
        with self.assertRaisesRegex(Refused, 'capability_identity_unavailable'):
            self.core.granted(FOREIGN)
        self.assertEqual(len(self.requests), 1, 'no other conversation grant is ever read or sent')

    def test_unverified_core_peer_receives_no_request(self):
        with patch.object(gateway.struct, 'unpack', return_value=(99, os.geteuid() + 1, 0)):
            with self.assertRaisesRegex(Refused, 'capability_core_peer'):
                self.core.granted(CONVERSATION)
        self.assertEqual(self.requests, [])

    def test_grant_custody_and_core_refusals_fail_closed(self):
        grant = self.grants / (CONVERSATION + '.grant')
        grant.chmod(0o640)
        with self.assertRaisesRegex(Refused, 'capability_identity_custody'):
            self.core.granted(CONVERSATION)
        grant.chmod(0o600)
        for status in (401, 404, 409):
            self.reply = (status, {'error': 'refused'})
            with self.subTest(status=status), self.assertRaisesRegex(Refused, 'capability_core_denied'):
                self.core.granted(CONVERSATION)
        self.reply = (200, {'capabilities': [{'id': 'Bad ID'}], 'next_after': None})
        with self.assertRaisesRegex(Refused, 'capability_registry_reply'):
            self.core.granted(CONVERSATION)

    def test_without_a_core_dispatch_binding_a_call_runs_nothing(self):
        lab = Lab(self)
        lab.gateway.core = self.core
        result = lab.serve(gateway.LIST, {})
        self.assertEqual([row['id'] for row in result['capabilities']], [LOOKUP])
        described = lab.serve(gateway.DESCRIBE, {'id': LOOKUP})
        for row in (result['capabilities'][0], described):
            self.assertTrue(row['registry_eligible'])
            self.assertFalse(row['callable'])
            self.assertEqual(row['reason'], 'capability_dispatch_unavailable')
            self.assertEqual(row['status'], 'not callable: capability_dispatch_unavailable')
        with self.assertRaisesRegex(Refused, 'capability_dispatch_unavailable'):
            lab.serve(gateway.CALL, call())
        self.assertEqual(lab.launched(), [])
        self.assertEqual(lab.audit()[-1]['reason'], 'capability_dispatch_unavailable')
        self.assertNotIn(GRANT, json.dumps([result, lab.audit()]))


class HttpPeerTests(unittest.TestCase):
    def peer(self, lab, name, arguments, provider):
        server, client = socket.socketpair()
        self.addCleanup(server.close)
        self.addCleanup(client.close)
        client.settimeout(5)
        ingress = SimpleNamespace(manager=SimpleNamespace(desk=None, package=SimpleNamespace(runtime={})),
                                  gateway=lab.gateway)
        peer = Peer(ingress, server)
        peer.source = scope(provider)
        peer.authenticate = lambda: None
        body = json.dumps({'jsonrpc': '2.0', 'id': 9, 'method': 'tools/call',
                           'params': {'name': name, 'arguments': arguments}}).encode()
        client.sendall(b'POST /mcp HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: '
                       + str(len(body)).encode() + b'\r\n\r\n' + body)
        return peer, client

    def answer(self, peer, client):
        with self.assertRaises(BlockingIOError):
            peer.receive()
        peer.job.thread.join(30)
        self.assertIsNone(peer.receive())
        self.assertTrue(peer.metadata_done)
        return json.loads(client.recv(65536).split(b'\r\n\r\n', 1)[1])['result']

    def test_gateway_runs_off_the_manager_loop_and_answers_the_original_connection(self):
        for provider in PROVIDERS:
            lab = Lab(self)
            lab.grant(LOOKUP)
            peer, client = self.peer(lab, gateway.LIST, {}, provider)
            result = self.answer(peer, client)
            self.assertFalse(result['isError'])
            self.assertEqual(result['structuredContent']['capabilities'][0]['id'], LOOKUP)
            peer, client = self.peer(lab, gateway.CALL, call(), provider)
            result = self.answer(peer, client)
            self.assertFalse(result['isError'])
            self.assertEqual(result['structuredContent']['outcome'], 'succeeded')
            peer, client = self.peer(lab, gateway.CALL, call(capability=PUBLISH, operation='publish',
                                                             arguments={'site': 'x'}), provider)
            result = self.answer(peer, client)
            self.assertTrue(result['isError'])
            self.assertEqual(result['structuredContent']['state'], 'refused')
            self.assertEqual(result['structuredContent']['result']['reason'], 'capability_not_found')
            self.assertEqual(len(lab.launched()), 1)

    def test_forged_scope_argument_is_refused_before_any_job(self):
        lab = Lab(self)
        lab.grant(LOOKUP)
        peer, _ = self.peer(lab, gateway.LIST, {'conversation_id': FOREIGN}, 'codex')
        with self.assertRaisesRegex(Refused, 'capability_gateway_arguments'):
            peer.receive()
        self.assertIsNone(peer.job)
        self.assertEqual(lab.core.granted_calls, [])


class ConfigurationTests(unittest.TestCase):
    RUNTIME = {'managed_operations': True, 'agent_timer_grants': {'source': '/srv/core-grants',
                                                                  'target': '/srv/provider/grants'}}
    VALUE = {'installed': '/var/lib/orkestr/capabilities/installed.json',
             'runner': {'systemd_run': '/usr/bin/systemd-run', 'systemctl': '/usr/bin/systemctl'}}

    def test_exact_file_map_rejects_conflicting_or_unsafe_paths(self):
        runner = self.VALUE['runner']
        invalid = [
            {'read_only_files': {'evidence': {}}},
            {'read_only_files': {'state': {'db': '/srv/receipt'}}},
            {'read_only_files': {'evidence': {'../db': '/srv/receipt'}}},
            {'read_only_files': {'evidence': {'db': '/srv/receipt:%n'}}},
            {'read_only_files': {'evidence': {'db': '/srv/receipt', 'db/wal': '/srv/wal'}}},
            {'read_only_files': {'evidence': {'db': '/srv/receipt'}}, 'areas': {'evidence': '/srv'}},
        ]
        for update in invalid:
            with self.subTest(update=update), self.assertRaisesRegex(Refused, 'capability_runner_configuration'):
                gateway.validate_runner({**runner, **update})

    def test_exact_file_descriptor_refuses_symlinks_and_special_files(self):
        with tempfile.TemporaryDirectory() as root:
            folder = Path(root)
            source = folder / 'receipt'
            source.write_bytes(b'first inode')
            link = folder / 'link'
            link.symlink_to(source)
            parent_link = folder / 'parent-link'
            parent_link.symlink_to(folder)
            fifo = folder / 'fifo'
            os.mkfifo(fifo)
            for path in (link, folder, parent_link / 'receipt', fifo, folder / 'missing'):
                with self.subTest(path=path.name), self.assertRaises(OSError):
                    gateway._pin_regular_file(path)
            fd = gateway._pin_regular_file(source)
            try:
                source.unlink()
                source.write_bytes(b'replacement inode')
                self.assertEqual(Path(f'/proc/self/fd/{fd}').read_bytes(), b'first inode')
            finally:
                os.close(fd)

    def test_core_read_keeps_existing_credential_only_binding(self):
        runner = gateway.SystemdRunner({
            **self.VALUE['runner'], 'credential_socket': '/run/fixture-credentials.sock',
            'core_read_peer': {'socket': '/run/fixture-read.sock', 'uid': 100, 'gid': 100},
            'read_only_files': {'receipts': {'db': '/srv/fixture.sqlite3'}},
        })
        permissions = ['core:read:conversation', 'credential:read:granted']
        package = SimpleNamespace(id=LOOKUP, secrets=('fixture-credential',), state=None,
                                  operation=lambda *_args, **_kwargs: {'permissions': permissions})
        plan = runner.prepare(package, 'lookup')
        self.assertTrue(plan.core_read)
        self.assertEqual(plan.credentials, package.secrets)
        permissions.append('fs:read:receipts')
        with self.assertRaisesRegex(Refused, 'capability_read_runner_isolation'):
            runner.prepare(package, 'lookup')

    def test_scoped_stateful_watcher_mounts_exact_evidence_and_owner_notice(self):
        runner = gateway.SystemdRunner({
            **self.VALUE['runner'], 'identities': {LOOKUP: 'orkestr-cap-fixture'},
            'core_read_peer': {'socket': '/run/fixture-read.sock', 'uid': 100, 'gid': 100},
            'owner_notice_peer': {'socket': '/run/fixture-notice.sock', 'gid': 200},
            'read_only_files': {'receipts': {'db': '/srv/fixture.sqlite3'}},
        })
        permissions = ['core:read:conversation', 'fs:read:receipts', gateway.OWNER_NOTICE_PERMISSION]
        package = SimpleNamespace(id=LOOKUP, version='1.0.0', secrets=(),
                                  state='/var/lib/orkestr/cap/' + LOOKUP,
                                  operation=lambda *_args, **_kwargs: {'permissions': permissions})
        with patch.object(runner, 'dedicated_identity', return_value=(300, 400)):
            plan = runner.prepare(package, 'watch', watcher=True)
            self.assertTrue(plan.core_read and plan.owner_notice)
            self.assertEqual([(name, write) for name, (_, write, _) in plan.mounts],
                             [('receipts/db', False), ('state', True)])
            snapshot = SimpleNamespace(root=Path('/srv/fixture/root'), gate=Path('/srv/fixture/admission'))
            _, command = runner.command(plan, snapshot, [], FOREIGN, CONVERSATION, 1000, 100,
                {'files': {}, 'core_read': True, 'socket': '/run/fixture-read.sock', 'uid': 100, 'gid': 100,
                 'owner_notice': runner.owner_notice_peer})
            self.assertIn('--property=SupplementaryGroups=100 200', command)
            self.assertIn('--property=BindReadOnlyPaths=/run/fixture-notice.sock:' + gateway.OWNER_NOTICE_SOCKET,
                          command)
            with self.assertRaisesRegex(Refused, 'capability_permission_unsupported'):
                runner.prepare(package, 'watch')
        runner.identities.clear()
        with self.assertRaisesRegex(Refused, 'capability_runner_identity'):
            runner.prepare(package, 'watch', watcher=True)

    def test_closed_configuration(self):
        gateway.validate_configuration(self.VALUE, self.RUNTIME)
        for runtime in ({}, {'managed_operations': True}, {'agent_timer_grants': self.RUNTIME['agent_timer_grants']}):
            with self.assertRaisesRegex(Refused, 'capability_gateway_configuration'):
                gateway.validate_configuration(self.VALUE, runtime)
        for change in ({'installed': 'relative.json'}, {'installed': '/srv/../etc/x'}, {'timeout_ms': 60000},
                       {'unknown': 1}, {'runner': {'systemd_run': '/usr/bin/systemd-run'}},
                       {'runner': {**self.VALUE['runner'], 'identities': {LOOKUP: 'root'}}},
                       {'runner': {**self.VALUE['runner'], 'areas': {'data': '/srv/a b'}}},
                       {'runner': {**self.VALUE['runner'], 'shell': '/bin/sh'}}):
            with self.subTest(change=change), self.assertRaises(Refused):
                gateway.validate_configuration({**self.VALUE, **change}, self.RUNTIME)
        self.assertIsNone(gateway.configured(SimpleNamespace(runtime={})))

    def test_dispatch_configuration_requires_a_supported_code_version(self):
        value = {**self.VALUE, 'dispatch_version': 1}
        self.assertEqual(gateway.validate_configuration(value, self.RUNTIME), value)
        for version in (2, True, None, '1'):
            with self.subTest(version=version), self.assertRaisesRegex(Refused, 'capability_dispatch_unavailable'):
                gateway.validate_configuration({**self.VALUE, 'dispatch_version': version}, self.RUNTIME)

    def test_sealed_registry_must_match_every_dispatch_watcher(self):
        binding = {'id': LOOKUP, 'target': CONVERSATION}
        value = {**self.VALUE, 'dispatch_version': 1, 'watchers': [binding]}
        registry = {'lock_operations': True, 'live_runners': {
            LOOKUP: {'target': CONVERSATION, 'package_sha256': digest(b'fixture')},
        }}
        gateway.validate_dispatch_selection(value, registry)
        gateway.validate_dispatch_selection(self.VALUE, {})
        gateway.validate_dispatch_selection({}, {'lock_operations': True, 'live_runners': {}})
        for unversioned in ({}, self.VALUE):
            with self.subTest(unversioned=unversioned), self.assertRaisesRegex(
                    Refused, 'capability_dispatch_registry_mismatch'):
                gateway.validate_dispatch_selection(unversioned, registry)
        for invalid in ({}, {'lock_operations': True}, {**registry, 'lock_operations': False},
                        {**registry, 'live_runners': {LOOKUP: {'target': FOREIGN}}}):
            with self.subTest(invalid=invalid), self.assertRaisesRegex(Refused, 'capability_dispatch_registry_mismatch'):
                gateway.validate_dispatch_selection(value, invalid)


@unittest.skipUnless(os.geteuid() == 0, 'Root-owned installed inventory custody')
class RootCustodyTests(unittest.TestCase):
    def test_installed_inventory_and_package_files_require_root_custody(self):
        temporary = tempfile.TemporaryDirectory(prefix='capability-custody-', dir='/')
        self.addCleanup(temporary.cleanup)
        base = Path(temporary.name)
        base.chmod(0o755)
        lab = Lab(self)
        lab.grant(LOOKUP)
        package = base / 'packages'
        shutil.move(str(lab.root / 'packages'), str(package))
        for capability in lab.entries:
            lab.entries[capability]['root'] = str(package / capability / VERSION)
        lab.inventory = base / 'installed.json'
        lab.accepted = base / 'accepted-releases.json'
        lab.write_inventory()
        for path in (base, *base.rglob('*')):
            os.chown(path, 0, 0, follow_symlinks=False)
            path.chmod(path.stat().st_mode & 0o755)
        lab.gateway.installed = gateway.Installed(lab.inventory, accepted=lab.accepted)
        self.assertEqual(lab.serve(gateway.LIST, {})['capabilities'][0]['callable'], True)
        schema = package / LOOKUP / VERSION / 'schemas/lookup.json'
        schema.chmod(0o664)
        with self.assertRaises(Refused):
            lab.serve(gateway.DESCRIBE, {'id': LOOKUP})
        schema.chmod(0o644)
        os.chown(lab.inventory, 1, 1)
        row = lab.serve(gateway.LIST, {})['capabilities'][0]
        self.assertFalse(row['callable'])


import test_codex_service_identity as identity_tests  # noqa: E402


@unittest.skipUnless(os.geteuid() == 0, 'Root-owned split package configuration')
class PackageRuntimeTests(identity_tests.SplitPackageTests):
    """The sealed service runtime selects the gateway only on the split managed surface."""
    test_split_loader_binds_authority_paths_but_refuses_unqualified_legacy_launch = None
    test_executor_cannot_read_replace_authority_or_gain_setuid_with_nnp = None
    test_external_server_configurations_require_authority_private_custody = None

    def test_gateway_runtime_requires_managed_operations_and_core_grants(self):
        from codex_service.package import Package
        self.select_split()
        service = self.fixture.package / 'service.json'
        manifest = self.fixture.package / 'manifest.json'
        baseline = json.loads(service.read_text())

        def selected(flags):
            value = dict(baseline)
            value.update(flags)
            service.write_text(json.dumps(value))
            record = json.loads(manifest.read_text())
            record['files']['service.json'] = self.digest(service)
            manifest.write_text(json.dumps(record))
            return self.digest(manifest)
        value = ConfigurationTests.VALUE
        for flags in ({'capability_gateway': value},
                      {'managed_operations': True, 'capability_gateway': value},
                      {'managed_operations': True, 'capability_gateway': value, 'resource_namespace': {},
                       'agent_timer_grants': ConfigurationTests.RUNTIME['agent_timer_grants']},
                      {'managed_operations': True, 'capability_gateway': {**value, 'runner': {}}}):
            with self.subTest(flags=sorted(flags)), self.assertRaisesRegex(Refused, 'capability_'):
                Package(self.fixture.package, selected(flags))
        self.assertIn('codex_service/capability_gateway.py', Package(self.fixture.package, selected({})).inventory)


if __name__ == '__main__':
    unittest.main()
