#!/usr/bin/env python3
"""Worker client for Core's desktop leases.

Uses only the conversation desktop grant (never owner credentials) against
the server API.

  list
  acquire SLUG --ttl-ms N [--purpose TEXT] [--system-step]
  heartbeat SLUG --fencing-token T [--extend-ttl-ms N]
  release SLUG --fencing-token T [--reason TEXT]
  hold SLUG --ttl-ms N [--purpose TEXT] [--system-step] -- COMMAND [ARGS...]

`hold` acquires, runs COMMAND with ORKESTR_DESKTOP_SLUG,
ORKESTR_DESKTOP_THREAD_ID, ORKESTR_DESKTOP_FENCING_TOKEN and
ORKESTR_DESKTOP_FENCING_VERSION, heartbeats (renewing expiry) while it runs,
stops it if the lease is lost (exit 75) and always releases afterwards. When
the server does not answer, it stops COMMAND before the lease can run out,
with every process COMMAND started, also those in groups of their own.
`--system-step` marks a system job's step (a sync or token renewal on the
chat's desk): the server refuses it on a reserved desk like any step, but it makes
or extends no desk reservation for the chat.
The grant comes from ORKESTR_V2_DESKTOP_GRANT or a private --grant-file and
is never printed. No browser is launched and no profile is touched here.
"""
import argparse
import ctypes
import json
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import threading
import time
from urllib import error, parse, request

GRANT_HEADER = 'X-Orkestr-Desktop-Grant'
LOST_EXIT = 75
# The server ends a lease nobody heartbeats for 15 minutes, whatever its expiry.
IDLE_SECONDS = 15 * 60
# The command gets SIGTERM this long before the lease can end, and SIGKILL at about half of it.
MARGIN_SECONDS = 10.0


class CoreResponseProcessor(request.HTTPErrorProcessor):
    def http_response(self, req, response):
        # Reject any 3xx before urllib reads its Location header.
        if 300 <= response.status < 400:
            raise error.HTTPError(req.full_url, response.status, response.reason,
                                  response.headers, response)
        return super().http_response(req, response)

    https_response = http_response


class LeaseError(RuntimeError):
    def __init__(self, status, code):
        super().__init__(f'{status}:{code}')
        self.status, self.code = status, code


def read_grant(path=None, environ=os.environ):
    if path:
        path = Path(path)
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.getuid():
            raise LeaseError(0, 'grant_file_must_be_private')
        value = path.read_text().strip()
    else:
        value = environ.get('ORKESTR_V2_DESKTOP_GRANT', '').strip()
    if len(value) != 64 or any(c not in '0123456789abcdef' for c in value):
        raise LeaseError(0, 'grant_missing_or_invalid')
    return value


class Client:
    def __init__(self, base_url, conversation, grant, timeout=60):
        parsed = parse.urlsplit(base_url)
        if parsed.scheme not in {'http', 'https'} or not parsed.netloc or parsed.path not in {'', '/'}:
            raise LeaseError(0, 'invalid_base_url')
        self.base = f'{parsed.scheme}://{parsed.netloc}/api/v2/conversations/{parse.quote(conversation)}'
        self.grant, self.timeout = grant, timeout

    def call(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        headers = {'Accept': 'application/json', GRANT_HEADER: self.grant}
        if data is not None:
            headers['Content-Type'] = 'application/json'
        req = request.Request(self.base + path, data=data, method=method, headers=headers)
        try:
            with request.build_opener(CoreResponseProcessor()).open(req, timeout=self.timeout) as response:
                raw = response.read()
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
            raise LeaseError(failure.code, code) from None
        except (error.URLError, OSError):
            raise LeaseError(0, 'unreachable') from None
        return json.loads(raw) if raw else None

    def list(self):
        return self.call('GET', '/desktops')

    def acquire(self, slug, ttl_ms, purpose=None, system_step=False):
        body = {'ttl_ms': ttl_ms}
        if purpose:
            body['purpose'] = purpose
        if system_step:
            body['system_step'] = True
        return self.call('POST', f'/desktops/{parse.quote(slug)}/acquire', body)

    def heartbeat(self, slug, token, extend_ttl_ms=None):
        body = {'fencing_token': token}
        if extend_ttl_ms:
            body['extend_ttl_ms'] = extend_ttl_ms
        return self.call('POST', f'/desktops/{parse.quote(slug)}/heartbeat', body)

    def release(self, slug, token, reason=None):
        body = {'fencing_token': token}
        if reason:
            body['reason'] = reason
        return self.call('POST', f'/desktops/{parse.quote(slug)}/release', body)


def adopt_orphans():
    """A process whose parent ends stays below this one, so `descendants` finds it (Linux only)."""
    try:
        ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER
    except (OSError, AttributeError):
        pass


def descendants():
    """Every living process below this one."""
    children = {}
    for name in os.listdir('/proc') if os.path.isdir('/proc') else ():
        if name.isdigit():
            try:
                with open(f'/proc/{name}/stat', encoding='utf-8', errors='replace') as stream:
                    state, parent = stream.read().rsplit(')', 1)[1].split()[:2]
            except OSError:
                continue
            if state not in 'ZX':
                children.setdefault(int(parent), []).append(int(name))
    found, look = [], [os.getpid()]
    while look:
        below = children.get(look.pop(), [])
        found += below
        look += below
    return found


def stop_all(child, seconds):
    """Ends the command and all it started: SIGTERM, and SIGKILL for what is left after half of `seconds`."""
    child.terminate()
    term_until, end = time.monotonic() + seconds / 2, time.monotonic() + seconds
    asked, killed = set(), False
    while True:
        left = descendants()
        kill = time.monotonic() >= term_until
        if not left and (child.poll() is not None or killed) or time.monotonic() >= end:
            return
        if kill and not killed and child.poll() is None:
            child.kill()
        killed = kill
        for pid in left:
            if kill or pid not in asked:
                asked.add(pid)
                try:
                    os.kill(pid, signal.SIGKILL if kill else signal.SIGTERM)
                except OSError:  # it just ended
                    pass
        time.sleep(0.05)


def hold(client, slug, ttl_ms, command, purpose=None, interval=None, popen=subprocess.Popen,
         system_step=False):
    """Run `command` while holding the lease; returns the exit status."""
    valid = min(ttl_ms / 1000.0, IDLE_SECONDS)
    margin = min(MARGIN_SECONDS, valid / 4)
    # Counted from before the request, so never later than the server's own end.
    ends = time.monotonic() + valid
    granted = client.acquire(slug, ttl_ms, purpose, system_step=system_step)
    token, lease = granted['fencing_token'], granted['lease']
    env = dict(os.environ, ORKESTR_DESKTOP_SLUG=slug, ORKESTR_DESKTOP_THREAD_ID=lease['v1_thread_id'],
               ORKESTR_DESKTOP_FENCING_TOKEN=token,
               ORKESTR_DESKTOP_FENCING_VERSION=str(lease['fencing_version']))
    env.pop('ORKESTR_V2_DESKTOP_GRANT', None)
    interval = interval or max(5.0, min(60.0, ttl_ms / 3000.0))
    stop, lost = threading.Event(), threading.Event()
    adopt_orphans()
    try:
        child = popen(command, env=env)
    except OSError:
        client.release(slug, token, 'command_failed_to_start')
        raise

    def beat():
        nonlocal ends
        wait = interval
        while not stop.wait(max(0.0, min(wait, ends - margin - time.monotonic()))):
            asked = time.monotonic()
            left = ends - margin - asked
            gone = left <= 0
            if not gone:
                client.timeout = min(60.0, max(0.1, left))
                try:
                    client.heartbeat(slug, token, extend_ttl_ms=ttl_ms)
                    ends, wait = asked + valid, interval
                except LeaseError as failure:
                    gone = failure.code in {'desktop_lease_lost', 'desktop_fence_rejected', 'not_found'}
                    wait = min(interval, 5.0)  # no answer: ask again soon, while the lease still holds
            if gone:
                lost.set()
                stop_all(child, margin * 0.9)
                return
    previous = {sig: signal.signal(sig, lambda s, _f: child.send_signal(s))
                for sig in (signal.SIGTERM, signal.SIGINT)} if threading.current_thread() is threading.main_thread() else {}
    worker = threading.Thread(target=beat, daemon=True)
    worker.start()
    try:
        status = child.wait()
    finally:
        stop.set()
        worker.join()
        client.timeout = 60
        for sig, handler in previous.items():
            signal.signal(sig, handler)
        if not lost.is_set():
            try:
                client.release(slug, token, 'hold_finished')
            except LeaseError as failure:
                if failure.code not in {'desktop_lease_lost', 'not_found'}:
                    raise
    return LOST_EXIT if lost.is_set() else status


def parser():
    root = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    root.add_argument('--v2-url', required=True)
    root.add_argument('--conversation', required=True)
    root.add_argument('--grant-file')
    commands = root.add_subparsers(dest='action', required=True)
    commands.add_parser('list')
    acquire = commands.add_parser('acquire')
    acquire.add_argument('slug')
    acquire.add_argument('--ttl-ms', type=int, required=True)
    acquire.add_argument('--purpose')
    acquire.add_argument('--system-step', action='store_true')
    beat = commands.add_parser('heartbeat')
    beat.add_argument('slug')
    beat.add_argument('--fencing-token', required=True)
    beat.add_argument('--extend-ttl-ms', type=int)
    release = commands.add_parser('release')
    release.add_argument('slug')
    release.add_argument('--fencing-token', required=True)
    release.add_argument('--reason')
    holder = commands.add_parser('hold')
    holder.add_argument('slug')
    holder.add_argument('--ttl-ms', type=int, required=True)
    holder.add_argument('--purpose')
    holder.add_argument('--system-step', action='store_true')
    holder.add_argument('argv', nargs='*')
    return root


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    # Everything after the first `--` is the held command, so the documented
    # `hold SLUG --ttl-ms N -- COMMAND` and `hold --ttl-ms N SLUG -- COMMAND`
    # both parse; options are never taken from the command.
    held = []
    if '--' in argv:
        index = argv.index('--')
        argv, held = argv[:index], argv[index + 1:]
    args = parser().parse_args(argv)
    try:
        client = Client(args.v2_url, args.conversation, read_grant(args.grant_file))
        if args.action == 'hold':
            command = held or args.argv
            if not command:
                raise LeaseError(0, 'command_required')
            return hold(client, args.slug, args.ttl_ms, command, args.purpose, system_step=args.system_step)
        result = {
            'list': lambda: client.list(),
            'acquire': lambda: client.acquire(args.slug, args.ttl_ms, args.purpose, args.system_step),
            'heartbeat': lambda: client.heartbeat(args.slug, args.fencing_token, args.extend_ttl_ms),
            'release': lambda: client.release(args.slug, args.fencing_token, args.reason),
        }[args.action]()
    except LeaseError as failure:
        print(json.dumps({'ok': False, 'status': failure.status, 'code': failure.code}), file=sys.stderr)
        return 2
    print(json.dumps({'ok': True, 'result': result}, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
