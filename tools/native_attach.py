#!/usr/bin/env python3
"""Open a served conversation's native provider session in this terminal, or chat or watch as the owner.

  native_attach.py --conversation UUID              open the native session (root, terminal)
  native_attach.py --conversation UUID --print      describe the agent and the launch, run nothing
  native_attach.py --conversation UUID --json       the same as JSON
  native_attach.py --conversation UUID --read-only  watch run updates; nothing is sent
  native_attach.py --conversation UUID --chat       owner messages through the server (terminal)
  more options: --takeover, --interrupt, --interval SECONDS, --timeout DURATION,
                --history N, --adapter-config PATH, --owner-credentials PATH, --native-config PATH

Opening the native session:
 1. Hold: write the native-attach hold record; from then on the server queues
    every input for the conversation instead of starting work.
 2. Drain: wait until the server reports the hold and no run or window is
    active. A running turn finishes first; --interrupt stops it with the
    guarded owner Stop once the server reports the hold. Another process on
    the same native session, or another terminal's hold, is refused unless
    --takeover, which asks it to close.
 3. Open: the provider's own TUI resume, in the service's mount namespace as
    its executor user, without the per-run managed tools. The hold is renewed
    every 15 s; the session is closed (SIGTERM, then SIGKILL) as soon as the
    server stops confirming the hold or the 8 h hold limit nears.
 4. Hand back: on exit, error, SIGINT, SIGTERM or SIGHUP the hold is released;
    the first run afterwards is told the owner worked in the session, and the
    queued inputs run on it.

--timeout bounds the drain (default 15 min) or the chat/watch; --interval is
the update poll (at least 0.5 s); --history the earlier updates shown (0-100).
The owner login is read from a root-only file, sent only to the loopback API,
never printed, logged or put on argv; the browser session is deleted on exit.
File paths default to the deployment's; ORKESTR_V2_ADAPTER_CONFIG,
ORKESTR_V2_OWNER_CREDENTIALS, ORKESTR_V2_NATIVE_ATTACH_CONFIG,
ORKESTR_V2_ORIGIN and ORKESTR_V2_API_BASE override them, the path options
override those. Exit status: 0 done (also when the provider exits non-zero),
1 error (the message starts with its code), 128+N after signal N.
"""
import argparse
import contextlib
import errno
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import threading
import time
import uuid


def _sibling(name):
    module = sys.modules.get(name)
    if module is None:
        spec = importlib.util.spec_from_file_location(name, Path(__file__).resolve().with_name(f'{name}.py'))
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        spec.loader.exec_module(module)
    return module


SESSION = _sibling('native_attach_session')
HOLD = _sibling('native_attach_hold')
CHAT = _sibling('native_attach_chat')
AttachError, UNDEFINED = SESSION.AttachError, SESSION.UNDEFINED
prop, clean, js_text, js_truthy = SESSION.prop, SESSION.clean, SESSION.js_text, SESSION.js_truthy

NATIVE_FEATURE = 'native_attach_hold_v1'
ACTIVE_PHASES = frozenset({'queued', 'starting', 'running', 'cancel_requested', 'stopping'})
DRAIN_POLL_MS = 3000
DEFAULT_DRAIN_TIMEOUT_MS = 15 * 60_000
GIVE_UP_MS = 60_000
# While the server is down and the hold record still renews, nothing can run:
# allow longer, so a short outage never kills the provider mid-write.
SERVER_DOWN_GRACE_MS = 5 * 60_000
MAX_HOLD_AGE_MS = 8 * 3600_000
AGE_WARN_MS = 10 * 60_000
AGE_CLOSE_MS = 60_000
KILL_GRACE_MS = 5000
NATIVE_TTY = 'opening the native session needs an interactive terminal; use --print to inspect'
CHAT_TTY = 'sending as the owner needs an interactive terminal; use --read-only to watch or --print to inspect'
DURATION = re.compile(r'(\d+(?:\.\d+)?)(ms|s|sec|secs|second|seconds|m|min|mins|minute|minutes|h|hr|hrs|hour|hours)')


class AttachSignal(BaseException):
    """SIGTERM/SIGHUP/SIGINT ending the run. A BaseException, so no `except Exception` around a
    server call or a file read can swallow it: the run always unwinds through its finally paths."""

    code = 'v2_attach_signalled'

    def __init__(self, signum):
        super().__init__(f'v2_attach_signalled: received {signal.Signals(signum).name}; the hold, if any, is released')
        self.signum = signum


def now_ms():
    return int(time.time() * 1000)


def run_command(argv, timeout=None):
    """(status, stdout, stderr); status None when the command could not run or timed out."""
    try:
        done = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              timeout=timeout, check=False)
    except subprocess.TimeoutExpired as timed_out:
        return None, '', (timed_out.stderr or b'').decode('utf-8', 'replace')
    except OSError:
        return None, '', ''
    return done.returncode, done.stdout.decode('utf-8', 'replace'), done.stderr.decode('utf-8', 'replace')


def service_pid(unit, run=run_command):
    if not unit:
        return 0
    status, stdout, _ = run(['systemctl', 'show', '-p', 'MainPID', '--value', unit], None)
    if status != 0:
        return 0
    number = SESSION.js_number(stdout.strip())
    return number if js_truthy(number) else 0


class Context:
    """Process inputs and effects; tests replace any of them."""

    def __init__(self, **overrides):
        self.env = os.environ
        self.stdin, self.stdout, self.stderr = sys.stdin, sys.stdout, sys.stderr
        self.uid = os.getuid()
        self.pid = os.getpid()
        self.request = SESSION.http_request
        self.read_file = SESSION.read_text
        self.run = run_command
        self.spawn = subprocess.Popen
        self.kill = os.kill
        self.sleep = lambda ms: time.sleep(ms / 1000)
        self.now = now_ms
        self.poll_wait = lambda event, ms: event.wait(ms / 1000)
        self.proc_root = '/proc'
        self.renew_ms, self.give_up_ms = HOLD.RENEW_MS, GIVE_UP_MS
        self.server_down_grace_ms, self.kill_grace_ms = SERVER_DOWN_GRACE_MS, KILL_GRACE_MS
        self.read_native_session = lambda database, conversation: HOLD.read_native_session(database, conversation, self.run)
        self.service_pid = lambda unit: service_pid(unit, self.run)
        for key, value in overrides.items():
            setattr(self, key, value)


@contextlib.contextmanager
def signal_handlers(handler, signums):
    """Installs handler for signums while the block runs (main thread only)."""
    if threading.current_thread() is not threading.main_thread():
        yield
        return
    previous = {signum: signal.signal(signum, handler) for signum in signums}
    try:
        yield
    finally:
        for signum, old in previous.items():
            signal.signal(signum, old if old is not None else signal.SIG_DFL)


def _raise_signal(signum, frame):
    raise AttachSignal(signum)


def read_json(session, path):
    response = SESSION.try_call(session, 'GET', path)
    return (response.status, response.json) if response else (0, None)


def v2_activity(session, target):
    """Whether the server currently does anything on the conversation, as it reports."""
    base = SESSION.conversation_path(target)
    execution_status, execution = read_json(session, f'{base}/execution')
    window_status, window = read_json(session, f'{base}/window')
    hold_status, hold = read_json(session, f'{base}/native-attach')
    phase = (clean(prop(execution, 'phase')) or 'idle') if execution_status == 200 else 'idle'
    held = hold_status == 200 and prop(hold, 'held') is True
    return {
        'phase': phase,
        'run_id': SESSION.js_or(prop(execution, 'run_id'), None),
        'execution': execution if js_truthy(execution) else {},
        'window_state': clean(prop(window, 'state')) if window_status == 200 else 'none',
        'held': held,
        # `native_idle` is authoritative: no unfinished window, no native process for the chat.
        'busy': not (held and prop(hold, 'native_idle') is True) or phase in ACTIVE_PHASES,
    }


def server_hold_view(session, target):
    """Does the server honour the hold now: `held` (with native_idle and the age
    deadline), `not_held` (feature gone, unconfigured or the hold not seen) or `unknown`."""
    health_status, health = read_json(session, '/api/v2/health')
    hold_status, hold = read_json(session, f"{SESSION.conversation_path(target)}/native-attach")
    view = {'state': 'unknown', 'native_idle': None, 'max_age_deadline_ms': None}
    features = prop(health, 'features')
    if health_status == 200 and not (isinstance(features, list) and NATIVE_FEATURE in features):
        return {**view, 'state': 'not_held'}
    if hold_status == 200:
        if prop(hold, 'held') is not True:
            return {**view, 'state': 'not_held'}
        idle, deadline = prop(hold, 'native_idle'), prop(hold, 'max_age_deadline_ms')
        return {'state': 'held', 'native_idle': idle if isinstance(idle, bool) else None,
                'max_age_deadline_ms': int(deadline) if SESSION.is_integer(deadline) else None}
    if hold_status == 404:
        return {**view, 'state': 'not_held'}
    return view


def guarded_stop(session, target, activity, emit):
    """The owner Stop, sent only once the server reports the hold: the run is cancelled
    without the stop boundary, so queued inputs still run afterwards."""
    status = activity['execution']
    run_id = prop(status, 'run_id')
    if not js_truthy(run_id):
        return
    body = {'run_id': run_id}
    revision = prop(status, 'revision')
    if revision is None or revision is UNDEFINED:
        revision = prop(status, 'conversation_revision')
    if revision is not UNDEFINED:
        body['expected_revision'] = revision
    body['request_key'] = f'cli-attach-interrupt-{uuid.uuid4()}'
    if prop(status, 'control_revision') is not UNDEFINED:
        body['expected_control_revision'] = status['control_revision']
    response = SESSION.try_call(session, 'POST', SESSION.conversation_path(target, '/stop'), body)
    emit(f'Stopping V2 run {js_text(run_id)} (owner Stop during the hold; queued messages stay queued).\n'
         if response and response.status < 300 else
         f'Owner Stop refused (HTTP {response.status if response else 0}); waiting for the run to finish instead.\n')


def _failure_reason(error):
    if isinstance(error, (AttachError, AttachSignal)):
        return error.code
    if isinstance(error, OSError) and error.errno in errno.errorcode:
        return errno.errorcode[error.errno]
    return 'failed'


def _seconds(ms):
    return int(ms / 1000 + 0.5)


class NativeAttach:
    """Hold, drain, open and hand back one conversation's native session."""

    def __init__(self, target, session, ctx, native, launch, config, gid, takeover, interrupt):
        self.target, self.session, self.ctx = target, session, ctx
        self.native, self.launch, self.config, self.gid = native, launch, config, gid
        self.takeover, self.interrupt = takeover, interrupt
        self.record = self.child = self.force_at = None
        self.released = self.opened = self.closing = self.quiet = self.age_warned = False
        self.renewed_at = self.confirmed_at = self.age_deadline = 0

    def emit(self, text):
        self.ctx.stderr.write(text)
        self.ctx.stderr.flush()

    def on_signal(self, signum, frame):
        if self.quiet:
            return
        if self.child is not None:
            # SIGINT reaches the provider from the terminal itself; SIGTERM/SIGHUP are passed on.
            if signum != signal.SIGINT:
                with contextlib.suppress(Exception):
                    self.child.send_signal(signum)
            return
        raise AttachSignal(signum)

    def renew(self):
        return HOLD.renew_hold(self.config['hold_dir'], self.record, self.ctx.now, self.gid)

    def release(self, reason, extra=None):
        if self.released or self.record is None:
            return
        self.released = self.quiet = True
        try:
            HOLD.release_hold(self.config['hold_dir'], self.record, self.ctx.now, self.gid,
                              audit_log=self.config['audit_log'], reason=reason, opened=self.opened,
                              extra={'thread_id': None, **(extra or {})})
        finally:
            self.quiet = False

    def run(self, timeout_ms):
        ctx, conversation = self.ctx, self.target['conversation_id']
        with signal_handlers(self.on_signal, (signal.SIGTERM, signal.SIGHUP, signal.SIGINT)):
            self.record = HOLD.acquire_hold(
                self.config['hold_dir'], self.native, conversation, ctx.now, ctx.sleep, gid=self.gid,
                kill=ctx.kill, takeover=self.takeover, self_pid=ctx.pid,
                is_attach=lambda pid: HOLD.is_attach_process(pid, ctx.proc_root))
            try:
                self.drain(timeout_ms)
                self.refuse_strangers()
                hold = HOLD.read_hold(self.config['hold_dir'], conversation, ctx.now())
                if not hold or not hold['live'] or hold.get('holder_pid') != self.record['holder_pid']:
                    raise AttachError('v2_native_hold_lost', 'the hold was taken over before the session opened')
                self.emit(f"Opening the {self.native['provider']} session {self.native['nativeSessionId']} of "
                          f"{conversation}: V2's own native session, as V2's executor in V2's file namespace, "
                          "without the orkestr_managed tools. V2 queues the chat's messages until you leave; "
                          'exit the session to hand back.\n')
                started_at = ctx.now()
                code = self.open()
                self.release('exited', {'exit_code': code, 'opened_at_ms': started_at})
                self.emit(f'Handed back to V2 at {SESSION.iso_ms(ctx.now())}. '
                          'Queued messages for this chat now run on the same session.\n')
                return 0
            except BaseException as error:
                self.release(_failure_reason(error))
                raise

    def drain(self, timeout_ms):
        """From here on the server queues the chat's inputs; wait until it is idle."""
        ctx = self.ctx
        deadline = ctx.now() + (timeout_ms or DEFAULT_DRAIN_TIMEOUT_MS)
        stopped, last = False, ''
        while True:
            activity = v2_activity(self.session, self.target)
            if activity['held'] and not activity['busy']:
                return
            line = (f"V2 is still working on this chat ({activity['phase']}, window {activity['window_state']}); "
                    'waiting for it to finish...' if activity['held'] else 'Waiting for V2 to confirm the hold...')
            if line != last:
                self.emit(f'{line}\n')
            last = line
            if self.interrupt and activity['held'] and activity['run_id'] and not stopped:
                stopped = True
                guarded_stop(self.session, self.target, activity, self.emit)
            if ctx.now() >= deadline:
                raise AttachError('v2_native_attach_timeout',
                                  'V2 did not become idle in time; nothing was opened, the hold is released')
            self.renew()
            ctx.sleep(DRAIN_POLL_MS)

    def refuse_strangers(self):
        """The server is idle, so a process still naming the session (after a short
        grace for a finished run's provider) is another terminal."""
        ctx, native = self.ctx, self.native
        strangers = []
        for _ in range(5):
            strangers = HOLD.processes_naming(native['nativeSessionId'], ctx.proc_root, ctx.pid)
            if not strangers:
                break
            ctx.sleep(1000)
        if strangers and not self.takeover:
            listed = ', '.join(f"pid {process['pid']} {process['command']}" for process in strangers)
            raise AttachError('v2_native_open_elsewhere',
                              f"the {native['provider']} session {native['nativeSessionId']} is open in another "
                              f'process ({listed}); rerun with --takeover to close it')
        for process in strangers:
            with contextlib.suppress(Exception):
                ctx.kill(process['pid'], signal.SIGTERM)

    def close(self, why):
        if self.closing or self.child is None:
            return
        self.closing = True
        self.emit(f'\n{why}; closing this terminal session so V2 stays the only writer.\n')
        with contextlib.suppress(Exception):
            self.child.send_signal(signal.SIGTERM)
        self.force_at = time.monotonic() + self.ctx.kill_grace_ms / 1000

    def tick(self):
        """Renew the record, then ask the server whether it still honours the hold.
        Any doubt ends the session, because the server may then resume it."""
        ctx = self.ctx
        try:
            if not self.renew():
                return self.close('The hold was taken over or removed')
            self.renewed_at = ctx.now()
        except Exception:
            # Storage briefly unwritable: keep going within the grace.
            if ctx.now() - self.renewed_at > ctx.give_up_ms:
                return self.close(f'The hold could not be renewed for {_seconds(ctx.give_up_ms)} s')
        view = server_hold_view(self.session, self.target)
        if view['state'] == 'not_held':
            return self.close('The V2 server does not report the hold any more '
                              '(rolled back, or configured without native attach)')
        if view['state'] == 'held':
            self.confirmed_at = ctx.now()
            if view['native_idle'] is False:
                return self.close('V2 reports its own window or native process for this chat while you are attached')
            if view['max_age_deadline_ms']:
                self.age_deadline = min(self.age_deadline, view['max_age_deadline_ms'])
        else:
            grace = ctx.server_down_grace_ms if ctx.now() - self.renewed_at <= 2 * ctx.renew_ms else ctx.give_up_ms
            if ctx.now() - self.confirmed_at > grace:
                return self.close(f'The V2 server could not confirm the hold for {_seconds(grace)} s')
        if ctx.now() >= self.age_deadline - AGE_CLOSE_MS:
            return self.close('The 8 h hold limit is reached; attach again to continue')
        if not self.age_warned and ctx.now() >= self.age_deadline - AGE_WARN_MS:
            self.age_warned = True
            self.emit(f'\nThis terminal session reaches the 8 h hold limit at {SESSION.iso_ms(self.age_deadline)}; '
                      'it will be closed 1 minute before. Attach again afterwards to continue.\n')

    def open(self):
        """Runs the provider TUI with the watchdog every renew_ms; returns its exit code."""
        ctx = self.ctx
        self.renewed_at = self.confirmed_at = ctx.now()
        self.age_deadline = self.record['acquired_at_ms'] + MAX_HOLD_AGE_MS
        for stream in (ctx.stdout, ctx.stderr):
            with contextlib.suppress(Exception):
                stream.flush()
        self.opened = True
        child = ctx.spawn([self.launch['command'], *self.launch['args']])
        self.child = child
        tick_s = ctx.renew_ms / 1000
        next_tick = time.monotonic() + tick_s
        try:
            while True:
                waits = [next_tick] + ([self.force_at] if self.force_at is not None else [])
                try:
                    code = child.wait(timeout=max(0.0, min(waits) - time.monotonic()))
                    break
                except subprocess.TimeoutExpired:
                    pass
                moment = time.monotonic()
                if self.force_at is not None and moment >= self.force_at:
                    self.force_at = None
                    with contextlib.suppress(Exception):
                        child.send_signal(signal.SIGKILL)
                if moment >= next_tick:
                    next_tick = moment + tick_s
                    if not self.closing:
                        try:
                            self.tick()
                        except Exception as error:
                            self.close(f'The hold watchdog failed ({error})')
        except BaseException:
            self.stop_child()
            raise
        return code if code >= 0 else 128

    def stop_child(self):
        with contextlib.suppress(Exception):
            if self.child.poll() is None:
                self.child.send_signal(signal.SIGTERM)
                try:
                    self.child.wait(timeout=self.ctx.kill_grace_ms / 1000)
                except subprocess.TimeoutExpired:
                    self.child.send_signal(signal.SIGKILL)


def run_native_attach(target, session, agent, ctx, takeover=False, interrupt=False, timeout_ms=0, source_commit=''):
    conversation = target['conversation_id']
    if ctx.uid != 0:
        raise AttachError('v2_attach_root_required', 'opening a V2 native session needs root: sudo orkestr attach ...')
    if not ctx.stdin.isatty():
        raise AttachError('v2_attach_tty_required', NATIVE_TTY)
    config = HOLD.native_attach_config(ctx.env, ctx.read_file)
    if config.get('error') or not config.get('core_db') or not config.get('hold_dir') or not config.get('plan'):
        raise AttachError('v2_native_attach_unavailable', f"native attach is not configured ({config['file']})")
    native = ctx.read_native_session(config['core_db'], conversation)
    if not native or not native.get('nativeSessionId'):
        raise AttachError('v2_native_attach_unavailable', 'V2 has no native Deep session for this chat yet')
    plan = HOLD.read_selected_plan(config, source_commit, ctx.read_file)
    launch = HOLD.build_native_launch(plan, native, conversation,
                                      {'model': agent['model'], 'reasoning_effort': agent['reasoning_effort']},
                                      ctx.service_pid(config['namespace_unit']), ctx.env, ctx.read_file)
    gid = HOLD.group_id(config['hold_group'], ctx.read_file)
    return NativeAttach(target, session, ctx, native, launch, config, gid, takeover, interrupt).run(timeout_ms)


def run_attach(target, ctx, options):
    """Open the native session (default), describe it (--print/--json), watch
    (--read-only) or chat as the owner through the server (--chat)."""
    native_mode = not (options.print or options.json or options.read_only or options.chat)
    if (options.chat or native_mode) and not ctx.stdin.isatty():
        raise AttachError('v2_attach_tty_required', NATIVE_TTY if native_mode else CHAT_TTY)
    session = SESSION.OwnerSession(target['config'], SESSION.read_owner_login(target['config'], ctx.read_file),
                                   request=ctx.request)
    try:
        agent = SESSION.describe_agent(session, target)
        health = SESSION.try_call(session, 'GET', '/api/v2/health') if options.print or options.json or native_mode else None
        commit = prop(health.json, 'build', 'source_commit') if health else UNDEFINED
        source_commit = commit if js_truthy(commit) else ''
        features = prop(health.json, 'features') if health else UNDEFINED
        hold_supported = isinstance(features, list) and NATIVE_FEATURE in features
        if native_mode:
            if not hold_supported:
                native = HOLD.describe_native_target(target, ctx, source_commit)
                what = (f"the {native['provider']} session {native['nativeSessionId']}" if native['available']
                        else 'the native session')
                raise AttachError('v2_native_attach_unavailable',
                                  f'opening {what} needs the V2 native-attach hold, which this V2 server does not offer '
                                  f"yet; for now: orkestr attach --conversation {target['conversation_id']} --chat "
                                  '(owner messages through V2) or --read-only')
            return run_native_attach(target, session, agent, ctx, options.takeover, options.interrupt,
                                     options.timeout_ms, source_commit)
        if options.print or options.json:
            native = {**HOLD.describe_native_target(target, ctx, source_commit), 'holdSupported': hold_supported}
            summary = SESSION.target_summary(target, agent)
            if options.json:
                payload = SESSION.js_json({'ok': True, **summary, 'native': native})
                ctx.stdout.write(json.dumps(payload, indent=2, ensure_ascii=False) + '\n')
            else:
                ctx.stdout.write(SESSION.format_target_line(summary))
                ctx.stdout.write(HOLD.format_native_line(native))
            ctx.stdout.flush()
            return 0
        return CHAT.run_chat(target, session, agent, ctx, read_only=options.read_only, interval_ms=options.interval_ms,
                             timeout_ms=options.timeout_ms, history=options.history)
    finally:
        session.close()


def parse_duration_ms(value):
    """Seconds as a plain number, or a number with a unit (ms, s, m, h ...); 0 when unreadable."""
    text = clean(value).lower()
    if not text:
        return 0
    if SESSION.NUMERIC.fullmatch(text) and math.isfinite(float(text)):
        return max(0, math.floor(float(text) * 1000))
    match = DURATION.fullmatch(text)
    if not match:
        return 0
    amount, unit = float(match.group(1)), match.group(2)
    if unit == 'ms':
        return int(amount)
    if unit.startswith('s'):
        return int(amount * 1000)
    if unit.startswith('m'):
        return int(amount * 60_000)
    return int(amount * 3_600_000)


def parse_history(value):
    match = re.match(r'\s*([+-]?\d+)', value or '')
    if not match:
        return 1
    count = int(match.group(1))
    return min(count, 100) if count >= 0 else 1


class _Parser(argparse.ArgumentParser):
    def error(self, message):
        raise AttachError('v2_attach_usage', message)


def build_parser():
    parser = _Parser(prog='native_attach.py', add_help=False, allow_abbrev=False,
                     description=__doc__.split('\n', 1)[0], formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('-h', '--help', action='store_true')
    parser.add_argument('--conversation', default='', metavar='UUID')
    parser.add_argument('--print', action='store_true')
    parser.add_argument('--json', action='store_true')
    parser.add_argument('--read-only', action='store_true')
    parser.add_argument('--chat', '--owner-chat', dest='chat', action='store_true')
    parser.add_argument('--takeover', action='store_true')
    parser.add_argument('--interrupt', action='store_true')
    parser.add_argument('--interval', default='', metavar='SECONDS')
    parser.add_argument('--timeout', default='', metavar='DURATION')
    parser.add_argument('--history', default='', metavar='N')
    parser.add_argument('--adapter-config', default='', metavar='PATH')
    parser.add_argument('--owner-credentials', default='', metavar='PATH')
    parser.add_argument('--native-config', default='', metavar='PATH')
    return parser


def main(argv=None, ctx=None):
    ctx = ctx if ctx is not None else Context()
    try:
        parser = build_parser()
        options = parser.parse_args(sys.argv[1:] if argv is None else argv)
        if options.help:
            ctx.stdout.write(parser.format_help() + '\n' + __doc__)
            return 0
        options.interval_ms = parse_duration_ms(options.interval)
        options.timeout_ms = parse_duration_ms(options.timeout)
        options.history = parse_history(options.history)
        env = dict(ctx.env)
        for flag, key in (('adapter_config', 'ORKESTR_V2_ADAPTER_CONFIG'),
                          ('owner_credentials', 'ORKESTR_V2_OWNER_CREDENTIALS'),
                          ('native_config', 'ORKESTR_V2_NATIVE_ATTACH_CONFIG')):
            if getattr(options, flag):
                env[key] = getattr(options, flag)
        ctx.env = env
        # SIGTERM/SIGHUP end the run through the finally paths: hold released, session deleted.
        with signal_handlers(_raise_signal, (signal.SIGTERM, signal.SIGHUP)):
            target = SESSION.resolve_target(options.conversation, env, ctx.read_file)
            return run_attach(target, ctx, options)
    except AttachSignal as error:
        ctx.stderr.write(f'{error}\n')
        return 128 + error.signum
    except KeyboardInterrupt:
        ctx.stderr.write('\n')
        return 130
    except Exception as error:
        ctx.stderr.write(f'{str(error) or type(error).__name__}\n')
        return 1
    finally:
        with contextlib.suppress(Exception):
            ctx.stderr.flush()


if __name__ == '__main__':
    sys.exit(main())
