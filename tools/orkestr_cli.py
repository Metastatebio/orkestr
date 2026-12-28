#!/usr/bin/env python3
"""Thin `orkestr` command line: one switch per Core surface, no state of its own.

  orkestr attach --conversation UUID [attach options]
        The owner's terminal on a chat's native provider session
        (native_attach.py, Core native-attach hold).
  orkestr whereiam <server option> --conversation UUID [--grant-file PATH]
        This chat's identity and the desks its desktop grant may use
        (the conversation's desktops endpoint).
  orkestr post <server option> --conversation UUID --credential-file PATH
               --author coordinator|operator|agent (--text TEXT | --text-file PATH | --stdin)
               [--label LABEL] [--request-key KEY]
        One assistant-side post from outside a run (the conversation's posts
        endpoint, machine Bearer from a private file).

<server option> is the Core base URL flag the grant-scoped tools share.
`whereiam` and `post` require the final Core origin and refuse HTTP redirects.
  orkestr desk ...    desktop_lease.py (the chat's desktop grant)
  orkestr timer ...   agent_timer.py (the chat's agent-timer grant)
  orkestr ask ...     thread_ask.py (the chat's thread-ask grant)
  orkestr routes      The command map below as JSON, for scripts and audits.

Every other command name the older CLI accepted is refused with exit 64 and
one JSON line on stderr naming its replacement (`code` is
`v1_cli_retired`). `sanitizer` has no Core counterpart and is refused with
exit 2 and `sanitizer_unavailable`, the exit code callers already treat as
"sanitizer unavailable, do not send". Nothing here reads deployment files,
tmux state or connector secrets; credentials come from private files or the
grant variables the delegated tools document, and are never printed.
"""
import json
import os
from pathlib import Path
import stat
import sys
import uuid
from urllib import error, parse, request

HERE = Path(__file__).resolve().parent
RETIRED_EXIT = 64
UNAVAILABLE_EXIT = 2
USAGE_EXIT = 2

# Switch -> delegated tool in this directory. Arguments pass through unchanged.
DELEGATES = {
    'attach': 'native_attach.py',
    'desk': 'desktop_lease.py',
    'timer': 'agent_timer.py',
    'ask': 'thread_ask.py',
}

# Older CLI command -> (V2 replacement, note). Aliases share one row.
RETIRED = {
    ('desktop', 'desktops'): ('orkestr desk', 'the chat desktop grant replaces owner-wide desk commands'),
    ('timers',): ('orkestr timer', 'agent timers of the running chat; owner timers in the web app'),
    ('send',): ('orkestr ask TARGET --text TEXT, or the web app composer', 'thread-to-thread asks use the thread-ask grant'),
    ('api-session', 'api'): ('orkestr post --conversation UUID', 'posts name the conversation; there is no cwd binding'),
    ('whatsapp', 'wa'): ('web app: New WhatsApp chat (POST /api/v2/whatsapp-chats)', 'chat creation and binding are Core requests'),
    ('create', 'thread', 'threads', 'worker', 'task-agent', 'task_agent'): ('web app conversations and workers', 'V2 conversations are created in Core'),
    ('list', 'status', 'instances', 'instance'): ('web app sidebar (GET /api/v2/sidebar)', ''),
    ('wake', 'sleep', 'reset', 'hard-reset', 'hard_reset', 'safe-reset', 'safe_reset', 'interrupt', 'switch'): ('web app Stop and settings', 'V2 runs are admitted by Core'),
    ('watch', 'watches'): ('web app live view (GET /api/v2/live)', ''),
    ('setup', 'setups', 'init', 'connect'): ('web app setup (GET /api/v2/setup)', ''),
    ('security',): ('web app sign-in (single sign-on)', 'browser pairing challenges are retired'),
    ('secret', 'secrets', 'vault'): ('orkestr-cred / web app Credentials page (GET /api/v2/credentials)', ''),
    ('mailboxes', 'mailbox'): ('mailbox capability', 'owned by the mailbox migration'),
    ('jobs', 'job', 'run'): ('agent timers and Core runs', 'V1 agent jobs are retired'),
    ('update', 'rollback', 'release-train', 'service', 'services', 'start', 'stop', 'restart', 'logs', 'serve'): ('the release train and host service control', 'not a chat operation'),
    ('doctor', 'settings', 'version', 'codex', 'jira', 'tenant-slice', 'tenant-slices', 'vm-slice', 'vm-slices'): ('web app status pages and host tools', ''),
}
UNAVAILABLE = {'sanitizer', 'sanitize'}


def command_map():
    """The legacy command map as plain data (also printed by `orkestr routes`)."""
    rows = [{'command': name, 'switch': name, 'tool': tool, 'status': 'v2'} for name, tool in DELEGATES.items()]
    rows += [{'command': name, 'switch': name, 'tool': None, 'status': 'v2'} for name in ('whereiam', 'whereami', 'post', 'routes')]
    for names, (replacement, note) in RETIRED.items():
        rows += [{'command': name, 'status': 'retired', 'replacement': replacement, 'note': note} for name in names]
    rows += [{'command': name, 'status': 'unavailable', 'replacement': None,
              'note': 'no V2 counterpart; callers must not send'} for name in sorted(UNAVAILABLE)]
    return rows


def retired_row(name):
    for names, row in RETIRED.items():
        if name in names:
            return row
    return None


class CliError(RuntimeError):
    def __init__(self, status, code):
        super().__init__(f'{status}:{code}')
        self.status, self.code = status, code


class CoreResponseProcessor(request.HTTPErrorProcessor):
    def http_response(self, req, response):
        # Reject the response before urllib interprets its Location header.
        if 300 <= response.status < 400:
            raise error.HTTPError(req.full_url, response.status, response.reason,
                                  response.headers, response)
        return super().http_response(req, response)

    https_response = http_response


def refuse(code, exit_code, **fields):
    print(json.dumps({'ok': False, 'code': code, **fields}, sort_keys=True), file=sys.stderr)
    return exit_code


def flag(argv, name):
    """Value of `--name VALUE` or `--name=VALUE`; None when absent."""
    for index, item in enumerate(argv):
        if item == name and index + 1 < len(argv):
            return argv[index + 1]
        if item.startswith(name + '='):
            return item.split('=', 1)[1]
    return None


def conversation_id(value):
    try:
        parsed = uuid.UUID(value or '')
    except ValueError:
        raise CliError(0, 'invalid_conversation') from None
    if parsed.int == 0 or str(parsed) != value:
        raise CliError(0, 'invalid_conversation')
    return value


def base_url(value):
    parsed = parse.urlsplit(value or '')
    if parsed.scheme not in {'http', 'https'} or not parsed.netloc or parsed.path not in {'', '/'}:
        raise CliError(0, 'invalid_base_url')
    return f'{parsed.scheme}://{parsed.netloc}'


def private_text(path, code):
    """Contents of a regular file only its owner can read; the value is never printed."""
    try:
        info = Path(path).lstat()
    except OSError:
        raise CliError(0, code) from None
    if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.getuid():
        raise CliError(0, code)
    return Path(path).read_text().strip()


def call(url, method, headers, body=None, timeout=30):
    data = None if body is None else json.dumps(body).encode()
    headers = {'Accept': 'application/json', **headers}
    if data is not None:
        headers['Content-Type'] = 'application/json'
    req = request.Request(url, data=data, method=method, headers=headers)
    try:
        with request.build_opener(CoreResponseProcessor()).open(req, timeout=timeout) as response:
            raw = response.read()
            status = response.status
    except error.HTTPError as failure:
        try:
            if 300 <= failure.code < 400:
                code = 'unexpected_redirect'
            else:
                code = str(json.loads(failure.read()).get('code') or 'http_error')[:64]
        except (ValueError, AttributeError):
            code = 'http_error'
        finally:
            failure.close()
        raise CliError(failure.code, code) from None
    except (error.URLError, OSError):
        raise CliError(0, 'unreachable') from None
    return status, (json.loads(raw) if raw else None)


def whereiam(argv, environ=os.environ):
    base = base_url(flag(argv, '--v2-url'))
    conversation = conversation_id(flag(argv, '--conversation'))
    grant_file = flag(argv, '--grant-file')
    grant = private_text(grant_file, 'grant_file_must_be_private') if grant_file else environ.get('ORKESTR_V2_DESKTOP_GRANT', '').strip()
    if len(grant) != 64 or any(c not in '0123456789abcdef' for c in grant):
        raise CliError(0, 'grant_missing_or_invalid')
    _, desks = call(f'{base}/api/v2/conversations/{conversation}/desktops', 'GET',
                    {'X-Orkestr-Desktop-Grant': grant})
    return {'conversation': conversation, 'desktops': desks}


def post_arguments(argv):
    text_sources = {'--text', '--text-file', '--stdin'}
    valid = text_sources | {'--v2-url', '--conversation', '--author', '--credential-file', '--request-key', '--label'}
    options = {}
    arguments = iter(argv)
    for argument in arguments:
        name, separator, value = argument.partition('=')
        if name not in valid or name in options:
            raise CliError(0, 'invalid_post_arguments')
        if name == '--stdin':
            if separator:
                raise CliError(0, 'invalid_post_arguments')
            value = True
        elif not separator:
            value = next(arguments, None)
            if value is None or (name != '--text' and value.partition('=')[0] in valid):
                raise CliError(0, 'invalid_post_arguments')
        options[name] = value
    if len(text_sources.intersection(options)) > 1:
        raise CliError(0, 'invalid_post_arguments')
    return options


def post(argv, stdin=sys.stdin):
    options = post_arguments(argv)
    base = base_url(options.get('--v2-url'))
    conversation = conversation_id(options.get('--conversation'))
    author = options.get('--author')
    if author not in {'coordinator', 'operator', 'agent'}:
        raise CliError(0, 'invalid_author')
    credential_file = options.get('--credential-file')
    if not credential_file:
        raise CliError(0, 'credential_file_required')
    token = private_text(credential_file, 'credential_file_must_be_private')
    if len(token) != 64 or any(c not in '0123456789abcdefABCDEF' for c in token):
        raise CliError(0, 'credential_invalid')
    if '--text' in options:
        text = options['--text']
    elif '--text-file' in options:
        try:
            text = Path(options['--text-file']).read_text()
        except (OSError, ValueError):
            raise CliError(0, 'text_file_unreadable') from None
    elif '--stdin' in options:
        text = stdin.read()
    else:
        raise CliError(0, 'text_required')
    if not text.strip():
        raise CliError(0, 'text_required')
    key = options.get('--request-key') or f'orkestr-cli-{uuid.uuid4()}'
    body = {'request_key': key, 'author': author, 'text': text}
    if options.get('--label'):
        body['label'] = options['--label']
    print(json.dumps({'request_key': key}), file=sys.stderr)
    status, result = call(f'{base}/api/v2/conversations/{conversation}/posts', 'POST',
                          {'Authorization': f'Bearer {token}'}, body)
    return {'status': status, 'post': result}


def delegate(switch, argv, exec_fn=None):
    tool = HERE / DELEGATES[switch]
    if not tool.is_file():
        return refuse('tool_missing', UNAVAILABLE_EXIT, switch=switch, tool=DELEGATES[switch])
    env = dict(os.environ, PYTHONDONTWRITEBYTECODE='1')
    command = [sys.executable, '-I', '-S', '-B', str(tool), *argv]
    if exec_fn is not None:
        return exec_fn(command, env)
    os.execve(sys.executable, command, env)
    return 0  # not reached


def main(argv=None, exec_fn=None, stdin=sys.stdin, environ=os.environ):
    argv = list(sys.argv[1:] if argv is None else argv)
    if not argv or argv[0] in {'-h', '--help', 'help'}:
        print(__doc__.strip())
        return 0 if argv else USAGE_EXIT
    switch, rest = argv[0], argv[1:]
    if switch in DELEGATES:
        return delegate(switch, rest, exec_fn)
    if switch == 'routes':
        print(json.dumps(command_map(), indent=2, sort_keys=True))
        return 0
    if switch in UNAVAILABLE:
        return refuse('sanitizer_unavailable', UNAVAILABLE_EXIT, command=switch, replacement=None)
    row = retired_row(switch)
    if row is not None:
        replacement, note = row
        return refuse('v1_cli_retired', RETIRED_EXIT, command=switch, replacement=replacement, note=note)
    handlers = {'whereiam': lambda: whereiam(rest, environ), 'whereami': lambda: whereiam(rest, environ),
                'post': lambda: post(rest, stdin)}
    if switch not in handlers:
        return refuse('unknown_command', USAGE_EXIT, command=switch[:64])
    try:
        result = handlers[switch]()
    except CliError as failure:
        return refuse(failure.code, USAGE_EXIT, status=failure.status)
    print(json.dumps({'ok': True, 'result': result}, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())
