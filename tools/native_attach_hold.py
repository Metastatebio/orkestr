"""Native-attach hold records, the native session behind a conversation, and its launch.

The hold `<hold_dir>/<conversation>.json` tells the server that the owner's
terminal holds the conversation's native provider session until
`expires_at_ms`: while it is valid the server opens and joins no window and
starts no Deep run for the conversation; incoming work queues and runs on the
same session after the record is removed or expires. Records are root-owned,
group-readable through the server's runtime group, never writable, one link.
The terminal renews its record every RENEW_MS, so a dead terminal releases
within TTL_MS. `<conversation>.ended.json` tells the first run afterwards that
the owner worked in the session; every hold is appended to the audit log.

The native session (a Claude Code session or Codex thread) is read from
Core's database with the sqlite3 command line, read-only. The launch enters
the service's mount namespace as its executor user under no_new_privs and
runs the provider's own TUI resume:
  claude: <executable> --resume <session> --dangerously-skip-permissions --settings <first-run choices>
  codex:  <release>/package/native --dangerously-bypass-approvals-and-sandbox resume <thread>
Environment file values are passed to the launch only, never printed.
"""
import importlib.util
import json
import os
from pathlib import Path
import re
import signal
import sys


def _sibling(name):
    module = sys.modules.get(name)
    if module is None:
        spec = importlib.util.spec_from_file_location(name, Path(__file__).resolve().with_name(f'{name}.py'))
        module = importlib.util.module_from_spec(spec)
        sys.modules[name] = module
        spec.loader.exec_module(module)
    return module


SESSION = _sibling('native_attach_session')
AttachError, UNDEFINED = SESSION.AttachError, SESSION.UNDEFINED
prop, clean, js_text, js_truthy, js_or = SESSION.prop, SESSION.clean, SESSION.js_text, SESSION.js_truthy, SESSION.js_or

HOLD_FORMAT = 'orkestr-native-attach-hold-v1'
ENDED_FORMAT = 'orkestr-native-attach-ended-v1'
TTL_MS = 120_000
RENEW_MS = 15_000
RENEWAL_GRACE_MS = 5 * 60_000
MAX_HOLD_AGE_MS = 8 * 60 * 60_000
TAKEOVER_WAIT_MS = 10_000
DEFAULT_NATIVE_CONFIG = '/etc/orkestr/v2-native-attach.json'
LOWER_UUID = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
ACTIVE_RUN_STATES = frozenset({'starting', 'running', 'cancel_requested'})
INTERACTIVE_SETTINGS = ('{"theme":"dark","skipDangerousModePermissionPrompt":true,'
                        '"env":{"DISABLE_AUTOUPDATER":"1","DISABLE_UPDATES":"1"}}')
TERMINAL_KEYS = ('TERM', 'COLORTERM', 'TERM_PROGRAM', 'LC_TERMINAL', 'COLUMNS', 'LINES')
EFFORTS = ('low', 'medium', 'high', 'max')
ENV_LINE = re.compile(r'\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)=([^\n\r\u2028\u2029]*)')
ATTACH_SCRIPTS = ('native_attach.py',)


def write_atomic(path, value, gid=None):
    """Root-owned, group-readable by `gid` when given, never writable, one link."""
    directory, name = os.path.split(path)
    temporary = os.path.join(directory, f'.{name}.{os.getpid()}.tmp')
    data = (json.dumps(value, separators=(',', ':'), ensure_ascii=False) + '\n').encode()
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'wb') as handle:
        handle.write(data)
    if isinstance(gid, int):
        os.chown(temporary, 0, gid)
    os.chmod(temporary, 0o440 if isinstance(gid, int) else 0o400)
    os.replace(temporary, path)


def hold_paths(directory, conversation_id):
    if not isinstance(conversation_id, str) or not LOWER_UUID.fullmatch(conversation_id):
        raise AttachError('v2_native_hold_invalid', 'conversation id is not a lowercase UUID')
    return (os.path.join(directory, f'{conversation_id}.json'),
            os.path.join(directory, f'{conversation_id}.ended.json'))


def read_hold(directory, conversation_id, now):
    hold, _ = hold_paths(directory, conversation_id)
    try:
        value = SESSION.parse_json(SESSION.read_text(hold))
    except (OSError, ValueError, RecursionError):
        return None
    if prop(value, 'format') != HOLD_FORMAT or prop(value, 'conversation_id') != conversation_id:
        return None
    expires, renewed = value.get('expires_at_ms'), value.get('renewed_at_ms')
    live = (SESSION.is_finite_number(expires) and SESSION.is_finite_number(renewed)
            and now < min(expires, renewed + RENEWAL_GRACE_MS))
    return {**value, 'live': live}


def pid_alive(pid, kill=os.kill):
    if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 1:
        return False
    try:
        kill(pid, 0)
        return True
    except PermissionError:
        return True
    except (OSError, ValueError):
        return False


def _proc_argv(proc_root, pid):
    with open(f'{proc_root}/{pid}/cmdline', 'rb') as handle:
        return [arg for arg in handle.read().decode('utf-8', 'replace').split('\0') if arg]


def is_attach_process(pid, proc_root='/proc'):
    """Whether pid is an attach client run by root: the CLI's `attach` command or
    this tool. A recycled pid is not."""
    try:
        argv = _proc_argv(proc_root, pid)
        status = SESSION.read_text(f'{proc_root}/{pid}/status')
    except OSError:
        return False
    match = re.search(r'^Uid:\s+(\d+)', status, re.MULTILINE)
    cli = any(arg.endswith('orkestr-oss.js') for arg in argv) and 'attach' in argv
    tool = any(arg.endswith(script) for arg in argv for script in ATTACH_SCRIPTS)
    return bool(match) and match.group(1) == '0' and (cli or tool)


def write_interval(directory, record, gid, released_at=None):
    conversation = record['conversation_id']
    start = record['acquired_at_ms']
    expires = min(record['expires_at_ms'], record['renewed_at_ms'] + RENEWAL_GRACE_MS,
                  start + MAX_HOLD_AGE_MS)
    value = {'conversation_id': conversation, 'started_ms': start, 'expires_ms': expires,
             'released_ms': min(expires, max(start, released_at)) if released_at is not None else None}
    write_atomic(os.path.join(directory, f'{conversation}.hold-{start}.json'), value, gid)


def acquire_hold(directory, native, conversation_id, now, sleep, gid=None, kill=os.kill, takeover=False,
                 self_pid=None, is_attach=is_attach_process):
    """Creates the hold. Refuses while another live terminal holds it, unless takeover,
    which signals that terminal to hand back first. A record whose holder is no attach
    process any more (dead or recycled pid) is stale."""
    self_pid = os.getpid() if self_pid is None else self_pid
    if not os.path.exists(directory):
        os.makedirs(directory, mode=0o750, exist_ok=True)
        if isinstance(gid, int):
            os.chown(directory, 0, gid)
    existing = read_hold(directory, conversation_id, now())
    holder = existing.get('holder_pid') if existing else None
    if existing and existing['live'] and holder != self_pid and pid_alive(holder, kill) and is_attach(holder):
        if not takeover:
            raise AttachError('v2_native_attached_elsewhere',
                              f"this chat's {js_text(existing.get('provider', UNDEFINED))} session is already open "
                              f"in another terminal (pid {holder}, since {SESSION.iso_ms(existing.get('acquired_at_ms'))}); "
                              'rerun with --takeover to close it there')
        try:
            kill(holder, signal.SIGTERM)
        except Exception:
            pass
        deadline = now() + TAKEOVER_WAIT_MS
        while now() < deadline and pid_alive(holder, kill):
            sleep(200)
        if pid_alive(holder, kill):
            raise AttachError('v2_native_takeover_failed', f'pid {holder} did not hand back')
    at = now()
    record = {
        'format': HOLD_FORMAT,
        'conversation_id': conversation_id,
        'session_id': native['sessionId'],
        'native_session_id': native['nativeSessionId'],
        'provider': native['provider'],
        'binding_generation': native['generation'],
        'holder_pid': self_pid,
        'acquired_at_ms': at,
        'renewed_at_ms': at,
        'expires_at_ms': at + TTL_MS,
    }
    write_atomic(hold_paths(directory, conversation_id)[0], record, gid)
    write_interval(directory, record, gid)
    return record


def _ours(current, record):
    return (current is not None and current.get('holder_pid') == record['holder_pid']
            and current.get('acquired_at_ms') == record['acquired_at_ms'])


def renew_hold(directory, record, now, gid=None):
    """False when someone else's record (a takeover) or none is there: the hold is lost."""
    if not _ours(read_hold(directory, record['conversation_id'], now()), record):
        return False
    at = now()
    record.update(renewed_at_ms=at, expires_at_ms=at + TTL_MS)
    write_atomic(hold_paths(directory, record['conversation_id'])[0], record, gid)
    write_interval(directory, record, gid)
    return True


def release_hold(directory, record, now, gid=None, audit_log='', reason='exited', extra=None, opened=True):
    """Hands back: the ended record for the next run (only when a session was opened),
    the audit line, then the hold itself, only if it is still this terminal's."""
    at = now()
    hold, ended_path = hold_paths(directory, record['conversation_id'])
    ended = {
        'format': ENDED_FORMAT,
        'conversation_id': record['conversation_id'],
        'native_session_id': record['native_session_id'],
        'started_at_ms': record['acquired_at_ms'],
        'ended_at_ms': at,
        'reason': reason,
    }
    if opened:
        try:
            write_atomic(ended_path, ended, gid)
        except Exception:
            pass
    if audit_log:
        line = {**ended, 'opened': opened, 'provider': record['provider'], 'session_id': record['session_id'],
                'holder_pid': record['holder_pid'], **(extra or {})}
        try:
            descriptor = os.open(audit_log, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
            with os.fdopen(descriptor, 'ab') as handle:
                handle.write((json.dumps(line, separators=(',', ':'), ensure_ascii=False) + '\n').encode())
        except Exception:
            pass
    if _ours(read_hold(directory, record['conversation_id'], at), record):
        try:
            write_interval(directory, record, gid, released_at=at)
            os.unlink(hold)
        except OSError:
            pass
    return ended


def native_attach_config(env, read_file=SESSION.read_text):
    """Host config: core_db, plan (`{source12}` = live build), hold_dir, hold_group,
    namespace_unit (the unit whose mount namespace runs providers), audit_log."""
    path = clean(env.get('ORKESTR_V2_NATIVE_ATTACH_CONFIG')) or DEFAULT_NATIVE_CONFIG
    try:
        value = SESSION.read_private_json(path, 'V2 native attach config', read_file)
    except AttachError as error:
        return {'file': path, 'error': error.code}
    keys = ('core_db', 'plan', 'hold_dir', 'hold_group', 'namespace_unit', 'audit_log')
    return {'file': path, **{key: clean(value.get(key)) for key in keys}}


def group_id(name, read_file=SESSION.read_text):
    if not name:
        return None
    try:
        text = read_file('/etc/group')
    except OSError:
        return None
    for entry in text.split('\n'):
        parts = entry.split(':')
        if parts[0] == name:
            try:
                return int(parts[2])
            except (IndexError, ValueError):
                return None
    return None


def read_selected_plan(config, source_commit, read_file=SESSION.read_text):
    commit = clean(source_commit)
    if not config.get('plan') or not commit:
        return None
    try:
        return SESSION.read_private_json(config['plan'].replace('{source12}', commit[:12], 1), 'V2 selected plan',
                                         read_file)
    except Exception:
        return None


def sqlite_rows(database, sql, run):
    status, stdout, stderr = run(['sqlite3', '-readonly', '-json', f'file:{database}?mode=ro', sql], 15)
    if status != 0:
        first = clean(stderr).split('\n')[0]
        raise RuntimeError(f"core_read_failed: {first or f'exit {js_text(status)}'}")
    text = clean(stdout)
    return SESSION.parse_json(text) if text else []


def _generation(value):
    number = SESSION.js_number(value)
    return number if SESSION.is_finite_number(number) else None


def read_native_session(core_db, conversation_id, run):
    """Core's current Deep session for the conversation and its latest runs."""
    if not isinstance(conversation_id, str) or not SESSION.UUID.fullmatch(conversation_id):
        raise RuntimeError('conversation id is not a UUID')
    conversation = conversation_id.lower()
    rows = sqlite_rows(core_db, "SELECT id, provider_kind, native_session_id, generation, state FROM session_bindings "
                       f"WHERE conversation_id='{conversation}' AND role='deep' AND deep_slot=0 AND state<>'retired' "
                       'ORDER BY rowid DESC LIMIT 1', run)
    binding = rows[0] if rows else None
    if not isinstance(binding, dict):
        return None
    if not SESSION.is_uuid(binding.get('id')):
        raise RuntimeError('core session id is not a UUID')
    native_id = clean(binding.get('native_session_id'))
    same_native = f" OR native_session_id='{native_id.lower()}'" if SESSION.UUID.fullmatch(native_id) else ''
    runs = sqlite_rows(core_db, 'SELECT id, state, binding_generation, role FROM production_runs '
                       f"WHERE conversation_id='{conversation}' AND (session_id='{js_text(binding['id']).lower()}'"
                       f'{same_native}) ORDER BY rowid DESC LIMIT 5', run)
    runs = [row for row in runs if isinstance(row, dict)]
    latest = runs[0] if runs else None
    return {
        'sessionId': binding['id'],
        'provider': clean(binding.get('provider_kind')),
        'nativeSessionId': native_id or None,
        'generation': _generation(binding.get('generation')),
        'state': clean(binding.get('state')),
        'latestRun': ({'id': latest.get('id'), 'state': latest.get('state'),
                       'generation': _generation(latest.get('binding_generation'))} if latest else None),
        'activeRuns': [{'id': row.get('id'), 'state': row.get('state'), 'role': row.get('role')}
                       for row in runs if clean(row.get('state')) in ACTIVE_RUN_STATES],
    }


def _executor_value(plan, primary, fallback):
    value = prop(plan, primary)
    return prop(plan, fallback) if value is None or value is UNDEFINED else value


def passwd_name(uid, read_file=SESSION.read_text):
    key = js_text(uid)
    try:
        text = read_file('/etc/passwd')
    except OSError:
        return key
    for entry in text.split('\n'):
        parts = entry.split(':')
        if len(parts) > 2 and parts[2] == key:
            return parts[0]
    return key


def _codex_binary(plan):
    output = prop(plan, 'output')
    return f"{js_text(output).rstrip('/')}/package/native" if js_truthy(output) else prop(plan, 'native')


def native_launch(plan, conversation_id, native, read_file=SESSION.read_text):
    """How the server launches this provider for this conversation, for --print/--json."""
    if plan is None or not js_truthy(prop(native, 'nativeSessionId')):
        return None
    user = passwd_name(_executor_value(plan, 'executor_uid', 'uid'), read_file)
    session = native['nativeSessionId']
    if native.get('provider') == 'claude' and js_truthy(prop(plan, 'claude')):
        claude = plan['claude']
        return {
            'user': user,
            'cwd': prop(claude, 'workspace'),
            'env': {'HOME': prop(claude, 'home'), 'TMPDIR': prop(claude, 'temporary'),
                    'CLAUDE_CONFIG_DIR': prop(claude, 'account')},
            'argv': [prop(claude, 'executable'), '--resume', session, '--dangerously-skip-permissions'],
        }
    if native.get('provider') == 'codex':
        environment = js_or(prop(plan, 'managed_host', 'environment'), {})
        return {
            'user': user,
            'cwd': js_or(prop(plan, 'conversation_workspaces', conversation_id, 'path'), prop(plan, 'workspace')),
            'env': {'HOME': prop(environment, 'HOME'), 'CODEX_HOME': prop(environment, 'CODEX_HOME')},
            'argv': [_codex_binary(plan), '--dangerously-bypass-approvals-and-sandbox', 'resume', session],
        }
    return None


def processes_naming(native_id, proc_root='/proc', self_pid=None):
    """Local processes naming the native session id (a provider run or a manual resume)."""
    if not native_id:
        return []
    self_pid = os.getpid() if self_pid is None else self_pid
    try:
        pids = sorted(name for name in os.listdir(proc_root) if name.isdigit() and name.isascii())
    except OSError:
        pids = []
    found = []
    for pid in pids:
        if int(pid) == self_pid:
            continue
        try:
            argv = _proc_argv(proc_root, pid)
        except OSError:
            continue
        if native_id in argv:
            found.append({'pid': int(pid), 'command': os.path.basename(argv[0]) if argv else ''})
    return found


def describe_native_target(target, ctx, source_commit=''):
    """The native session, its launch, and whether it is in use now. Nothing is written."""
    conversation = target['conversation_id']
    config = native_attach_config(ctx.env, ctx.read_file)
    if config.get('error') or not config.get('core_db'):
        return {'available': False,
                'reason': f"native target not configured ({config['file']}: {config.get('error') or 'no core_db'})"}
    try:
        native = ctx.read_native_session(config['core_db'], conversation)
    except Exception as error:
        return {'available': False, 'reason': str(error)}
    if not native:
        return {'available': False, 'reason': 'V2 has no Deep session for this conversation yet'}
    launch = None
    plan = read_selected_plan(config, source_commit, ctx.read_file)
    if plan is not None:
        try:
            launch = native_launch(plan, conversation, native, ctx.read_file)
        except Exception:
            launch = None
    processes = processes_naming(native.get('nativeSessionId'), ctx.proc_root, ctx.pid)
    hold = None
    if config['hold_dir']:
        record = read_hold(config['hold_dir'], conversation, ctx.now())
        if record and record['live']:
            hold = {'holderPid': record.get('holder_pid'), 'acquiredAtMs': record.get('acquired_at_ms'),
                    'expiresAtMs': record.get('expires_at_ms')}
    in_use = ([f"v2-run {js_text(run.get('id'))} ({js_text(run.get('state'))})" for run in native.get('activeRuns') or []]
              + [f"pid {process['pid']} ({process['command']})" for process in processes]
              + ([f"terminal hold pid {js_text(hold['holderPid'])}"] if hold else []))
    return {'available': True, **native, 'launch': launch, 'inUse': in_use, 'hold': hold}


def _join_argv(argv):
    return ' '.join('' if arg is None or arg is UNDEFINED else js_text(arg) for arg in argv)


def format_native_line(native):
    if not native['available']:
        return f"v2-native unavailable: {native['reason']}\n"
    launch, latest, in_use = native.get('launch'), native.get('latestRun'), native.get('inUse') or []
    supported = native.get('holdSupported', UNDEFINED)
    fields = [
        f"v2-native provider={native['provider']}",
        f"session={native.get('nativeSessionId') or 'none'}",
        f"binding={js_text(native.get('sessionId'))}/g{js_text(native.get('generation'))}",
        f"state={native.get('state')}",
        f"latest_run={js_text(latest.get('id'))}({js_text(latest.get('state'))})" if latest else '',
        f"in_use={json.dumps('; '.join(in_use), ensure_ascii=False) if in_use else 'none'}",
        f"user={js_text(launch['user'])} cwd={js_text(launch['cwd'])}" if launch else '',
        f"command={json.dumps(_join_argv(launch['argv']), ensure_ascii=False)}" if launch else '',
        '' if supported is UNDEFINED else f"native_attach={'available' if supported else 'needs-v2-hold'}",
    ]
    return ' '.join(field for field in fields if field) + '\n'


def parse_environment_file(text):
    """KEY=VALUE lines; comments, blanks and CRLF lines are skipped. Values are never printed."""
    values = {}
    for line in js_text(js_or(text, '')).split('\n'):
        match = ENV_LINE.fullmatch(line)
        if not match:
            continue
        value = match.group(2).strip()
        if value and ((value[0] == '"' and value[-1] == '"') or (value[0] == "'" and value[-1] == "'")):
            value = value[1:-1]
        values[match.group(1)] = value
    return values


def _positive_int(value):
    return SESSION.is_integer(value) and value > 0


def build_native_launch(plan, native, conversation_id, settings, namespace_pid, env, read_file=SESSION.read_text):
    """The nsenter/setpriv/env argv opening one native session. `plan` is the deployment's
    selected plan, `settings` the conversation's settings (model, effort)."""
    if not js_truthy(plan) or not js_truthy(prop(native, 'nativeSessionId')):
        raise AttachError('v2_native_launch_unavailable', 'no selected plan or native session')
    if not isinstance(namespace_pid, int) or isinstance(namespace_pid, bool) or namespace_pid <= 1:
        raise AttachError('v2_native_launch_unavailable', 'V2 service is not running (no mount namespace to enter)')
    uid = SESSION.js_number(_executor_value(plan, 'executor_uid', 'uid'))
    gid = SESSION.js_number(_executor_value(plan, 'executor_gid', 'gid'))
    if not _positive_int(uid) or not _positive_int(gid):
        raise AttachError('v2_native_launch_unavailable', 'plan names no executor identity')
    uid, gid = int(uid), int(gid)
    terminal = {key: env[key] for key in TERMINAL_KEYS if env.get(key)}
    session = native['nativeSessionId']
    if native.get('provider') == 'claude':
        claude = js_or(prop(plan, 'claude'), {})
        if not all(js_truthy(prop(claude, key)) for key in ('executable', 'account', 'workspace')):
            raise AttachError('v2_native_launch_unavailable', 'plan names no Claude launch')
        cwd = claude['workspace']
        base = js_or(prop(claude, 'managed_host', 'environment'),
                     {'HOME': prop(claude, 'home'), 'TMPDIR': prop(claude, 'temporary'),
                      'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'})
        environment = dict(base) if isinstance(base, dict) else {}
        # The same as runs: no detached background task, and the pinned build is never updated from here.
        environment.update(CLAUDE_CONFIG_DIR=claude['account'], CLAUDE_CODE_DISABLE_BACKGROUND_TASKS='1',
                           DISABLE_AUTOUPDATER='1', DISABLE_UPDATES='1')
        model, effort = clean(prop(settings, 'model')), clean(prop(settings, 'reasoning_effort'))
        if model:
            environment['ANTHROPIC_MODEL'] = model
        if effort in EFFORTS:
            environment['CLAUDE_CODE_EFFORT_LEVEL'] = effort
        # First-run choices for this session only: no theme picker, no bypass-mode prompt.
        argv = [claude['executable'], '--resume', session, '--dangerously-skip-permissions',
                '--settings', INTERACTIVE_SETTINGS]
    elif native.get('provider') == 'codex':
        host = js_or(prop(plan, 'managed_host'), {})
        if not js_truthy(prop(plan, 'native')) or not js_truthy(prop(host, 'environment', 'CODEX_HOME')):
            raise AttachError('v2_native_launch_unavailable', 'plan names no Codex launch')
        cwd = js_or(prop(plan, 'conversation_workspaces', conversation_id, 'path'), prop(plan, 'workspace'))
        files = prop(host, 'environment_files')
        environment = {}
        for file in files if isinstance(files, list) else []:
            environment.update(parse_environment_file(read_file(js_text(file))))
        environment.update(host['environment'])
        # The release package's copy is the one the executor may run.
        argv = [_codex_binary(plan), '--dangerously-bypass-approvals-and-sandbox', 'resume', session]
    else:
        raise AttachError('v2_native_launch_unavailable', f"unknown provider {js_text(native.get('provider', UNDEFINED))}")
    if not js_truthy(cwd):
        raise AttachError('v2_native_launch_unavailable', 'plan names no workspace')
    merged = {**environment, **terminal}
    argv = [js_text(arg) for arg in argv]
    return {
        # cwd is resolved after entering the mount namespace (--wdns), never in the caller's.
        'command': 'nsenter',
        'args': ['--target', str(namespace_pid), '--mount', f'--wdns={js_text(cwd)}', '--',
                 'setpriv', f'--reuid={uid}', f'--regid={gid}', '--init-groups', '--no-new-privs', '--',
                 'env', '-i', *[f'{key}={js_text(value)}' for key, value in merged.items()], *argv],
        'describe': {'provider': native['provider'], 'session': session, 'uid': uid, 'gid': gid,
                     'cwd': js_text(cwd), 'argv': argv, 'envKeys': sorted(merged)},
    }
