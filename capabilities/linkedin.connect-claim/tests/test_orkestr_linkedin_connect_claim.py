import contextlib
from datetime import datetime, timedelta, timezone
import io
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile
import time
import unittest
from unittest import mock
from urllib.parse import unquote
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / 'orkestr-linkedin-connect-claim'
TOOL_MODULE = runpy.run_path(str(TOOL))
SCOPE = 'fixture-linkedin'
ALIAS = 'fixture'
CHAT = '00000001-1111-4111-8111-111111111111'
OTHER_CHAT = '00000002-1111-4111-8111-111111111111'
RECORD = '00000003-1111-4111-8111-111111111111'
LEAD_TYPE = '00000004-1111-4111-8111-111111111111'
PERSON_TYPE = '00000005-1111-4111-8111-111111111111'
BINDING = {
    'instance': SCOPE, 'container': 'fixture-postgres',
    'outreachWorkspaceId': SCOPE, 'linkedinAccountAlias': ALIAS,
    'dailyCap': 20, 'weeklyCap': 100,
}
PROFILE_CASES = {
    ' https://DE.LinkedIn.com/in/Fixture%2dProfile/?a=1#b ': '/in/fixture-profile',
    'www.linkedin.com/in/FIXTURE-PROFILE': '/in/fixture-profile',
    '/in/F%C3%BCxture': '/in/füxture',
    'https://linkedin.com/in/case#fragment': '/in/case',
    'https://notlinkedin.com/in/fixture': None,
    'https://linkedin.com.example.org/in/fixture': None,
    'https://linkedin.com@example.org/in/fixture': None,
    'https://linkedin.com/sales/lead/fixture': None,
    'https://linkedin.com/in/fixture%2Fother': None,
    'https://linkedin.com/in/fixture%ZZ': None,
    'https://linkedin.com/in/fixture%FF': None,
    'https://linkedin.com/in/%00': None,
    'https://linkedin.com/in/..': None,
    'https://linkedin.com/in/fixture//': None,
    '/in/': None,
    '': None,
}

DOCKER = ['/usr/bin/docker', '--host=unix:///var/run/docker.sock']
# Exercise the production entry point with only the fixed filesystem paths redirected.
TEST_ENTRY = """
from pathlib import Path
import runpy
import sys

module = runpy.run_path(sys.argv[1])
main = module['main']
main.__globals__.update(CONFIG=Path(sys.argv[2]), AUDIT_DIR=Path(sys.argv[3]))
sys.exit(main(sys.argv[4:]))
"""


class UnitTests(unittest.TestCase):
    def setUp(self):
        self.tool = TOOL_MODULE['main'].__globals__
        self.parser = self.tool['parser']()

    def request(self, *args):
        return self.tool['request_for'](self.parser.parse_args(args), CHAT, BINDING)

    def test_argument_validation(self):
        for args in (
            (), ('sta',), ('claim', '--next'), ('claim', '--run-id', 'r'),
            ('claim', '--run-id', 'r', '--next', '--record-id', RECORD),
            ('claim', '--run-id', 'r', '--record-id', RECORD, '--campaign', 'fixture'),
            ('claim', '--run-id', 'r', '--next', '--campaign', ' '),
            ('outcome', '--run-id', 'r', '--record-id', RECORD, '--outcome', 'connected'),
            ('status', '--live'), ('status', '--record-id', 'not-a-uuid'),
            ('--conversation', CHAT, 'status'), ('status', '--conversation', CHAT),
        ):
            with self.subTest(args=args), self.assertRaises(self.tool['Refused']):
                self.request(*args)
        self.assertFalse(self.request('claim', '--run-id', 'r', '--next')['live'])
        self.assertTrue(self.request('outcome', '--run-id', 'r', '--record-id', RECORD,
                                     '--outcome', 'failed', '--live')['live'])

    def test_conversation_binding_requires_environment(self):
        self.assertEqual(self.tool['load_binding'](CHAT)['dailyCap'], 20)
        with self.assertRaisesRegex(self.tool['Refused'], 'conversation_required'):
            self.tool['load_binding'](None)
        for conversation in (OTHER_CHAT, ''):
            with self.assertRaisesRegex(self.tool['Refused'], 'conversation_not_configured'):
                self.tool['load_binding'](conversation)

    def test_caps_can_only_be_lowered(self):
        args = ('claim', '--run-id', 'r', '--next')
        self.assertEqual(self.request(*args)['daily_cap'], 20)
        self.assertEqual(self.request(*args, '--daily-cap', '0')['daily_cap'], 0)
        self.assertEqual(self.request(*args, '--weekly-cap', '51')['weekly_cap'], 51)
        self.assertEqual(self.request(*args, '--daily-cap', '20')['daily_cap'], 20)
        for flag, cap in (('--daily-cap', '21'), ('--weekly-cap', '101')):
            with self.assertRaisesRegex(self.tool['Refused'], 'cap_override_exceeds_config'):
                self.request(*args, flag, cap)
        with self.assertRaisesRegex(self.tool['Refused'], 'bad_argument'):
            self.request(*args, '--daily-cap', '-1')

    def test_run_id_validation(self):
        self.assertEqual(self.request('status', '--run-id', 'rA1._:-')['run_id'], 'rA1._:-')
        self.assertEqual(self.request('status', '--run-id', 'a' * 64)['run_id'], 'a' * 64)
        for run in ('', 'a' * 65, 'bad run', 'bad\nrun', 'ü', 'r;SELECT'):
            with self.subTest(run=run), self.assertRaisesRegex(self.tool['Refused'], 'invalid_run_id'):
                self.request('status', '--run-id', run)

    def test_profile_normalisation_grammar(self):
        # Exercise the actual SQL regexes with stdlib URL decoding. The DB suite
        # below runs the same cases through the PostgreSQL implementation.
        sql = (ROOT / 'claim.sql').read_text(encoding='utf-8')
        url_pattern = re.search(r'\$profile_url\$(.*?)\$profile_url\$', sql).group(1)
        slug_pattern = re.search(r'\$profile_slug\$(.*?)\$profile_slug\$', sql).group(1)
        for url, normalised in PROFILE_CASES.items():
            with self.subTest(url=url):
                parts = re.fullmatch(url_pattern, url.strip(), re.I)
                slug = None
                if parts and parts[2] is None:
                    try:
                        slug = unquote(parts[1], errors='strict')
                    except UnicodeError:
                        pass
                actual = '/in/' + slug.lower() if (
                    slug and slug not in ('.', '..') and re.fullmatch(slug_pattern, slug)
                ) else None
                self.assertEqual(actual, normalised)

    def test_database_request_uses_stdin_and_keeps_sensitive_values_out_of_argv(self):
        payload = "'; SELECT 'fixture-marker';\n\\! echo fixture-marker"
        run_id = 'fixture-private-run'
        request = self.request('outcome', '--run-id', run_id, '--record-id', RECORD,
                               '--outcome', 'failed', '--reason', payload, '--evidence', 'é' * 2001)
        with mock.patch.object(subprocess, 'run', return_value=mock.Mock(returncode=0, stdout='{"ok":true}')) as run:
            self.tool['database_call'](BINDING, request)
        argv = run.call_args.args[0]
        header, sql = run.call_args.kwargs['input'].split('\n', 1)
        self.assertIn("decode(:'request_hex', 'hex')", sql)
        self.assertNotIn('fixture-marker', sql)
        self.assertNotIn(run_id, ' '.join(argv))
        self.assertNotIn('fixture-marker', ' '.join(argv))
        self.assertNotIn('é', ' '.join(argv))
        self.assertRegex(header, r'^\\set request_hex [0-9a-f]+$')
        sent = json.loads(bytes.fromhex(header.split()[-1]))
        self.assertEqual(sent['run_id'], run_id)
        self.assertEqual(sent['reason'], payload)
        self.assertEqual(sent['evidence'], 'é' * 2000)
        self.assertEqual(sent['record_id'], RECORD)
        self.assertFalse(run.call_args.kwargs.get('shell', False))

    def test_argparse_failure_emits_one_json_line_and_audits_without_raw_args(self):
        output = io.StringIO()
        audit = mock.mock_open()
        with (mock.patch.dict(os.environ, {self.tool['CONV_ENV']: CHAT}, clear=True),
              mock.patch.object(os, 'geteuid', return_value=0),
              mock.patch.dict(self.tool, {'open_audit': audit}), contextlib.redirect_stdout(output)):
            code = self.tool['main'](['status', '--unknown=fixture-private-value'])
        self.assertEqual(code, 2)
        self.assertEqual(json.loads(output.getvalue())['error'], 'bad_argument')
        self.assertEqual(len(output.getvalue().splitlines()), 1)
        audit_line = audit.return_value.write.call_args.args[0]
        self.assertEqual(json.loads(audit_line)['conversation'], CHAT)
        self.assertNotIn('fixture-private-value', audit_line)


class DatabaseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        def available(command):
            try:
                return subprocess.run(command, capture_output=True, timeout=10).returncode == 0
            except (OSError, subprocess.TimeoutExpired):
                return False

        info = DOCKER + ['info', '--format', '{{.ServerVersion}}']
        if os.geteuid() == 0 and available(info):
            cls.sudo = []
        elif os.geteuid() != 0 and available(['sudo', '-n', '--'] + info):
            cls.sudo = ['sudo', '-n', '--']
        else:
            raise unittest.SkipTest('disposable PostgreSQL requires root Docker or passwordless sudo Docker')
        if not available(cls.sudo + DOCKER + ['image', 'inspect', 'postgres:17']):
            raise unittest.SkipTest('disposable PostgreSQL requires a local postgres:17 image')
        # The production command itself requires root. Check that the full suite
        # can start Python via sudo as well as administer the disposable container.
        if cls.sudo and not available(cls.sudo + ['/usr/bin/python3', '-ISB', '-c', 'pass']):
            raise unittest.SkipTest('passwordless sudo Python is required to exercise the root tool')

        cls.container = 'orkestr-lcc-test-' + uuid4().hex[:12]
        cls.docker = cls.sudo + DOCKER
        subprocess.run(cls.docker + ['run', '--rm', '-d', '--pull=never', '--network=none', '--name', cls.container,
                                     '-e', 'POSTGRES_HOST_AUTH_METHOD=trust', '-e', 'POSTGRES_USER=postgres',
                                     '-e', 'POSTGRES_DB=postgres', 'postgres:17'],
                       capture_output=True, check=True, timeout=30)
        cls.addClassCleanup(subprocess.run, cls.docker + ['rm', '-f', cls.container],
                            capture_output=True, check=True, timeout=30)
        probe = cls.docker + ['exec', cls.container, 'sh', '-ec',
                              'test "$(cat /proc/1/comm)" = postgres && exec pg_isready -q -U postgres']
        for _ in range(120):
            if available(probe):
                break
            time.sleep(0.25)
        else:
            raise RuntimeError('disposable postgres:17 failed to become ready')
        cls.sql("""
            CREATE TABLE xrm_object_types (id uuid PRIMARY KEY, slug text NOT NULL);
            INSERT INTO xrm_object_types VALUES (:'lead_type', 'lead'), (:'person_type', 'person');
            CREATE TABLE xrm_records (
                id uuid PRIMARY KEY, object_type_id uuid NOT NULL REFERENCES xrm_object_types,
                display_name text,
                fields jsonb NOT NULL DEFAULT '{}', metadata jsonb NOT NULL DEFAULT '{}',
                status text NOT NULL DEFAULT 'active', deleted_at timestamptz,
                created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now()
            );
        """, lead_type=LEAD_TYPE, person_type=PERSON_TYPE)

        cls.temp = tempfile.TemporaryDirectory(prefix='orkestr-lcc-test-')
        cls.addClassCleanup(cls.temp.cleanup)
        cls.audit_dir = Path(cls.temp.name) / 'audit'
        # Root owns the log, so remove only the temporary audit directory as root.
        cls.addClassCleanup(subprocess.run, cls.sudo + ['/usr/bin/rm', '-rf', str(cls.audit_dir)],
                            capture_output=True, check=True, timeout=15)
        cls.config = Path(cls.temp.name) / 'config.json'
        binding = {**BINDING, 'container': cls.container}
        cls.config.write_text(json.dumps({
            CHAT: binding,
            OTHER_CHAT: {**binding, 'outreachWorkspaceId': 'other-workspace', 'linkedinAccountAlias': 'other-alias'},
        }), encoding='utf-8')

    @classmethod
    def sql(cls, body, **variables):
        command = cls.docker + ['exec', '-i', cls.container, 'psql', '-XqAtw', '-U', 'postgres',
                                '-v', 'ON_ERROR_STOP=1']
        for key, value in variables.items():
            command.extend(['-v', f'{key}={value}'])
        proc = subprocess.run(command, input=body, capture_output=True, text=True, timeout=20)
        if proc.returncode:
            raise AssertionError(proc.stderr)
        return proc.stdout.strip()

    def setUp(self):
        self.sql('TRUNCATE xrm_records;')

    def fixture(self, *, fields=None, days=0, deleted_at=None, updated_at=None,
                metadata=None, person=False, display_name='Fixture Display Name'):
        record_id = str(uuid4())
        values = {
            'outreachStatus': 'planned_connect', 'status': 'planned_connect', 'campaign': 'fixture-campaign',
            'outreachChannel': 'connection_request', 'approvedAction': 'connection_request',
            'outreachWorkspaceId': SCOPE, 'linkedinAccountAlias': ALIAS,
            'linkedinUrl': 'https://www.linkedin.com/in/fixture-' + record_id,
            'qualificationStatus': 'qualified', 'requiresCanApproval': False,
        }
        values.update(fields or {})
        return {
            'id': record_id, 'fields': values, 'object_type_id': PERSON_TYPE if person else LEAD_TYPE,
            'display_name': display_name, 'created_at': self.timestamp(days=days),
            'updated_at': updated_at or self.timestamp(),
            'metadata': metadata or {}, 'deleted_at': deleted_at, 'status': 'active',
        }

    def insert(self, *rows):
        self.sql("INSERT INTO xrm_records SELECT * FROM jsonb_populate_recordset(NULL::xrm_records, :'rows');",
                 rows=json.dumps(rows))
        return [row['id'] for row in rows]

    @staticmethod
    def timestamp(*, days=0, hours=0):
        return (datetime.now(timezone.utc) - timedelta(days=days, hours=hours)).isoformat()

    def snapshot(self):
        return json.loads(self.sql("SELECT coalesce(jsonb_agg(to_jsonb(xr) ORDER BY id), '[]') FROM xrm_records xr;"))

    def row(self, record):
        return json.loads(self.sql("SELECT to_jsonb(xr) FROM xrm_records xr WHERE id = :'id';", id=record))

    def argv(self, *args, conversation=CHAT, fail_audit=False):
        launcher = self.sudo + ['/usr/bin/env']
        if conversation is not None:
            launcher.extend([f'ORKESTR_HOST_EXEC_SOURCE_CONVERSATION={conversation}',
                             'ORKESTR_HOST_EXEC_OPERATION_ID=fixture-op-id'])
        else:
            launcher.extend(['-u', 'ORKESTR_HOST_EXEC_SOURCE_CONVERSATION', '-u', 'ORKESTR_HOST_EXEC_OPERATION_ID'])
        entry = TEST_ENTRY
        if fail_audit:
            entry = entry.replace('sys.exit(main(', "main.__globals__['open_audit'] = lambda: open('/dev/full', 'w')\n"
                                                     'sys.exit(main(')
        return launcher + ['/usr/bin/python3', '-ISB', '-c', entry, str(TOOL), str(self.config),
                           str(self.audit_dir), *args]

    def decode(self, code, stdout, stderr, expected):
        self.assertEqual(stderr, '')
        self.assertEqual(len(stdout.splitlines()), 1)
        result = json.loads(stdout)
        self.assertEqual(code, expected, result)
        if expected != 1:
            self.assertEqual(result['ok'], expected == 0)
        return result

    def call(self, *args, expected=0, **options):
        proc = subprocess.run(self.argv(*args, **options), capture_output=True, text=True, timeout=80)
        return self.decode(proc.returncode, proc.stdout, proc.stderr, expected)

    def claim(self, record, run='run-1', *, live=False, expected=0, extra=()):
        return self.call('claim', '--run-id', run, '--record-id', record, *extra,
                         *(['--live'] if live else []), expected=expected)

    def outcome(self, record, result, run='run-1', *, live=True, expected=0, extra=()):
        return self.call('outcome', '--run-id', run, '--record-id', record, '--outcome', result,
                         *extra, *(['--live'] if live else []), expected=expected)

    def test_dry_runs_do_not_change_any_row_and_live_claim_merges(self):
        record, = self.insert(self.fixture(fields={'status': 'manual', 'unrelated': {'example': True}},
                                          metadata={'unrelated': [1]}))
        before = self.snapshot()
        out = self.claim(record)
        self.assertTrue(out['dry_run'])
        self.assertEqual(out['would_claim']['id'], record)
        self.assertEqual(self.snapshot(), before)
        claimed = self.claim(record, live=True)
        self.assertFalse(claimed['dry_run'])
        row = self.row(record)
        fields = row['fields']
        self.assertEqual(fields['outreachStatus'], 'claimed')
        self.assertEqual(fields['status'], 'manual')
        self.assertEqual(row['status'], 'active')
        self.assertEqual(fields['unrelated'], {'example': True})
        self.assertEqual(row['metadata']['unrelated'], [1])
        self.assertEqual(row['metadata']['lastClaim']['claimRunId'], 'run-1')
        self.assertEqual(fields['claimedBy'], 'orkestr-linkedin-connect-claim:00000001')
        self.assertRegex(fields['claimedAt'], r'\.\d{3}Z$')
        self.assertNotEqual(row['updated_at'], before[0]['updated_at'])
        before_outcome = self.snapshot()
        self.assertTrue(self.outcome(record, 'failed', live=False)['dry_run'])
        self.assertEqual(self.snapshot(), before_outcome)

    def test_status_leaves_full_record_snapshot_unchanged(self):
        target, _ = self.insert(self.fixture(), self.fixture(fields={
            'outreachStatus': 'outcome_unknown', 'claimRunId': 'hold', 'claimedAt': self.timestamp(),
        }))
        before = self.snapshot()
        self.call('status')
        self.call('status', '--record-id', target, '--run-id', 'hold')
        self.assertEqual(self.snapshot(), before)

    def test_entry_point_accepts_only_broker_environment_for_conversation(self):
        self.assertEqual(self.call('status', conversation=None, expected=2)['error'], 'conversation_required')
        self.assertEqual(self.call('status', '--conversation', CHAT, expected=2)['error'], 'bad_argument')
        self.assertTrue(self.call('status')['ok'])

    def test_claim_returns_desk_form_fields_and_caps_after_claim(self):
        first, second = self.insert(
            self.fixture(fields={'fullName': 'Fixture Full Name', 'linkedinUrl': None,
                                 'nativeLinkedinUrl': 'https://DE.linkedin.com/in/Fixture%2dProfile/?a=1',
                                 'connectionRequestSentAt': self.timestamp(hours=2)}),
            self.fixture(fields={'fullName': ''}, display_name='Fixture Fallback Name'),
        )
        preview = self.claim(first)
        claim = preview['would_claim']
        self.assertEqual(claim['id'], first)
        self.assertEqual(claim['claimRunId'], 'run-1')
        self.assertEqual(claim['campaign'], 'fixture-campaign')
        self.assertEqual(claim['profile_url'], 'https://www.linkedin.com/in/fixture-profile/')
        self.assertEqual(claim['person_name'], 'Fixture Full Name')
        self.assertEqual(claim['outreachStatus'], 'claimed')
        self.assertEqual(preview['caps']['daily']['used'], 1)  # Existing send and claim count once.
        self.assertEqual(preview['caps']['weekly']['used'], 1)
        other_preview = self.claim(second)
        self.assertEqual(other_preview['would_claim']['person_name'], 'Fixture Fallback Name')
        self.assertEqual(other_preview['caps']['daily']['used'], 2)
        self.assertEqual(self.call('status')['caps']['daily']['used'], 1)
        committed = self.claim(second, live=True)
        self.assertEqual(committed['caps']['daily']['remaining'], 18)
        self.assertEqual(committed['caps']['weekly']['used'], 2)
        self.assertEqual(self.call('status')['caps']['daily']['used'], 2)

    def test_next_picks_oldest_eligible_in_campaign(self):
        _, _, _, next_record, other_campaign = self.insert(
            self.fixture(days=9, fields={'outreachStatus': 'selected'}),
            self.fixture(days=8, fields={'linkedinUrl': 'https://linkedin.com/in/duplicate'}),
            self.fixture(fields={'linkedinUrl': '/in/Duplicate', 'outreachStatus': 'connected',
                                 'sentAt': self.timestamp(days=8)}),
            self.fixture(days=4),
            self.fixture(days=6, fields={'campaign': 'other'}),
        )
        self.assertEqual(self.call('claim', '--run-id', 'r', '--next')['would_claim']['id'], other_campaign)
        result = self.call('claim', '--run-id', 'r', '--next', '--campaign', 'fixture-campaign', '--live')
        self.assertEqual(result['claimed']['id'], next_record)
        self.assertEqual(self.row(next_record)['fields']['status'], 'claimed')

    def test_open_claim_blocks_second_attempt_and_identifies_owner(self):
        first, second = self.insert(self.fixture(), self.fixture())
        self.claim(first, live=True)
        refusal = self.claim(second, run='run-2', live=True, expected=2)
        self.assertEqual(refusal['error'], 'open_claim_exists')
        self.assertEqual(refusal['open_claim'], {'id': first, 'claimRunId': 'run-1',
                                                'claimedAt': self.row(first)['fields']['claimedAt']})

    def test_concurrent_claims_commit_exactly_one(self):
        first, second = self.insert(self.fixture(), self.fixture())
        self.assert_one_concurrent_claim(('--record-id', first), ('--record-id', second))

    def test_concurrent_next_claims_commit_exactly_one(self):
        self.insert(self.fixture(days=1), self.fixture())
        self.assert_one_concurrent_claim(('--next',), ('--next',))

    def assert_one_concurrent_claim(self, *targets):
        calls = [
            subprocess.Popen(self.argv('claim', '--run-id', f'parallel-{i}', *target, '--live'),
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            for i, target in enumerate(targets)
        ]
        for process in calls:
            self.addCleanup(process.wait, 15)
            self.addCleanup(process.kill)
        responses = []
        for process in calls:
            stdout, stderr = process.communicate(timeout=80)
            responses.append(self.decode(process.returncode, stdout, stderr, process.returncode))
        self.assertEqual(sorted(process.returncode for process in calls), [0, 2])
        self.assertEqual([r['error'] for r in responses if not r['ok']], ['open_claim_exists'])
        self.assertEqual(sum(r['fields']['outreachStatus'] == 'claimed' for r in self.snapshot()), 1)

    def test_different_scopes_wait_on_the_same_database_lock(self):
        command = self.docker + ['exec', '-i', self.container, 'psql', '-XqAtw', '-U', 'postgres',
                                 '-v', 'ON_ERROR_STOP=1']
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as holder:
            holder.stdin.write("""
                BEGIN;
                SELECT 'locked' FROM pg_advisory_xact_lock(hashtextextended('orkestr-linkedin-connect-claim', 0));
            """)
            holder.stdin.flush()
            self.assertEqual(holder.stdout.readline().strip(), 'locked')
            calls = []
            try:
                for conversation in (CHAT, OTHER_CHAT):
                    calls.append(subprocess.Popen(self.argv('status', conversation=conversation),
                                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True))
                deadline = time.monotonic() + 6
                while time.monotonic() < deadline:
                    waiters = self.sql("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted;")
                    if waiters == '2' or any(call.poll() is not None for call in calls):
                        break
                    time.sleep(0.10)
                self.assertEqual(waiters, '2')
            finally:
                holder.communicate('ROLLBACK;\n', timeout=15)
                for call in calls:
                    stdout, stderr = call.communicate(timeout=15)
                    self.decode(call.returncode, stdout, stderr, 0)

    def test_unknown_hold_counts_but_allows_another_claim(self):
        first, second = self.insert(self.fixture(), self.fixture())
        self.claim(first, live=True)
        stamp = self.row(first)['fields']['claimedAt']
        self.outcome(first, 'outcome_unknown')
        self.assertEqual(self.row(first)['fields']['claimedAt'], stamp)
        status = self.call('status')
        self.assertEqual([hold['id'] for hold in status['outcome_unknown_holds']], [first])
        self.assertEqual(status['open_claims'], [])
        self.assertEqual(status['caps']['daily']['used'], 1)
        self.assertEqual(self.claim(second, extra=('--daily-cap', '1'), expected=2)['error'], 'daily_cap_reached')
        self.assertEqual(self.claim(first, expected=2)['error'], 'not_planned_connect')
        self.assertEqual(self.claim(second, live=True)['claimed']['id'], second)

    def test_rolling_daily_cap_counts_unscoped_legacy_rows(self):
        contact = {'outreachStatus': 'invited_connect', 'outreachWorkspaceId': None, 'linkedinAccountAlias': None}
        target, *_ = self.insert(self.fixture(),
            *(self.fixture(fields={**contact, 'sentAt': self.timestamp(hours=23)}) for _ in range(20)),
            self.fixture(fields={**contact, 'sentAt': self.timestamp(hours=25)}),
            self.fixture(fields={**contact, 'sentAt': self.timestamp(days=8)}))
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['daily']['remaining']), (20, 0))
        self.assertEqual(caps['weekly']['used'], 21)
        self.assertEqual(self.claim(target, expected=2)['error'], 'daily_cap_reached')

    def test_rolling_weekly_cap_uses_connection_timestamp_across_scopes(self):
        contact = {'outreachStatus': 'connected', 'outreachChannel': 'other',
                   'approvedAction': 'other', 'outreachWorkspaceId': 'other'}
        target, *_ = self.insert(self.fixture(),
            *(self.fixture(fields={**contact, 'connectionRequestSentAt': self.timestamp(days=6)})
              for _ in range(100)),
            self.fixture(fields={**contact, 'connectionRequestSentAt': self.timestamp(days=8)}))
        caps = self.call('status')['caps']
        self.assertEqual((caps['weekly']['used'], caps['weekly']['remaining']), (100, 0))
        self.assertEqual(caps['daily']['used'], 0)
        self.assertEqual(self.claim(target, expected=2)['error'], 'weekly_cap_reached')

    def test_bad_timestamps_count_in_both_windows_without_crashing(self):
        self.insert(
            self.fixture(fields={'outreachStatus': 'outcome_unknown', 'claimedAt': 'invalid'}),
            self.fixture(fields={'outreachStatus': 'messaged', 'sentAt': '2026-99-99T12:00:00Z'}),
            self.fixture(fields={'outreachStatus': 'replied', 'sentAt': 'invalid',
                                 'connectionRequestSentAt': self.timestamp(days=9)},
                         updated_at=self.timestamp(days=8)),
            self.fixture(fields={'outreachStatus': 'connected', 'sentAt': self.timestamp(days=9),
                                 'connectionRequestSentAt': self.timestamp(hours=2)}),
        )
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (3, 3))

    def test_send_and_claim_fallbacks_use_updated_at_and_skip_missing_sends(self):
        self.insert(
            self.fixture(fields={'outreachStatus': 'connected'}),
            self.fixture(fields={'outreachStatus': 'invited_connect', 'sentAt': '',
                                 'connectionRequestSentAt': ''}),
            self.fixture(fields={'outreachStatus': 'paused', 'connectionRequestSentAt': 'invalid'},
                         updated_at=self.timestamp(hours=2)),
            self.fixture(fields={'outreachStatus': 'withdrawn_connect', 'sentAt': 'invalid'},
                         updated_at=self.timestamp(days=3)),
            self.fixture(fields={'outreachStatus': 'claimed', 'claimedAt': 'invalid'},
                         updated_at=self.timestamp(days=9)),
            self.fixture(fields={'outreachStatus': 'outcome_unknown'}, updated_at=self.timestamp(days=2)),
            self.fixture(fields={'outreachStatus': 'connected', 'sentAt': 'invalid'},
                         updated_at=self.timestamp(days=8)),
        )
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (1, 3))

    def test_future_timestamps_count_against_both_caps(self):
        target, *_ = self.insert(self.fixture(), *(self.fixture(fields={
            'outreachStatus': 'invited_connect', 'sentAt': self.timestamp(hours=-1),
        }) for _ in range(20)))
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (20, 20))
        self.assertEqual(self.claim(target, expected=2)['error'], 'daily_cap_reached')

    def test_exact_window_starts_are_inclusive(self):
        as_of = datetime.now(timezone.utc)
        daily = as_of - timedelta(hours=24)
        weekly = as_of - timedelta(hours=168)
        self.insert(*(self.fixture(fields={'outreachStatus': 'connected',
                                           'sentAt': stamp.isoformat()}) for stamp in (
            daily, daily - timedelta(microseconds=1), weekly, weekly - timedelta(microseconds=1),
        )))
        sql = (ROOT / 'claim.sql').read_text(encoding='utf-8')
        functions = sql.split('CREATE FUNCTION pg_temp.duplicate_contact', 1)[0]
        caps = json.loads(self.sql(functions + """
            SELECT pg_temp.caps('{"daily_cap":20,"weekly_cap":100}'::jsonb, :'as_of'::timestamptz);
            ROLLBACK;
        """, as_of=as_of.isoformat()))
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (1, 3))

    def test_post_send_states_count_against_caps_once_per_lead(self):
        states = ('paused', 'reply_received', 'meeting_booked', 'withdrawn_connect', 'not_interested')
        target, *_ = self.insert(self.fixture(), *(self.fixture(fields={
            'outreachStatus': state, 'sentAt': self.timestamp(hours=1),
            'connectionRequestSentAt': self.timestamp(hours=2) if i % 2 else None,
        }) for i, state in enumerate(states * 4)))
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (20, 20))
        self.assertEqual(self.claim(target, expected=2)['error'], 'daily_cap_reached')

    def test_changed_channel_and_inmail_send_count_against_caps(self):
        lead = {
            'outreachStatus': 'messaged',
            'outreachChannel': 'native_linkedin',
            'approvedAction': 'native_linkedin',
        }
        target, *_ = self.insert(self.fixture(), *(self.fixture(fields={
            **lead, 'connectionRequestSentAt': self.timestamp(hours=2), 'sentAt': self.timestamp(hours=1),
        }) for _ in range(19)), self.fixture(fields={
            'outreachStatus': 'sent_inmail', 'outreachChannel': 'inmail', 'approvedAction': 'inmail',
            'sentAt': self.timestamp(hours=1),
        }))
        self.assertEqual(self.call('status')['caps']['daily']['used'], 20)
        self.assertEqual(self.claim(target, expected=2)['error'], 'daily_cap_reached')

    def test_caps_skip_deleted_and_precontact_generic_sends(self):
        states = ('planned_connect', 'selected', 'review_required', 'duplicate', 'excluded', 'research_only_held')
        sent = self.timestamp(hours=1)
        self.insert(*(self.fixture(fields={'outreachStatus': state, 'sentAt': sent}) for state in states),
                    self.fixture(fields={'outreachStatus': 'selected', 'connectionRequestSentAt': sent}),
                    self.fixture(fields={'outreachStatus': None, 'sentAt': sent}),
                    self.fixture(fields={'outreachStatus': 'claimed', 'claimedAt': sent}, deleted_at=sent),
                    self.fixture(fields={'outreachStatus': 'connected', 'sentAt': sent}, deleted_at=sent))
        caps = self.call('status')['caps']
        self.assertEqual((caps['daily']['used'], caps['weekly']['used']), (2, 2))

    def test_cli_cap_override_refused_if_raised(self):
        record, = self.insert(self.fixture())
        self.assertEqual(self.claim(record, extra=('--weekly-cap', '101'), expected=2)['error'],
                         'cap_override_exceeds_config')
        self.assertEqual(self.claim(record, extra=('--daily-cap', '0'), expected=2)['error'], 'daily_cap_reached')

    def test_candidate_refusals_and_status_lists_all_reasons(self):
        wrong_scope, unscoped, unqualified, missing_approval, selected, deleted, person, multiple = self.insert(
            self.fixture(fields={'linkedinAccountAlias': 'other'}),
            self.fixture(fields={'outreachWorkspaceId': None, 'linkedinAccountAlias': None}),
            self.fixture(fields={'qualificationStatus': 'review'}),
            self.fixture(fields={'requiresCanApproval': True, 'approvedAt': '  \t'}),
            self.fixture(fields={'outreachStatus': 'selected'}),
            self.fixture(deleted_at=self.timestamp()),
            self.fixture(person=True),
            self.fixture(fields={'outreachStatus': 'selected', 'outreachChannel': 'message',
                                 'approvedAction': 'none', 'linkedinUrl': '/sales/lead/fixture',
                                 'qualificationStatus': 'review', 'requiresCanApproval': True}),
        )
        for record, error in (
            (wrong_scope, 'wrong_scope'), (unscoped, 'wrong_scope'), (unqualified, 'not_qualified'),
            (missing_approval, 'approval_missing'), (selected, 'not_planned_connect'),
            (deleted, 'record_deleted'), (person, 'not_lead'), (RECORD, 'record_not_found'),
        ):
            with self.subTest(error=error):
                self.assertEqual(self.claim(record, expected=2)['error'], error)
        status = self.call('status', '--record-id', multiple)
        self.assertFalse(status['record']['eligible'])
        self.assertEqual(set(status['record']['reasons']), {'not_planned_connect', 'wrong_channel',
                         'wrong_approved_action', 'invalid_linkedin_url', 'not_qualified', 'approval_missing'})
        self.assertEqual(status['eligible_planned_connect'], 0)

    def test_foreign_target_reports_only_wrong_scope_even_when_globally_blocked(self):
        target, *_ = self.insert(
            self.fixture(fields={'linkedinAccountAlias': 'other', 'outreachStatus': 'paused', 'linkedinUrl': ''},
                         deleted_at=self.timestamp()),
            self.fixture(fields={'outreachStatus': 'claimed', 'claimedAt': self.timestamp()}),
            *(self.fixture(fields={'outreachStatus': 'connected', 'sentAt': self.timestamp(hours=1)})
              for _ in range(20)),
        )
        refusal = self.claim(target, expected=2)
        self.assertEqual(refusal['error'], 'wrong_scope')
        self.assertEqual(refusal['reasons'], ['wrong_scope'])
        self.assertNotIn('open_claim', refusal)
        verdict = self.call('status', '--record-id', target)['record']
        self.assertEqual(verdict, {'eligible': False, 'id': target, 'reasons': ['wrong_scope']})

    def test_only_false_or_null_or_missing_waives_approval(self):
        exempt = (False, 'false', None)
        requires = (True, 'true', 'False', 'FALSE', '', 'optional', 0, [])
        missing = self.fixture()
        del missing['fields']['requiresCanApproval']
        self.insert(missing)
        self.assertEqual(self.claim(missing['id'])['would_claim']['id'], missing['id'])
        for value in (*exempt, *requires):
            with self.subTest(value=value):
                record, approved = self.insert(
                    self.fixture(fields={'requiresCanApproval': value}),
                    self.fixture(fields={'requiresCanApproval': value, 'approvedAt': self.timestamp()}),
                )
                if value is False or value == 'false' or value is None:
                    self.assertTrue(self.claim(record)['ok'])
                else:
                    self.assertEqual(self.claim(record, expected=2)['error'], 'approval_missing')
                self.assertTrue(self.claim(approved)['ok'])

    def test_duplicate_profile_in_another_scope_blocks_next_and_explicit(self):
        target, _ = self.insert(self.fixture(fields={'linkedinUrl': 'https://uk.linkedin.com/in/Example%2dOne/?trk=2'}),
            self.fixture(fields={'linkedinUrl': 'linkedin.com/in/example-one', 'outreachWorkspaceId': 'other',
                                 'outreachStatus': 'already_pending_connect', 'sentAt': self.timestamp(days=9)}))
        self.assertEqual(self.claim(target, expected=2)['error'], 'duplicate_contact')
        self.assertEqual(self.call('claim', '--run-id', 'r', '--next', expected=2)['error'], 'duplicate_contact')

    def test_duplicate_profile_blocks_for_do_not_contact_and_other_nonexempt_states(self):
        url = 'https://www.linkedin.com/in/same-fixture'
        for state in ('do_not_contact', 'excluded', 'planned_connect', 'failed', None):
            with self.subTest(state=state):
                target, _ = self.insert(self.fixture(fields={'linkedinUrl': url}), self.fixture(fields={
                    'linkedinUrl': url, 'outreachStatus': state, 'linkedinAccountAlias': 'other',
                }))
                self.assertEqual(self.claim(target, expected=2)['error'], 'duplicate_contact')
                self.sql('TRUNCATE xrm_records;')

    def test_duplicate_profile_matches_every_profile_field_and_other_lead_subpaths(self):
        url = 'https://www.linkedin.com/in/same-fixture'
        paths = {
            'linkedinUrl': url + '/de',
            'nativeLinkedinUrl': url + '/details/experience/',
            'profileUrl': url,
            'publicProfileUrl': url,
            'sourceUrl': url + '/details/',
        }
        for key, value in paths.items():
            with self.subTest(key=key):
                target, _ = self.insert(self.fixture(fields={'linkedinUrl': url}), self.fixture(fields={
                    'linkedinUrl': 'https://www.linkedin.com/sales/lead/fixture',
                    key: value, 'outreachStatus': 'invited_connect', 'sentAt': self.timestamp(days=9),
                }))
                self.assertEqual(self.claim(target, expected=2)['error'], 'duplicate_contact')
                self.sql('TRUNCATE xrm_records;')

    def test_duplicate_check_ignores_deleted_exempt_and_sales_navigator_only_leads(self):
        url = 'https://www.linkedin.com/in/same-fixture'
        sales_url = 'https://www.linkedin.com/sales/lead/fixture'
        exempt = ('selected', 'review_required', 'duplicate', 'research_only', 'research_only_held')
        target, sales, *_ = self.insert(
            self.fixture(fields={'linkedinUrl': url, 'publicProfileUrl': url + '/'}),
            self.fixture(fields={'linkedinUrl': sales_url, 'nativeLinkedinUrl': sales_url}),
            self.fixture(fields={'linkedinUrl': url, 'outreachStatus': 'connected'}, deleted_at=self.timestamp()),
            *(self.fixture(fields={'linkedinUrl': url, 'outreachStatus': state}) for state in exempt),
        )
        self.assertTrue(self.claim(target)['ok'])
        self.assertEqual(self.claim(sales, expected=2)['error'], 'invalid_linkedin_url')

    def test_conflicting_target_profile_fields_refuse_the_claim(self):
        target, = self.insert(self.fixture(fields={
            'linkedinUrl': 'https://www.linkedin.com/in/fixture-one/',
            'sourceUrl': 'https://www.linkedin.com/in/fixture-two/',
        }))
        self.assertEqual(self.claim(target, expected=2)['error'], 'profile_url_conflict')
        self.assertEqual(self.call('status', '--record-id', target)['record']['reasons'], ['profile_url_conflict'])
        self.assertEqual(self.call('claim', '--next', '--run-id', 'r', expected=2)['error'], 'no_eligible_lead')

    def test_sql_normalises_profiles_and_rejects_malformed_urls(self):
        sql = (ROOT / 'claim.sql').read_text(encoding='utf-8')
        # Load the real function in an isolated session on the disposable database.
        function = sql.split('CREATE TEMP VIEW leads', 1)[1]
        function = 'CREATE FUNCTION pg_temp.profile_path' + function.split(
            'CREATE FUNCTION pg_temp.profile_path', 1)[1].split('CREATE FUNCTION pg_temp.safe_timestamp', 1)[0]
        normalised = self.sql(function + """
            SELECT jsonb_agg(pg_temp.profile_path(url) ORDER BY position)
            FROM jsonb_array_elements_text(:'urls'::jsonb) WITH ORDINALITY AS examples(url, position);
        """, urls=json.dumps(list(PROFILE_CASES)))
        self.assertEqual(json.loads(normalised), list(PROFILE_CASES.values()))

    def test_outcome_requires_matching_run_and_new_pending_verification(self):
        record, = self.insert(self.fixture())
        self.claim(record, live=True)
        self.assertEqual(self.outcome(record, 'failed', run='other', expected=2)['error'], 'run_mismatch')
        self.assertEqual(self.outcome(record, 'invited_connect', expected=2)['error'], 'pending_not_verified')
        self.assertEqual(self.row(record)['fields']['outreachStatus'], 'claimed')

    def test_claimed_to_invited_records_time_of_verified_outcome(self):
        record, = self.insert(self.fixture())
        self.claim(record, live=True)
        earlier = self.timestamp(hours=1)
        self.sql("UPDATE xrm_records SET fields = fields || jsonb_build_object('claimedAt', :'stamp'::text);",
                 stamp=earlier)
        result = self.outcome(record, 'invited_connect', extra=('--pending-verified',))
        self.assertFalse(result['idempotent'])
        fields = self.row(record)['fields']
        self.assertEqual(fields['outreachStatus'], 'invited_connect')
        self.assertEqual(fields['sentAt'], fields['outcomeAt'])
        self.assertEqual(fields['connectionRequestSentAt'], fields['sentAt'])
        self.assertGreater(fields['sentAt'], earlier)

    def test_deleted_claim_blocks_until_matching_scoped_outcome_and_hold_can_reconcile(self):
        first, second = self.insert(self.fixture(), self.fixture())
        self.claim(first, live=True)
        self.sql("UPDATE xrm_records SET deleted_at = now() WHERE id = :'id';", id=first)
        self.assertEqual(self.claim(second, run='run-2', expected=2)['error'], 'open_claim_exists')
        self.assertEqual(self.outcome(first, 'failed', run='other', expected=2)['error'], 'run_mismatch')
        self.assertEqual(self.call('outcome', '--run-id', 'run-1', '--record-id', first, '--outcome', 'failed',
                                   '--live', conversation=OTHER_CHAT, expected=2)['error'], 'wrong_scope')
        self.outcome(first, 'outcome_unknown')
        self.assertEqual(self.call('status')['open_claims'], [])
        self.outcome(first, 'failed')
        row = self.row(first)
        self.assertIsNotNone(row['deleted_at'])
        self.assertEqual(row['fields']['outreachStatus'], 'failed')
        self.assertTrue(self.claim(second, live=True, run='run-2')['ok'])

    def test_tool_claim_still_blocks_after_scope_fields_are_edited(self):
        first, second, _ = self.insert(self.fixture(), self.fixture(), self.fixture(fields={
            'outreachStatus': 'claimed', 'linkedinAccountAlias': 'other', 'claimedBy': 'other-tool',
        }))
        self.claim(first, live=True)
        self.sql("UPDATE xrm_records SET fields = fields - 'outreachWorkspaceId' - 'linkedinAccountAlias' "
                 "WHERE id = :'id';", id=first)
        refusal = self.claim(second, run='run-2', live=True, expected=2)
        self.assertEqual(refusal['error'], 'open_claim_exists')
        self.assertEqual(refusal['open_claim']['id'], first)
        self.assertEqual([claim['id'] for claim in self.call('status')['open_claims']], [first])

    def test_reconciles_unknown_to_invited_and_repeat_is_idempotent(self):
        record, = self.insert(self.fixture(metadata={'outcomeHistory': [{'old': i} for i in range(22)]}))
        self.claim(record, live=True)
        self.outcome(record, 'outcome_unknown')
        earlier = self.timestamp(days=2)
        self.sql("UPDATE xrm_records SET fields = fields || jsonb_build_object('claimedAt', :'stamp'::text);",
                 stamp=earlier)
        detail = "Fixture's observed\nstate with \\ control"
        result = self.outcome(record, 'invited_connect', extra=('--pending-verified', '--reason', detail,
                                                              '--evidence', 'é' * 2001))
        self.assertFalse(result['idempotent'])
        row = self.row(record)
        fields = row['fields']
        self.assertEqual(fields['status'], 'invited_connect')
        self.assertEqual(fields['sentAt'], fields['connectionRequestSentAt'])
        self.assertEqual(fields['sentAt'], earlier)
        self.assertGreater(fields['outcomeAt'], fields['sentAt'])
        self.assertEqual(fields['outcomeReason'], detail)
        self.assertEqual(fields['outcomeEvidence'], 'é' * 2000)
        history = row['metadata']['outcomeHistory']
        self.assertEqual(len(history), 20)
        self.assertEqual(history[0], {'old': 4})
        self.assertEqual([h['outcome'] for h in history[-2:]], ['outcome_unknown', 'invited_connect'])
        self.assertTrue(self.outcome(record, 'invited_connect')['idempotent'])
        self.assertEqual(self.row(record), row)
        self.assertEqual(self.outcome(record, 'failed', expected=2)['error'], 'transition_refused')

    def test_reconciles_unknown_to_failed_and_failed_is_not_claimable(self):
        record, = self.insert(self.fixture())
        self.claim(record, live=True)
        self.outcome(record, 'outcome_unknown')
        self.outcome(record, 'failed')
        fields = self.row(record)['fields']
        self.assertEqual(fields['status'], 'failed')
        self.assertEqual(fields['failedAt'], fields['outcomeAt'])
        self.assertNotIn('sentAt', fields)
        self.assertEqual(self.claim(record, expected=2)['error'], 'not_planned_connect')

    def test_status_run_filter_returns_all_scoped_states(self):
        first, second, _ = self.insert(
            self.fixture(fields={'outreachStatus': 'failed', 'claimRunId': 'r'}),
            self.fixture(fields={'outreachStatus': 'claimed', 'claimRunId': 'r', 'claimedAt': self.timestamp()}),
            self.fixture(fields={'outreachStatus': 'claimed', 'claimRunId': 'r', 'linkedinAccountAlias': None}),
        )
        status = self.call('status', '--run-id', 'r', '--record-id', first)
        self.assertEqual({r['id']: r['outreachStatus'] for r in status['run_records']},
                         {first: 'failed', second: 'claimed'})
        self.assertIn('open_claim_exists', status['record']['reasons'])
        self.assertEqual([r['id'] for r in status['open_claims']], [second])

    def test_audit_has_broker_ids_and_excludes_campaign_personal_data_and_evidence(self):
        record, = self.insert(self.fixture())
        self.call('claim', '--run-id', 'audit-fixture', '--next', '--live')
        self.call('outcome', '--run-id', 'audit-fixture', '--record-id', record, '--outcome', 'failed',
                  '--evidence', 'fixture-private-evidence', '--live')
        audit_path = self.audit_dir / 'calls.jsonl'
        audit = subprocess.run(self.sudo + ['/usr/bin/cat', str(audit_path)], capture_output=True,
                               text=True, check=True).stdout
        modes = subprocess.run(self.sudo + ['/usr/bin/stat', '-c', '%u %a', str(self.audit_dir), str(audit_path)],
                               capture_output=True, text=True, check=True).stdout.splitlines()
        self.assertEqual(modes, ['0 700', '0 600'])
        logs = [json.loads(line) for line in audit.splitlines()]
        self.assertEqual([log['op'] for log in logs[-2:]], ['claim', 'outcome'])
        for log in logs[-2:]:
            self.assertEqual(log['record_id'], record)
            self.assertEqual(log['run_id'], 'audit-fixture')
            self.assertEqual(log['operation'], 'fixture-op-id')
            self.assertEqual(log['conversation'], CHAT)
            self.assertEqual(log['result'], 'ok')
            self.assertTrue(log['live'])
        for value in ('fixture-private-evidence', 'fixture-campaign', 'linkedin.com/in/'):
            self.assertNotIn(value, audit)

    def test_audit_write_failure_preserves_committed_claim_and_outcome(self):
        record, = self.insert(self.fixture())
        result = self.call('claim', '--run-id', 'r', '--record-id', record, '--live', fail_audit=True, expected=1)
        self.assertTrue(result['ok'])
        self.assertEqual(result['warning'], 'audit_write_failed')
        self.assertEqual(result['claimed']['id'], record)
        self.assertEqual(result['claimed']['outreachStatus'], 'claimed')
        self.assertEqual(self.row(record)['fields']['outreachStatus'], 'claimed')
        result = self.call('outcome', '--run-id', 'r', '--record-id', record, '--outcome', 'failed', '--live',
                           fail_audit=True, expected=1)
        self.assertTrue(result['ok'])
        self.assertEqual(result['warning'], 'audit_write_failed')
        self.assertEqual(result['id'], record)
        self.assertEqual(result['outcome'], 'failed')
        self.assertEqual(self.row(record)['fields']['outreachStatus'], 'failed')


if __name__ == '__main__':
    unittest.main()
