"""Network-free checks with isolated auth, journal, notify and state fixtures."""
import base64
from contextlib import redirect_stdout, redirect_stderr
import datetime
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch
from uuid import uuid4

HERE = Path(__file__).resolve().parent
loader = importlib.machinery.SourceFileLoader('watch', str(HERE / 'orkestr-codex-login-watch'))
watch = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
loader.exec_module(watch)
NOW = 1_800_000_000
US = 1_000_000


def fake_jwt(expiry):
    def segment(value):
        return base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip('=')

    return '.'.join((segment({'alg': 'fixture'}), segment({'exp': expiry}), 'fixture'))


class Watch(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(dir=HERE)
        self.addCleanup(scratch.cleanup)
        self.auth = Path(scratch.name) / 'auth.json'
        self.state = Path(scratch.name) / 'state.json'
        self.marker = uuid4().hex
        self.journal = []
        self.commands = []
        self.notifications = []
        self.failure = None
        self.write_auth()

    def write_auth(self, expiry=NOW + 7200, refresh=NOW - 60, mtime=NOW - 600):
        self.token = fake_jwt(expiry)
        self.auth.write_text(json.dumps({
            'tokens': {'access_token': self.token, 'account_id': self.marker},
            'last_refresh': datetime.datetime.fromtimestamp(refresh, datetime.timezone.utc).isoformat(),
        }), encoding='utf-8')
        os.utime(self.auth, (mtime, mtime))

    def event(self, seconds, msg, pid='1', unit='orkestr-v2-pilot.service', ident='start-service'):
        index = len(self.journal)
        entry = {'MESSAGE': msg, '_PID': pid, '_BOOT_ID': 'fixture-boot',
                 '__REALTIME_TIMESTAMP': str(int((NOW + seconds) * US)), '__CURSOR': f'fixture-cursor-{index}'}
        self.journal.append((unit, ident, entry))
        return entry['__CURSOR']

    def revoke(self, seconds=-30, ident='orkestr-codex-app-server'):
        return self.event(seconds, list(b'\x1b[31mERROR codex_login::auth::manager: refresh token was revoked'),
                          unit='orkestr-ui-codex.service', ident=ident)

    def window(self, seconds, conversation='a', phase='account', outcome='protocol',
               pid='1', readiness_pid=None, gap=1):
        self.event(seconds - gap, f'owned_readiness phase={phase} role=Deep outcome={outcome}',
                   pid=readiness_pid or pid)
        self.event(seconds, f'ALERT orkestr-v2-server window_open_failed conversation=fixture-{conversation} '
                            f'window=fixture-window generation=1 cause=setup_incomplete detail={self.marker}',
                   pid=pid)

    def runner(self, command, **kwargs):
        self.commands.append(command)
        if command[0] == '/usr/bin/systemd-run':
            if self.failure == 'notify':
                raise subprocess.CalledProcessError(1, command, stderr=self.marker)
            self.notifications.append(command[command.index(watch.NOTIFY) + 1:])
            return subprocess.CompletedProcess(command, 0)
        self.assertEqual(command[0], '/usr/bin/journalctl')
        if self.failure == 'journal':
            return subprocess.CompletedProcess(command, 1, '', self.marker)
        rows = []
        for unit, ident, entry in self.journal:
            if any(arg.startswith('_SYSTEMD_UNIT=') for arg in command) and f'_SYSTEMD_UNIT={unit}' not in command:
                continue
            if f'SYSLOG_IDENTIFIER={ident}' in command:
                rows.append(entry)
        rows.sort(key=lambda row: int(row['__REALTIME_TIMESTAMP']))
        for arg in command:
            if arg.startswith('--since=@'):
                start = round(float(arg.split('@')[1]) * US)
                rows = [row for row in rows if int(row['__REALTIME_TIMESTAMP']) >= start]
            if arg.startswith('--after-cursor='):
                cursor = arg.split('=', 1)[1]
                offset = next(i for i, row in enumerate(rows) if row['__CURSOR'] == cursor)
                rows = rows[offset + 1:]
        # A grep can be empty even after scanning entries. journalctl still supplies the scan cursor.
        cursor = rows[-1]['__CURSOR'] if rows and '--show-cursor' in command else None
        grep = next(arg.split('=', 1)[1] for arg in command if arg.startswith('--grep='))
        def matches(row):
            msg = row['MESSAGE']
            if isinstance(msg, list):
                msg = bytes(msg).decode()
            return re.search(grep, msg)

        rows = [row for row in rows if matches(row)]
        lines = [json.dumps(row) for row in rows]
        if cursor:
            lines.append('-- cursor: ' + cursor)
        return subprocess.CompletedProcess(command, 0 if rows else 1, '\n'.join(lines), '')

    def check(self, mode='run', now=NOW):
        with redirect_stdout(io.StringIO()) as output:
            watch.check(self.auth, self.state, mode, now * US, self.runner)
        return output.getvalue().strip()

    def alert(self):
        self.assertEqual(len(self.notifications), 1)
        args = dict(zip(self.notifications[0][::2], self.notifications[0][1::2]))
        self.assertEqual(args['--key'], 'codex-login-dead')
        self.assertEqual(args['--severity'], 'crit')
        return args

    def test_expired_token_alone(self):
        self.write_auth(expiry=NOW - 1800)
        self.assertEqual(self.check(), 'dead token_expired expiry_hours=-0.50')
        self.assertIn('token_expired expiry_hours=-0.50', self.alert()['--evidence'])

    def test_missing_token_alone(self):
        self.auth.unlink()
        self.assertEqual(self.check(), 'dead token_missing')
        self.assertIn('token_missing', self.alert()['--evidence'])

    def test_invalid_token_alone(self):
        self.auth.write_text(json.dumps({'tokens': {'access_token': 'fixture.invalid.fixture'}}))
        self.assertEqual(self.check(), 'dead token_invalid')
        self.assertIn('token_invalid', self.alert()['--evidence'])

    def test_expiring_stale_refresh_alone(self):
        self.write_auth(expiry=NOW + 900, refresh=NOW - 1801)
        self.assertEqual(self.check(), 'dead warn:stale_refresh expiry_hours=+0.25')
        self.assertIn('warn:stale_refresh', self.alert()['--evidence'])

    def test_expiring_fresh_refresh_is_clean(self):
        self.write_auth(expiry=NOW + 900, refresh=NOW - 1800)
        self.assertEqual(self.check(), 'ok expiry_hours=+0.25')
        self.assertFalse(self.notifications)

    def test_revocation_alone(self):
        self.revoke()
        self.assertEqual(self.check(), 'dead refresh_revoked expiry_hours=+2.00')
        self.assertIn('refresh_revoked', self.alert()['--evidence'])

    def test_unrelated_revocation_and_old_revocation_are_ignored(self):
        self.revoke(-601)
        self.revoke(-30, ident='unrelated-fixture')
        self.assertEqual(self.check(), 'ok expiry_hours=+2.00')
        self.assertFalse(self.notifications)

    def test_third_failure_alerts_with_distinct_conversation_count(self):
        self.window(-60)
        self.window(-40)
        self.window(-601, conversation='old')
        self.assertEqual(self.check(), 'ok expiry_hours=+2.00')
        self.assertFalse(self.notifications)
        self.window(-600, conversation='b', gap=5)
        self.assertEqual(self.check(), 'dead window_failures=3 conversations=2 expiry_hours=+2.00')
        self.assertIn('window_failures=3 conversations=2', self.alert()['--evidence'])

    def test_only_recent_bad_account_readiness_from_same_pid_counts(self):
        self.window(-60)
        self.window(-40)
        self.window(-35, phase='transport', pid='4')
        self.window(-30, outcome='ready', pid='5')
        self.window(-25, outcome='ok', pid='6')
        self.window(-20, readiness_pid='2', pid='3')
        self.window(-10, gap=6)
        self.window(-4, gap=-1)
        self.assertEqual(self.check(), 'ok expiry_hours=+2.00')
        self.assertFalse(self.notifications)

    def test_alert_once_then_recover_once(self):
        self.write_auth(expiry=NOW - 1)
        self.check()
        self.check(now=NOW + 300)
        self.assertEqual(len(self.notifications), 1)
        self.write_auth(mtime=NOW + 480)
        self.check(now=NOW + 600)
        self.check(now=NOW + 900)
        self.assertEqual([args[3] for args in self.notifications], ['crit', 'ok'])
        self.assertEqual(self.notifications[1][1], self.notifications[0][1])
        self.assertFalse(json.loads(self.state.read_text())['alerted'])
        self.assertEqual(self.state.stat().st_mode & 0o777, 0o600)

    def test_revocation_stays_dead_through_silence_until_auth_rewrite(self):
        self.revoke()
        self.check()
        self.assertTrue(self.check(now=NOW + 300).startswith('dead refresh_revoked'))
        self.revoke(480)
        self.check(now=NOW + 600)
        self.assertEqual(len(self.notifications), 1)
        self.write_auth(mtime=NOW + 720)
        self.assertTrue(self.check(now=NOW + 900).startswith('ok'))
        self.assertEqual([args[3] for args in self.notifications], ['crit', 'ok'])

    def test_cursor_resumes_even_when_previous_grep_was_empty(self):
        cursor = self.event(-500, 'other message', ident='orkestr-codex-app-server')
        self.check()
        self.assertEqual(json.loads(self.state.read_text())['cursor'], cursor)
        new_cursor = self.revoke(-450)
        self.check(now=NOW + 300)
        self.assertIn(f'--after-cursor={cursor}', self.commands[2])
        self.assertEqual(json.loads(self.state.read_text())['cursor'], new_cursor)
        self.assertIn('refresh_revoked', self.alert()['--evidence'])

    def test_dry_run_and_status_are_read_only_and_redacted(self):
        self.write_auth(expiry=NOW - 1800)
        for seconds, conversation in [(-50, 'a'), (-40, 'b'), (-30, self.marker)]:
            self.window(seconds, conversation)
        status = self.check(mode='status')
        self.assertEqual(status, 'dead token_expired window_failures=3 conversations=3 expiry_hours=-0.50')
        for mode in ('dry-run', 'run'):
            output = self.check(mode=mode)
            if mode == 'dry-run':
                self.assertIn('would notify crit codex-login-dead', output)
                self.assertFalse(self.notifications)
                self.assertFalse(self.state.exists())
            captured = output + ' '.join(arg for call in self.notifications for arg in call)
            self.assertTrue(self.token not in captured)
            self.assertTrue(self.marker not in captured)
        args = self.alert()
        self.assertEqual(args['--title'], 'Codex login dead – Can must approve a device code')
        self.assertEqual(args['--summary'], f"What happened: {args['--title']}")
        self.assertLessEqual(len(args['--action']), 300)
        self.assertIn('/api/v2/provider-sign-in/codex/start', args['--action'])
        self.assertIn('https://auth.openai.com/codex/device', args['--action'])
        self.assertIn('models returns 200', args['--action'])

    def test_notify_failure_retries_without_consuming_cursor(self):
        self.revoke()
        self.failure = 'notify'
        with self.assertRaisesRegex(watch.WatchError, '^notify_failed$'):
            self.check()
        self.assertFalse(self.state.exists())
        self.failure = None
        self.check()
        self.alert()

    def test_journal_error_exits_nonzero_without_leaking_diagnostics(self):
        self.failure = 'journal'

        def fake_check(*args):
            watch_check(*args, runner=self.runner)

        watch_check = watch.check
        with (patch.object(watch, 'check', fake_check), patch.object(watch, 'AUTH', self.auth),
              patch.object(watch, 'STATE', self.state), redirect_stdout(io.StringIO()),
              redirect_stderr(io.StringIO()) as error):
            self.assertEqual(watch.main(['--status']), 1)
        self.assertTrue(error.getvalue() == 'codex login watch: journal_read_failed\n')
        self.assertFalse(self.state.exists())


if __name__ == '__main__':
    unittest.main()
