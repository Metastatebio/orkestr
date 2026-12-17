"""Run with: python3 -B -m unittest test_timer_change_trigger (no root, no network, no host state).

orkestr-timer-change-trigger against fake commands, a fake notify program and a fake Orkestr V2 owner API on
127.0.0.1 that records every request.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.machinery
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import sys
import tempfile
import threading
import unittest

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
_loader = importlib.machinery.SourceFileLoader('orkestr_timer_change_trigger', str(HERE / 'orkestr-timer-change-trigger'))
_spec = importlib.util.spec_from_loader('orkestr_timer_change_trigger', _loader)
tool = importlib.util.module_from_spec(_spec)
_loader.exec_module(tool)

CONV = '00000000-0000-4000-8000-0000000000c1'
NS = '800a8cd2-bb16-42f7-92b4-efb094283cd8'
FAKE_LOGIN = 'zz-test-only-value'


class FakeV2:
    def __init__(self):
        self.requests = []
        self.post_replies = []        # statuses/bodies for the next trigger posts: (status, body)
        self.state = 'enabled'
        self.login_ok = True
        self.login_status = 200
        self.hold = None
        self.armed = True
        self.timer_conv = CONV
        self.timer_status = 200
        self.policy = {'revision': 3, 'silent_mode': 'unless_changed', 'pause_until_ms': None, 'skip_dates': ['2026-12-24'],
                       'skip_timezone': 'Europe/Istanbul', 'digest': None, 'digest_since_ms': 5, 'trigger': None,
                       'updated_ms': 9}
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def send(self, status, value=None, cookie=None):
                data = b'' if value is None else json.dumps(value).encode()
                self.send_response(status)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                if cookie:
                    self.send_header('Set-Cookie', cookie)
                self.end_headers()
                self.wfile.write(data)

            def handle_any(self):
                n = int(self.headers.get('Content-Length') or 0)
                body = json.loads(self.rfile.read(n)) if n else None
                fake.requests.append((self.command, self.path, body, self.headers.get('x-orkestr-csrf')))
                path = self.path
                if path == '/api/v2/browser/session':
                    if self.command == 'POST':
                        if fake.login_status != 200:
                            return self.send(fake.login_status, {'code': 'x'})
                        if not fake.login_ok:
                            return self.send(401, {'code': 'bad_login'})
                        return self.send(200, {'csrf_token': 'csrf-1'}, 'session=abc; Path=/')
                    return self.send(204)
                if path.endswith('/timer-triggers'):
                    status, value = fake.post_replies.pop(0) if fake.post_replies else (200, {'accepted': 1})
                    return self.send(status, value)
                if path == '/api/v2/timers/%s' % NS:
                    if fake.timer_status != 200:
                        return self.send(fake.timer_status)
                    return self.send(200, {'namespace': NS, 'conversation_id': fake.timer_conv, 'state': fake.state,
                                           'controller_hold': fake.hold, 'controller_armed': fake.armed,
                                           'revision': 7, 'next_due_ms': 123, 'schedule': {'kind': 'once'}})
                if path == '/api/v2/timers/%s/policy':
                    return self.send(404)
                if path == '/api/v2/timers/%s/policy' % NS:
                    if self.command == 'PUT':
                        if body['expected_revision'] != fake.policy['revision']:
                            return self.send(409, {'code': 'conflict'})
                        fake.policy = dict(fake.policy, revision=fake.policy['revision'] + 1, **body['policy'])
                    return self.send(200, fake.policy)
                self.send(404)

            do_GET = do_POST = do_PUT = do_DELETE = handle_any

        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.url = 'http://127.0.0.1:%d' % self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def logins(self):
        return [r for r in self.requests if r[0] == 'POST' and r[1] == '/api/v2/browser/session']

    def posts(self):
        return [r for r in self.requests if r[1].endswith('/timer-triggers')]

    def writes(self):
        return [r for r in self.requests if r[0] in ('POST', 'PUT', 'DELETE') and 'browser/session' not in r[1]]


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.v2 = FakeV2()
        self.addCleanup(self.v2.close)
        self.addCleanup(self.tmp.cleanup)
        self.data = self.dir / 'data.json'      # what the fake command prints
        self.argv_log = self.dir / 'notify.log'
        self.write_data({'ok': True, 'status': 200, 'result': [{'id': 'a', 'version': 1, 'seconds': 5}]})
        script = self.dir / 'cmd.py'
        script.write_text('import sys\nsys.stdout.write(open(%r).read())\n' % str(self.data))
        notify = self.dir / 'notify'
        notify.write_text('#!%s\nimport sys\nopen(%r, "a").write(" ".join(sys.argv[1:]) + "\\n")\n'
                          % (sys.executable, str(self.argv_log)))
        notify.chmod(0o755)
        creds = self.dir / 'creds.json'
        creds.write_text(json.dumps({'username': 'owner', 'password': FAKE_LOGIN}))
        self.script = script
        self.creds = creds
        self.notify_path = str(notify)
        self.config_path = self.dir / 'config.json'
        self.set_config()
        self.clock_ms = 1_000_000_000_000

    def check(self, **kw):
        value = {'name': 'demo', 'enabled': True, 'conversation_id': CONV, 'timer_namespace': NS, 'source': 'other',
                 'min_interval_s': 60, 'fail_alert_after': 2,
                 'commands': [{'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 20, 'format': 'json',
                               'drop_keys': ['status', 'seconds'], 'require': {'ok': True}}]}
        value.update(kw)
        return value

    def set_config(self, *checks):
        checks = checks or (self.check(),)
        self.config_path.write_text(json.dumps({'format': tool.CONFIG_FORMAT, 'checks': list(checks)}))

    def write_data(self, value, raw=None):
        self.data.write_text(raw if raw is not None else json.dumps(value))

    def paths(self):
        paths = tool.Paths(config=str(self.config_path), kill_switch=str(self.dir / 'disabled'), state=str(self.dir / 'state'),
                           audit=str(self.dir / 'audit.jsonl'), owner_credentials=str(self.creds), v2_url=self.v2.url,
                           notify=self.notify_path, clock=lambda: self.clock_ms)
        return paths

    def cycle(self, *args):
        out = io.StringIO()
        code = tool.run(list(args) or ['run'], self.paths(), out)
        self.clock_ms += 120_000
        return code, out.getvalue()

    def notifications(self):
        return self.argv_log.read_text().splitlines() if self.argv_log.exists() else []

    def state(self):
        return json.loads((self.dir / 'state' / 'state.json').read_text())['checks']['demo']


class Cycle(Base):
    def test_baseline_then_unchanged_posts_nothing(self):
        self.assertIn('baseline', self.cycle()[1])
        self.assertEqual(self.cycle()[1], '')
        self.assertEqual(self.v2.posts(), [])
        self.assertEqual(self.v2.requests and [r for r in self.v2.writes()], [])

    def test_changed_posts_exactly_once(self):
        self.cycle()
        base = self.state()['hash']
        self.write_data({'ok': True, 'status': 200, 'result': [{'id': 'a', 'version': 2}]})
        self.assertIn('triggered', self.cycle()[1])
        self.cycle()
        self.cycle()
        posts = self.v2.posts()
        self.assertEqual(len(posts), 1)
        method, path, body, csrf = posts[0]
        self.assertEqual(path, '/api/v2/conversations/%s/timer-triggers' % CONV)
        self.assertEqual(body['source'], 'other')
        self.assertEqual(body['event_key'], 'demo:1')
        self.assertNotEqual(self.state()['hash'], base)
        self.assertEqual(csrf, 'csrf-1')
        self.assertLessEqual(len(body['event_key']), 128)
        self.assertEqual(self.v2.requests[-1][:2], ('DELETE', '/api/v2/browser/session'))

    def test_volatile_keys_and_list_order_do_not_change_the_hash(self):
        self.write_data({'ok': True, 'status': 200, 'result': [{'id': 'a', 'version': 1, 'seconds': 5}, {'id': 'b', 'version': 1}]})
        self.cycle()
        self.write_data({'ok': True, 'status': 201, 'result': [{'id': 'b', 'version': 1, 'seconds': 99}, {'id': 'a', 'version': 1, 'seconds': 1}]})
        self.assertEqual(self.cycle()[1], '')
        self.assertEqual(self.v2.posts(), [])

    def test_failed_post_retries_same_key_and_keeps_hash(self):
        self.cycle()
        old = self.state()['hash']
        self.write_data({'ok': True, 'result': [{'id': 'a', 'version': 5}]})
        self.v2.post_replies = [(500, {'code': 'x'}), (503, None)]
        self.assertIn('post-failed', self.cycle()[1])
        self.assertEqual(self.state()['hash'], old)
        self.cycle()
        self.assertEqual(self.state()['hash'], old)
        self.cycle()  # third try answers 200
        keys = {r[2]['event_key'] for r in self.v2.posts()}
        self.assertEqual(len(keys), 1)
        self.assertEqual(len(self.v2.posts()), 3)
        self.assertNotEqual(self.state()['hash'], old)
        self.assertEqual(self.state()['fail_count'], 0)

    def test_accepted_zero_while_timer_not_enabled_holds_then_delivers(self):
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.cycle()
        old = self.state()['hash']
        self.write_data({'ok': True, 'result': []})
        self.v2.state = 'exhausted'
        self.v2.post_replies = [(200, {'accepted': 0})]
        self.assertIn('held', self.cycle()[1])
        self.assertEqual(self.state()['hash'], old)
        self.assertEqual(self.notifications(), [])     # an exhausted once timer is normal for a while
        self.v2.state = 'enabled'
        self.cycle()
        self.assertNotEqual(self.state()['hash'], old)
        self.assertEqual(len({r[2]['event_key'] for r in self.v2.posts()}), 1)

    def test_accepted_zero_without_trigger_in_policy_alerts_once(self):
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.v2.post_replies = [(200, {'accepted': 0})] * 3
        self.cycle()
        self.cycle()
        self.cycle()
        alerts = [n for n in self.notifications() if 'demo:not-accepted' in n]
        self.assertEqual(len(alerts), 1)
        self.assertIn('--severity warn', alerts[0])
        self.assertIn('policy has the trigger: False', alerts[0])
        self.assertIn('timer state enabled', alerts[0])

    def test_failure_streak_alerts_once_and_closes(self):
        self.cycle()
        self.write_data(None, raw='<html>502</html>')
        self.cycle()
        self.assertEqual(self.notifications(), [])
        self.cycle()
        self.cycle()
        failing = [n for n in self.notifications() if 'demo:failing' in n]
        self.assertEqual(len(failing), 1)
        self.assertIn('--severity warn', failing[0])
        self.write_data({'ok': True, 'status': 200, 'result': [{'id': 'a', 'version': 1}]})
        self.cycle()
        closed = [n for n in self.notifications() if '--severity ok' in n]
        self.assertEqual(len(closed), 1)
        self.assertEqual(self.v2.posts(), [])           # same content as the baseline: no event

    def test_ok_false_answer_is_a_failure_not_a_change(self):
        self.cycle()
        self.write_data({'ok': False, 'status': 500})
        self.assertIn('failed', self.cycle()[1])
        self.assertEqual(self.v2.posts(), [])

    def test_nonzero_exit_and_timeout_are_failures(self):
        self.set_config(self.check(commands=[{'argv': [sys.executable, '-B', '-c', 'import sys;sys.exit(3)'], 'timeout_s': 5, 'format': 'text'}]))
        self.assertIn('failed', self.cycle()[1])
        self.set_config(self.check(commands=[{'argv': [sys.executable, '-B', '-c', 'import time;time.sleep(30)'], 'timeout_s': 1, 'format': 'text'}]))
        self.assertIn('failed', self.cycle()[1])

    def test_oversized_output_is_a_failure(self):
        self.set_config(self.check(commands=[{'argv': [sys.executable, '-B', '-c', 'print("x" * (5 << 20))'], 'timeout_s': 20, 'format': 'text'}]))
        self.assertIn('failed', self.cycle()[1])

    def test_text_format_ignores_trailing_spaces(self):
        cmd = {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5, 'format': 'text'}
        self.set_config(self.check(commands=[cmd]))
        self.write_data(None, raw='line one  \nline two\n')
        self.cycle()
        self.write_data(None, raw='line one\nline two   \n\n')
        self.assertEqual(self.cycle()[1], '')

    def test_keep_keys(self):
        cmd = {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5, 'format': 'json', 'keep_keys': ['id']}
        self.set_config(self.check(commands=[cmd]))
        self.write_data({'items': [{'id': 1, 'noise': 5}]})
        self.cycle()
        self.write_data({'items': [{'id': 1, 'noise': 6}]})
        self.assertEqual(self.cycle()[1], '')
        self.write_data({'items': [{'id': 2, 'noise': 6}]})
        self.assertIn('triggered', self.cycle()[1])

    def test_drop_top_keys_only_top_level(self):
        cmd = {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5, 'format': 'json', 'drop_top_keys': ['status']}
        self.set_config(self.check(commands=[cmd]))
        self.write_data({'status': 200, 'result': [{'id': 'a', 'status': 'OPEN'}]})
        self.cycle()
        self.write_data({'status': 201, 'result': [{'id': 'a', 'status': 'OPEN'}]})
        self.assertEqual(self.cycle()[1], '')
        self.write_data({'status': 201, 'result': [{'id': 'a', 'status': 'DONE'}]})
        self.assertIn('triggered', self.cycle()[1])
        self.assertEqual(len(self.v2.posts()), 1)

    def test_command_environment_is_clean(self):
        env_script = self.dir / 'env.py'
        env_script.write_text('import os,sys;sys.stdout.write(",".join(sorted(os.environ)))')
        os.environ['SECRET_FOR_TEST'] = 'x'
        self.addCleanup(os.environ.pop, 'SECRET_FOR_TEST', None)
        ok, data, _ = tool.run_command({'argv': [sys.executable, str(env_script)], 'timeout_s': 5})
        self.assertTrue(ok)
        self.assertNotIn(b'SECRET_FOR_TEST', data)

    def test_kill_switch(self):
        (self.dir / 'disabled').write_text('')
        code, out = self.cycle()
        self.assertEqual(code, 0)
        self.assertIn('kill switch', out)
        self.assertEqual(self.v2.requests, [])
        self.assertFalse((self.dir / 'state').exists())

    def test_disabled_check_is_skipped(self):
        self.set_config(self.check(enabled=False))
        self.assertEqual(self.cycle()[1], '')

    def test_dry_run_makes_no_http_calls_and_keeps_its_own_state(self):
        self.assertIn('baseline', self.cycle('run', '--dry-run')[1])
        self.assertIn('unchanged', self.cycle('run', '--dry-run')[1])
        self.write_data({'ok': True, 'result': [{'id': 'z', 'version': 9}]})
        out = self.cycle('run', '--dry-run')[1]
        self.assertIn('changed', out)
        self.assertIn('demo ', out)
        self.assertEqual(self.v2.requests, [])
        self.assertFalse((self.dir / 'state' / 'state.json').exists())
        self.assertEqual(self.notifications(), [])
        self.assertFalse((self.dir / 'audit.jsonl').exists())

    def test_password_and_output_never_in_argv_or_logs(self):
        seen = []
        real = tool.subprocess.run

        def spy(args, *a, **kw):
            seen.append(list(args))
            return real(args, *a, **kw)

        tool.subprocess.run = spy
        self.addCleanup(setattr, tool.subprocess, 'run', real)
        self.write_data({'ok': True, 'result': [{'id': 'TICKET-TEXT-SECRET', 'version': 1}]})
        self.cycle()
        self.write_data({'ok': True, 'result': [{'id': 'TICKET-TEXT-SECRET', 'version': 2}]})
        self.v2.post_replies = [(500, None)]
        self.cycle()
        self.cycle()
        self.assertTrue(seen)
        for args in seen:
            self.assertNotIn(FAKE_LOGIN, ' '.join(args))
        everything = (self.dir / 'audit.jsonl').read_text() + (self.dir / 'state' / 'state.json').read_text() + ' '.join(self.notifications())
        self.assertNotIn(FAKE_LOGIN, everything)
        self.assertNotIn('TICKET-TEXT-SECRET', everything)

    def test_state_files_are_private(self):
        self.cycle()
        self.assertEqual(stat.S_IMODE(os.stat(self.dir / 'state' / 'state.json').st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(self.dir / 'state').st_mode), 0o700)

    def test_policy_recheck_alerts_once_per_episode_when_trigger_missing(self):
        self.cycle()
        self.cycle()
        self.assertEqual(len([n for n in self.notifications() if 'policy-missing' in n]), 1)
        self.cycle()
        self.assertEqual(len([n for n in self.notifications() if 'policy-missing' in n]), 1)
        # the check is hourly: the second cycle (2 minutes later) did not read the policy again
        self.assertEqual(len([r for r in self.v2.requests if r[1].endswith('/policy')]), 1)

    def test_status(self):
        self.cycle()
        out = json.loads(self.cycle('status')[1])
        self.assertFalse(out['kill_switch'])
        self.assertEqual(out['checks'][0]['name'], 'demo')
        self.assertEqual(len(out['checks'][0]['hash']), 16)


class Policy(Base):
    def test_policy_set_keeps_existing_fields_and_adds_trigger(self):
        self.v2.policy['digest'] = {'timezone': 'Europe/Berlin', 'minutes': [1140]}
        out = json.loads(self.cycle('policy-set', 'demo')[1])
        self.assertEqual(out['result'], 'updated')
        put = [r for r in self.v2.requests if r[0] == 'PUT'][0]
        self.assertEqual(put[2]['expected_revision'], 3)
        policy = put[2]['policy']
        self.assertEqual(set(policy), set(tool.POLICY_FIELDS))
        self.assertEqual(policy['silent_mode'], 'unless_changed')
        self.assertEqual(policy['skip_dates'], ['2026-12-24'])
        self.assertEqual(policy['skip_timezone'], 'Europe/Istanbul')
        self.assertEqual(policy['digest'], {'timezone': 'Europe/Berlin', 'minutes': [1140]})
        self.assertEqual(policy['trigger'], {'sources': ['other'], 'min_interval_s': 60})
        self.assertEqual(self.v2.policy['trigger'], {'sources': ['other'], 'min_interval_s': 60})

    def test_policy_set_twice_is_a_noop(self):
        self.cycle('policy-set', 'demo')
        out = json.loads(self.cycle('policy-set', 'demo')[1])
        self.assertEqual(out['result'], 'unchanged')
        self.assertEqual(len([r for r in self.v2.requests if r[0] == 'PUT']), 1)

    def test_policy_clear_removes_only_the_trigger(self):
        self.v2.policy.update(trigger={'sources': ['other'], 'min_interval_s': 60}, pause_until_ms=77)
        out = json.loads(self.cycle('policy-clear', 'demo')[1])
        self.assertEqual(out['result'], 'updated')
        put = [r for r in self.v2.requests if r[0] == 'PUT'][0]
        self.assertIsNone(put[2]['policy']['trigger'])
        self.assertEqual(put[2]['policy']['pause_until_ms'], 77)
        self.assertEqual(put[2]['policy']['skip_dates'], ['2026-12-24'])
        self.assertEqual(self.v2.requests[-1][:2], ('DELETE', '/api/v2/browser/session'))

    def test_policy_show_writes_nothing(self):
        out = json.loads(self.cycle('policy-show', 'demo')[1])
        self.assertEqual(out['timer_state'], 'enabled')
        self.assertEqual(self.v2.writes(), [])

    def test_policy_set_unknown_check(self):
        with self.assertRaises(tool.Refused):
            self.cycle('policy-set', 'nope')


class Config(Base):
    def bad(self, **kw):
        self.set_config(self.check(**kw))
        with self.assertRaises(tool.Failed) as ctx:
            tool.load_config(self.paths())
        return ctx.exception

    def test_shipped_config_is_valid(self):
        paths = self.paths()
        paths.config = str(HERE / 'timer-change-triggers.sample.json')
        checks = tool.load_config(paths)
        self.assertEqual(checks[0]['name'], 'example-queue')
        for command in checks[0]['commands']:
            self.assertIn(command['argv'][-1], ('queue', 'list'))   # pure reads only

    def test_bad_argv(self):
        cmd = {'argv': 'ticketctl queue', 'timeout_s': 5, 'format': 'text'}
        self.bad(commands=[cmd])
        self.bad(commands=[dict(cmd, argv=['ticketctl', 'queue'])])     # not absolute: no PATH search
        self.bad(commands=[dict(cmd, argv=[])])
        self.bad(commands=[dict(cmd, argv=['/bin/true', 5])])

    def test_missing_namespace(self):
        value = self.check()
        del value['timer_namespace']
        self.set_config(value)
        with self.assertRaises(tool.Failed):
            tool.load_config(self.paths())
        self.bad(timer_namespace='not-a-uuid')

    def test_unknown_keys(self):
        self.bad(surprise=1)
        cmd = self.check()['commands'][0]
        self.bad(commands=[dict(cmd, shell=True)])
        self.config_path.write_text(json.dumps({'format': tool.CONFIG_FORMAT, 'checks': [], 'extra': 1}))
        with self.assertRaises(tool.Failed):
            tool.load_config(self.paths())

    def test_bad_drop_top_keys(self):
        cmd = self.check()['commands'][0]
        self.bad(commands=[dict(cmd, drop_top_keys='status')])

    def test_bad_values(self):
        self.bad(source='message')
        self.bad(name='Bad Name')
        self.bad(min_interval_s=-1)
        self.bad(fail_alert_after=0)
        self.bad(commands=[])
        self.bad(enabled='yes')

    def test_duplicate_names(self):
        self.set_config(self.check(), self.check())
        with self.assertRaises(tool.Failed):
            tool.load_config(self.paths())


class Items(Base):
    """new_items mode: only an item key not seen before wakes the timer."""

    def items_check(self, **kw):
        cmd = {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5, 'format': 'json', 'require': {'ok': True},
               'items': {'path': ['result'], 'where': {'state': ['READY', 'STALLED']}, 'key': ['ticketId', 'version', 'state']}}
        self.set_config(self.check(commands=[cmd], **kw))

    def queue(self, *entries):
        self.write_data({'ok': True, 'status': 200, 'result': [
            {'ticketId': t, 'version': v, 'state': st, 'leaseUntil': l, 'claimKey': c} for t, v, st, l, c in entries]})

    def setUp(self):
        super().setUp()
        self.items_check()
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}

    def test_baseline_marks_everything_seen_without_post(self):
        self.queue(('T1', 1, 'READY', None, None), ('T2', 3, 'WAITING', None, None))
        self.assertIn('baseline', self.cycle()[1])
        self.assertEqual(len(self.state()['seen']), 1)     # only the READY entry matches the filter
        self.assertEqual(self.cycle()[1], '')
        self.assertEqual(self.v2.posts(), [])

    def test_only_a_new_ready_or_stalled_item_triggers(self):
        self.queue(('T1', 1, 'READY', None, None))
        self.cycle()
        # the worker's own writes: claim, lease, outcome, a WAITING/REVIEW/COMPLETED state, item removed: no event
        self.queue(('T1', 1, 'READY', 99, 'claim-a'))
        self.cycle()
        self.queue(('T1', 2, 'WAITING', None, None), ('T3', 1, 'REVIEW', None, None))
        self.cycle()
        self.queue()
        self.cycle()
        self.assertEqual(self.v2.posts(), [])
        self.queue(('T4', 1, 'READY', None, None))          # a new ticket
        self.assertIn('triggered', self.cycle()[1])
        self.queue(('T4', 1, 'STALLED', None, None))        # a claim expired
        self.assertIn('triggered', self.cycle()[1])
        self.queue(('T4', 2, 'READY', None, None))          # a reporter reply re-queued it
        self.assertIn('triggered', self.cycle()[1])
        self.cycle()
        self.assertEqual([r[2]['event_key'] for r in self.v2.posts()], ['demo:1', 'demo:2', 'demo:3'])

    def test_a_key_seen_before_never_triggers_again(self):
        self.queue(('T1', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T1', 1, 'WAITING', None, None))
        self.cycle()
        self.queue(('T1', 1, 'READY', None, None))
        self.cycle()
        self.assertEqual(self.v2.posts(), [])

    def test_seen_is_bounded(self):
        self.queue(*[('T%d' % i, 1, 'READY', None, None) for i in range(10)])
        self.cycle()
        self.assertEqual(len(self.state()['seen']), 10)
        self.assertEqual(tool.trim_seen(list(range(tool.SEEN_MAX + 5)))[0], 5)

    def test_dry_run_reports_seen_count_and_no_trigger(self):
        self.queue(('T1', 1, 'READY', None, None), ('T2', 1, 'STALLED', None, None))
        out = self.cycle('run', '--dry-run')[1]
        self.assertIn('baseline', out)
        self.assertIn('seen=2', out)
        out = self.cycle('run', '--dry-run')[1]
        self.assertIn('unchanged', out)
        self.assertIn('seen=2', out)
        self.assertEqual(self.v2.requests, [])

    def test_mixed_modes_are_refused(self):
        hash_cmd = self.check()['commands'][0]
        self.bad_commands([self.items_cmd(), hash_cmd])

    def items_cmd(self):
        return self.check(commands=[]) and {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5,
                                            'format': 'json', 'items': {'path': [], 'key': ['id']}}

    def bad_commands(self, commands):
        self.set_config(self.check(commands=commands))
        with self.assertRaises(tool.Failed):
            tool.load_config(self.paths())

    def test_bad_items_spec(self):
        base = self.items_cmd()
        self.bad_commands([dict(base, items={'path': [], 'key': []})])
        self.bad_commands([dict(base, items={'path': 'result', 'key': ['id']})])
        self.bad_commands([dict(base, items={'path': [], 'key': ['id'], 'extra': 1})])
        self.bad_commands([dict(base, format='text')])
        self.bad_commands([dict(base, items={'path': [], 'key': ['id'], 'id': 'title'})])

    def test_held_wake_dropped_when_only_other_jobs_remain(self):
        cmd = dict(self.check()['commands'][0], items={'path': ['result'], 'where': {'state': ['READY']},
                                                      'key': ['ticketId', 'state'], 'id': 'ticketId'})
        self.set_config(self.check(commands=[cmd], max_triggers=1, window_s=86400))
        self.queue(('T0', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T0', 1, 'READY', None, None), ('T1', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T0', 1, 'READY', None, None), ('T2', 1, 'READY', None, None))
        self.assertIn('breaker', self.cycle()[1])
        self.queue(('T0', 1, 'READY', None, None))            # T2 handled, T0 still waits
        self.clock_ms += 3000_000
        self.cycle()
        self.assertEqual(len(self.v2.posts()), 1)
        self.assertNotIn('capped_since_ms', self.state())


class Breaker(Items):
    def test_breaker_stops_a_loop_alerts_once_and_closes(self):
        self.items_check(max_triggers=2, window_s=3600)
        self.queue(('T0', 1, 'READY', None, None))
        self.cycle()
        for n in range(1, 6):
            self.queue(('T0', 1, 'READY', None, None), ('T%d' % n, 1, 'READY', None, None))
            self.cycle()
        self.assertEqual(len(self.v2.posts()), 2)
        loop = [n for n in self.notifications() if 'demo:loop' in n]
        self.assertEqual(len(loop), 1)
        self.assertIn('--severity warn', loop[0])
        self.assertIn('"event": "breaker"', (self.dir / 'audit.jsonl').read_text().replace('":"', '": "'))
        self.assertEqual(len(self.state()['seen']), 6)       # swallowed items are marked seen
        self.clock_ms += 3700_000                            # the window clears (the held wake fires on this cycle)
        self.assertIn('held-backlog-triggered', self.cycle()[1])
        self.assertEqual(len(self.v2.posts()), 3)
        self.clock_ms += 3700_000
        self.cycle()
        self.assertEqual(len([n for n in self.notifications() if 'demo:loop' in n and '--severity ok' in n]), 1)
        self.queue(('T9', 1, 'READY', None, None))
        self.assertIn('triggered', self.cycle()[1])

    def test_held_backlog_wakes_once_after_cooldown_with_ids_only(self):
        cmd = self.check()['commands'][0]
        cmd = dict(cmd, items={'path': ['result'], 'where': {'state': ['READY']}, 'key': ['ticketId', 'state'], 'id': 'ticketId'})
        self.set_config(self.check(commands=[cmd], max_triggers=1, window_s=86400, held_cooldown_s=2700))
        self.queue(('T0', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T0', 1, 'READY', None, None), ('T1', 1, 'READY', None, None))
        self.assertIn('triggered', self.cycle()[1])
        self.queue(('T0', 1, 'READY', None, None), ('T1', 1, 'READY', None, None), ('T2', 1, 'READY', None, None))
        self.assertIn('breaker', self.cycle()[1])            # held at once
        self.assertEqual(self.state()['capped_ids'], ['T2'])
        self.clock_ms += 2300_000
        self.assertEqual(self.cycle()[1], '')                # before the cooldown: nothing
        self.assertEqual(len(self.v2.posts()), 1)
        self.clock_ms += 400_000
        self.assertIn('held-backlog-triggered', self.cycle()[1])
        self.assertEqual(len(self.v2.posts()), 2)
        self.clock_ms += 3000_000
        self.cycle()                                          # one wake per hold, no repeat
        self.assertEqual(len(self.v2.posts()), 2)
        audit = [json.loads(l) for l in (self.dir / 'audit.jsonl').read_text().splitlines()]
        held = [a for a in audit if a['event'] == 'held-backlog-triggered']
        self.assertEqual(held[0]['ids'], ['T2'])
        self.assertEqual([a['ids'] for a in audit if a['event'] == 'triggered'], [['T1'], ['T2']])
        text = (self.dir / 'audit.jsonl').read_text()
        self.assertNotIn('leaseUntil', text)

    def test_held_wake_dropped_when_the_held_jobs_are_gone(self):
        self.items_check(max_triggers=1, window_s=86400)
        self.queue(('T0', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T1', 1, 'READY', None, None))
        self.cycle()
        self.queue(('T2', 1, 'READY', None, None))
        self.assertIn('breaker', self.cycle()[1])
        self.queue()                                          # the worker handled everything meanwhile
        self.cycle()
        self.assertNotIn('capped_since_ms', self.state())
        self.clock_ms += 3000_000
        self.queue(('T3', 1, 'READY', None, None))
        self.assertIn('breaker', self.cycle()[1])             # cap still applies to a fresh change
        self.assertEqual(len(self.v2.posts()), 1)

    def test_version_bump_alone_is_not_a_change_with_the_shipped_key(self):
        cmd = self.check()['commands'][0]
        cmd = dict(cmd, items={'path': ['result'], 'where': {'state': ['READY']},
                               'key': ['ticketId', 'state', 'observedAt'], 'id': 'ticketId'})
        self.set_config(self.check(commands=[cmd]))
        def q(version, observed):
            self.write_data({'ok': True, 'result': [{'ticketId': 'T1', 'version': version, 'state': 'READY', 'observedAt': observed}]})
        q(1, 'a')
        self.cycle()
        q(2, 'a')                                             # the worker's own comment bumped the version
        self.cycle()
        self.assertEqual(self.v2.posts(), [])
        q(3, 'b')                                             # a reporter reply
        self.assertIn('triggered', self.cycle()[1])


class Keys(Base):
    def test_key_is_name_and_sequence_retries_keep_it(self):
        self.cycle()
        for n in (2, 3, 4):
            self.write_data({'ok': True, 'result': [{'id': 'a', 'version': n}]})
            if n == 3:
                self.v2.post_replies = [(500, None)]
            self.cycle()
            if n == 3:
                self.cycle()
        self.assertEqual([r[2]['event_key'] for r in self.v2.posts()], ['demo:1', 'demo:2', 'demo:2', 'demo:3'])
        self.assertEqual(self.state()['seq'], 3)

    def test_repost_after_zero_when_enabled_and_listening(self):
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.v2.post_replies = [(200, {'accepted': 0}), (200, {'accepted': 1})]   # re-armed in between
        self.assertIn('triggered', self.cycle()[1])
        self.assertEqual([r[2]['event_key'] for r in self.v2.posts()], ['demo:1', 'demo:1'])
        self.assertEqual(self.state()['seq'], 1)

    def test_true_replay_advances_after_second_zero(self):
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.v2.post_replies = [(200, {'accepted': 0}), (200, {'accepted': 0})]
        self.cycle()
        self.assertEqual(len(self.v2.posts()), 2)
        self.assertEqual(self.state()['seq'], 1)
        self.assertEqual(self.notifications(), [])

    def test_wrong_conversation_is_held_and_alerted(self):
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.v2.timer_conv = 'ffffffff-ffff-4fff-8fff-ffffffffffff'
        self.cycle()
        old = self.state()['hash']
        self.write_data({'ok': True, 'result': []})
        self.v2.post_replies = [(200, {'accepted': 0})]
        self.cycle()
        self.assertEqual(self.state()['hash'], old)
        self.assertEqual(len([n for n in self.notifications() if 'demo:not-accepted' in n]), 1)

    def test_accepted_alert_closes_when_the_event_is_finally_accepted(self):
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.v2.post_replies = [(200, {'accepted': 0})]
        self.cycle()                                   # no trigger in policy: held + alerted
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.cycle()
        notes = [n for n in self.notifications() if 'demo:not-accepted' in n]
        self.assertEqual([('--severity warn' in n) for n in notes], [True, False])
        self.assertIn('--severity ok', notes[1])

    def test_controller_hold_or_unarmed_alerts_once(self):
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.v2.armed = False                  # exhausted once timer: normal, no alert
        self.cycle()
        self.cycle()
        self.assertEqual([n for n in self.notifications() if 'demo:timer-held' in n], [])
        self.v2.hold = 'stopped'
        self.clock_ms += 3600_000
        self.cycle()
        self.cycle()
        self.assertEqual(len([n for n in self.notifications() if 'demo:timer-held' in n and 'warn' in n]), 1)

    def test_rebaseline_on_config_change_posts_nothing(self):
        self.cycle()
        self.set_config(self.check(commands=[dict(self.check()['commands'][0], drop_keys=['status', 'seconds', 'result'])]))
        self.assertIn('rebaseline', self.cycle()[1])
        self.assertEqual(self.v2.posts(), [])


class Backoff(Base):
    def test_failed_login_backs_off_and_alerts_once(self):
        self.v2.login_ok = False
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        for _ in range(4):
            self.cycle()                               # each would post; the login is tried once only
        self.assertEqual(len(self.v2.logins()), 1)
        self.assertEqual(self.v2.posts(), [])
        self.assertEqual(len([n for n in self.notifications() if 'timer-change-trigger:login:failing' in n and 'warn' in n]), 1)
        self.clock_ms += 31 * 60_000
        self.v2.login_ok = True
        self.cycle()
        self.assertEqual(len(self.v2.logins()), 2)
        self.assertEqual(len(self.v2.posts()), 1)
        self.assertEqual(len([n for n in self.notifications() if 'login:failing' in n and '--severity ok' in n]), 1)

    def test_one_login_attempt_per_cycle_with_two_checks(self):
        self.v2.login_ok = False
        a, b = self.check(name='a'), self.check(name='b')
        self.set_config(a, b)
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.cycle()
        self.assertEqual(len(self.v2.logins()), 1)

    def test_missing_timer_is_reported_once_and_not_retried_for_30_minutes(self):
        self.v2.timer_status = 404
        self.cycle()
        self.cycle()                                   # recheck: 404 -> unreadable alert + backoff
        self.cycle()
        self.cycle()
        self.assertEqual(len(self.v2.logins()), 1)
        self.assertEqual(len([n for n in self.notifications() if 'demo:policy-unreadable' in n]), 1)
        self.assertIn('timer_missing', [n for n in self.notifications() if 'policy-unreadable' in n][0])


class Backlog(Items):
    def interval(self):
        self.clock_ms += 16 * 60_000          # past min_interval_s (900 s) in the test config below

    def setUp(self):
        super().setUp()
        self.items_check(min_interval_s=900)

    def ready(self, n):
        self.queue(*[('T%d' % i, 1, 'READY', None, None) for i in range(n)])

    def test_backlog_retriggers_while_it_shrinks_with_new_seq(self):
        self.ready(0)
        self.cycle()
        self.ready(3)
        self.assertIn('triggered', self.cycle()[1])     # 3 new items: seq 1
        self.interval()
        self.ready(2)                                   # the worker took one
        self.assertIn('backlog-triggered', self.cycle()[1])
        self.interval()
        self.ready(1)
        self.assertIn('backlog-triggered', self.cycle()[1])
        self.interval()
        self.ready(0)
        self.assertEqual(self.cycle()[1], '')
        self.assertEqual([r[2]['event_key'] for r in self.v2.posts()], ['demo:1', 'demo:2', 'demo:3'])
        self.assertNotIn('bl_count', self.state())

    def test_no_progress_pauses_then_resumes_when_the_set_shrinks(self):
        self.ready(0)
        self.cycle()
        self.ready(2)
        self.cycle()
        self.interval()
        self.cycle()                                    # still 2: no progress
        self.interval()
        self.cycle()
        self.assertEqual(len(self.v2.posts()), 1)
        audit = (self.dir / 'audit.jsonl').read_text()
        self.assertEqual(audit.count('"event":"no_progress"'), 1)   # once per pause
        self.assertEqual(self.notifications(), [])
        self.interval()
        self.ready(1)                                   # a queued run finished late: the set shrank
        self.assertIn('backlog-triggered', self.cycle()[1])
        self.assertEqual(len(self.v2.posts()), 2)
        self.queue(('T0', 1, 'READY', None, None), ('TNEW', 1, 'READY', None, None))
        self.assertIn('triggered', self.cycle()[1])     # a new item still triggers at once

    def test_backlog_waits_for_min_interval_and_respects_breaker(self):
        self.items_check(min_interval_s=900, max_triggers=2, window_s=86400)
        self.ready(0)
        self.cycle()
        self.ready(4)
        self.cycle()
        self.ready(3)
        self.cycle()                                    # too early: 2 minutes
        self.assertEqual(len(self.v2.posts()), 1)
        self.interval()
        self.cycle()
        self.interval()
        self.ready(2)
        self.cycle()                                    # cap of 2 reached: no third post
        self.assertEqual(len(self.v2.posts()), 2)
        self.assertEqual(len([n for n in self.notifications() if 'demo:loop' in n]), 1)

    def test_dry_run_never_acts_on_a_backlog(self):
        self.ready(0)
        self.cycle()
        self.ready(2)
        self.cycle()
        self.interval()
        self.ready(1)
        before = (len(self.v2.posts()), json.dumps(self.state(), sort_keys=True))
        self.cycle('run', '--dry-run')
        self.cycle('run', '--dry-run')
        self.assertEqual((len(self.v2.posts()), json.dumps(self.state(), sort_keys=True)), before)


class Transient(Base):
    def test_vanished_change_burns_its_seq(self):
        cmd = {'argv': [sys.executable, '-B', str(self.script)], 'timeout_s': 5, 'format': 'json',
               'items': {'path': ['result'], 'key': ['id']}}
        self.set_config(self.check(commands=[cmd]))
        self.v2.policy['trigger'] = {'sources': ['other'], 'min_interval_s': 60}
        self.write_data({'result': []})
        self.cycle()
        self.write_data({'result': [{'id': 'a'}]})
        self.v2.post_replies = [(500, None)]
        self.cycle()                                    # key demo:1 posted, answer lost
        self.write_data({'result': []})
        self.cycle()                                    # the item vanished before the retry
        self.write_data({'result': [{'id': 'b'}]})
        self.cycle()
        self.assertEqual([r[2]['event_key'] for r in self.v2.posts()], ['demo:1', 'demo:2'])

    def test_skipped_login_in_a_second_check_raises_no_false_alert(self):
        self.v2.login_ok = False
        a, b = self.check(name='a'), self.check(name='b')
        self.set_config(a, b)
        self.cycle()
        self.clock_ms += 3700_000
        self.cycle()                                    # both recheck: a fails the login, b is skipped
        self.assertEqual(len(self.v2.logins()), 1)
        self.assertEqual([n for n in self.notifications() if ':b:' in n], [])
        self.assertEqual(len([n for n in self.notifications() if 'login:failing' in n]), 1)

    def test_v2_unavailable_is_not_a_failed_login(self):
        self.v2.login_status = 503
        self.cycle()
        self.write_data({'ok': True, 'result': []})
        self.cycle()
        self.cycle()
        self.assertEqual(len(self.v2.logins()), 1)               # one attempt, then the 5 minute API backoff
        self.assertEqual([n for n in self.notifications() if 'login:failing' in n], [])
        st = json.loads((self.dir / 'state' / 'state.json').read_text())
        self.assertEqual(st['login'].get('fail_until_ms', 0), 0)
        self.assertGreater(st['login']['api_until_ms'], 0)
        self.clock_ms += 6 * 60_000
        self.v2.login_status = 200
        self.cycle()
        self.assertEqual(len(self.v2.posts()), 1)


class Misc(Base):
    def test_policy_clear_keeps_other_sources(self):
        self.v2.policy['trigger'] = {'sources': ['email', 'other'], 'min_interval_s': 300}
        out = json.loads(self.cycle('policy-clear', 'demo')[1])
        self.assertEqual(out['result'], 'updated')
        put = [r for r in self.v2.requests if r[0] == 'PUT'][0]
        self.assertEqual(put[2]['policy']['trigger'], {'sources': ['email'], 'min_interval_s': 300})

    def test_policy_set_keeps_existing_interval_and_sources(self):
        self.v2.policy['trigger'] = {'sources': ['email'], 'min_interval_s': 300}
        self.cycle('policy-set', 'demo')
        self.assertEqual(self.v2.policy['trigger'], {'sources': ['email', 'other'], 'min_interval_s': 300})

    def test_one_failing_check_does_not_stop_the_others(self):
        real = tool.compute

        def boom(check, labels=None):
            if check['name'] == 'a':
                raise RuntimeError('boom')
            return real(check, labels)

        tool.compute = boom
        self.addCleanup(setattr, tool, 'compute', real)
        self.set_config(self.check(name='a'), self.check(name='b'))
        out = self.cycle()[1]
        self.assertIn('a - internal-error', out)
        self.assertIn('b ', out)
        self.assertIn('hash', json.loads((self.dir / 'state' / 'state.json').read_text())['checks']['b'])

    def test_busy_lock_exits_zero(self):
        state = tool.State(str(self.dir / 'state' / 'state.json')).__enter__()
        self.addCleanup(state.close)
        code, out = self.cycle()
        self.assertEqual(code, 0)
        self.assertIn('skipped', out)

    def test_config_guards_python_flags_and_ticketctl_subcommands(self):
        def command(argv):
            return {'argv': argv, 'timeout_s': 5, 'format': 'text'}

        for argv in (['/usr/bin/python3', '-I', '/x/ticketctl.py', 'queue'],
                     ['/usr/bin/python3', '/x/tool.py'],
                     ['/usr/bin/python3', '-I', '-B', '/x/ticketctl.py', 'claim'],
                     ['/usr/bin/python3', '-I', '-B', '/x/ticketctl.py']):
            self.set_config(self.check(commands=[command(argv)]))
            with self.assertRaises(tool.Failed, msg=argv):
                tool.load_config(self.paths())
        for argv in (['/usr/bin/python3', '-I', '-B', '/x/ticketctl.py', 'get', 'T1'],
                     ['/usr/bin/python3', '-IB', '/x/tool.py'], ['/bin/true']):
            self.set_config(self.check(commands=[command(argv)]))
            tool.load_config(self.paths())

    def test_unwritable_state_gives_a_clean_error(self):
        real_paths, real_argv = tool.Paths, sys.argv
        paths = self.paths()
        paths.state = '/proc/nope/state'
        paths.dry_state = '/proc/nope/state/d.json'
        tool.Paths = lambda: paths
        sys.argv = ['x', 'run', '--dry-run']
        buf, real_out = io.StringIO(), sys.stdout
        sys.stdout = buf
        try:
            code = tool.main()
        finally:
            tool.Paths, sys.argv, sys.stdout = real_paths, real_argv, real_out
        self.assertEqual(code, 1)
        self.assertIn('os_error', buf.getvalue())

    def test_unchanged_cycle_prints_nothing(self):
        self.cycle()
        self.assertEqual(self.cycle()[1], '')


if __name__ == '__main__':
    unittest.main()
