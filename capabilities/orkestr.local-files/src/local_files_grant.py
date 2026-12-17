#!/usr/bin/python3 -I -S -B
"""Operator provisioning of one conversation's agent grant with the dedicated service credential (ORK-750, ORK-804).

  sudo -n env PYTHONDONTWRITEBYTECODE=1 /usr/bin/python3 -I -S -B \\
      /usr/local/libexec/orkestr-local-files/local_files_grant.py --conversation UUID
      [--kind local-files|agent-timer] [--rotate | --revoke] [--dry-run]
      [--grant-dir /var/lib/orkestr-core-agent-timer-grants] [--chown orkestr-core]

Uses the `agent-timer-grants` service consumer (/etc/orkestr-services/agent-timer-grants, pinned to the
live release; routes GET /api/v2/agent-timer-grants, GET|PUT|DELETE .../local-files-grant and PUT|DELETE
.../agent-timer-grant only). No owner login, no owner password and no browser session is used.

Where agents see grants (ORK-804). Core writes every agent grant into /var/lib/orkestr-core-agent-timer-grants
(owner orkestr-core, 0700). The provider broker bind-mounts that directory read-only over
/var/lib/orkestr-executor/agent-timer-grants inside each agent's namespace. On the host that second path is only
the mount placeholder: a file written there never reaches an agent, and issuing a grant while installing it
there rotates the server grant and breaks the file the agent does see. This tool installs into Core's directory
by default and refuses the placeholder (and the live server's native_grant_dir).

Kinds (the file names the agent tools look for):
  local-files  DIR/<conversation>.local-files.grant   local_files.py
  agent-timer  DIR/<conversation>.grant               agent_timer.py, reply_attach.py

- Server has no grant, or the file is missing, malformed or stale: a new grant is issued and installed (a
  rotation stops the old grant at once). Stale means sha256("<kind prefix>" + file grant) is not the
  grant_hash Core holds now; Core's hash is read from core.sqlite3 read-only, as orkestr-core.
- Server has a grant and the file holds it: nothing changes (re-runs are safe). --rotate issues a new one.
- --revoke revokes it and deletes the file (for local files this also fails open requests).
A local-files grant alone reaches nothing: the owner must connect a folder for this conversation in Chrome and
press Allow on every write. Prints one JSON line (conversation, kind, action, file state, generation); never a
grant or a hash.
"""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pwd
import stat
import subprocess
import sys
import uuid

CLIENTS = Path('/usr/local/libexec/orkestr-service-consumers/clients.py')
CORE_GRANT_DIR = '/var/lib/orkestr-core-agent-timer-grants'
CORE_USER = 'orkestr-core'
RUNUSER = '/usr/sbin/runuser'
# The broker's mount placeholder (the agent's view of CORE_GRANT_DIR); never install here.
AGENT_VIEW_DIR = '/var/lib/orkestr-executor/agent-timer-grants'
LIVE_CHATS_CONFIG = Path('/var/lib/orkestr-core/whatsapp_chats.json')
CORE_DB = '/var/lib/orkestr-core/data/core.sqlite3'
HEX64 = set('0123456789abcdef')
KINDS = {
    'local-files': {'route': 'local-files-grant', 'suffix': '.local-files.grant', 'table': 'local_file_grants',
                    'prefix': 'orkestr-v2-local-files-grant:'},
    'agent-timer': {'route': 'agent-timer-grant', 'suffix': '.grant', 'table': 'agent_timer_grants',
                    'prefix': 'orkestr-v2-agent-timer-grant:'},
}
# Runs as CORE_USER: Core's current grant_hash ('' when none). Table names come from KINDS only.
HASH_QUERY = r'''
import sqlite3, sys
table = {'local_file_grants': 'local_file_grants', 'agent_timer_grants': 'agent_timer_grants'}[sys.argv[2]]
db = sqlite3.connect('file:' + sys.argv[1] + '?mode=ro', uri=True, timeout=8)
try:
    row = db.execute('SELECT grant_hash FROM ' + table + ' WHERE conversation_id=?', (sys.argv[3],)).fetchone()
finally:
    db.close()
print((row and row[0]) or '')
'''


class GrantError(RuntimeError):
    pass


def plan(issued, current, rotate=False, revoke=False):
    """The one action for the conversation; pure, for tests. `current`: the file holds Core's grant."""
    if revoke:
        return 'revoke' if issued else 'unchanged'
    if rotate or not issued or not current:
        return 'rotate' if issued else 'issue'
    return 'unchanged'


def grant_value(path):
    """The file's grant when it is a private regular file of 64 lowercase hex, else None."""
    try:
        info = path.lstat()
        value = path.read_text().strip()
    except OSError:
        return None
    if stat.S_ISREG(info.st_mode) and not info.st_mode & 0o077 and len(value) == 64 and set(value) <= HEX64:
        return value
    return None


def grant_digest(kind, grant):
    """Core's stored form of a grant (store-sqlite grant_hash)."""
    return hashlib.sha256((KINDS[kind]['prefix'] + grant).encode()).hexdigest()


def file_state(path, kind, server_hash):
    """missing | invalid | stale | current. server_hash() is only called for a well-formed file."""
    if not os.path.lexists(path):
        return 'missing'
    value = grant_value(path)
    if value is None:
        return 'invalid'
    return 'current' if grant_digest(kind, value) == server_hash() else 'stale'


def core_hash(kind, conversation, run=subprocess.run):
    """Core's current grant_hash for the conversation, read-only as orkestr-core ('' when none)."""
    try:
        result = run([RUNUSER, '-u', CORE_USER, '--', '/usr/bin/python3', '-I', '-S', '-B', '-c', HASH_QUERY,
                      CORE_DB, KINDS[kind]['table'], conversation],
                     env={'PYTHONDONTWRITEBYTECODE': '1', 'PATH': '/usr/bin:/bin'},
                     capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        raise GrantError('core_hash_unavailable') from None
    value = result.stdout.strip()
    if result.returncode != 0 or (value and (len(value) != 64 or not set(value) <= HEX64)):
        raise GrantError('core_hash_unavailable')
    return value


def agent_view_dirs(config=LIVE_CHATS_CONFIG):
    """Directories that are only the broker's mount placeholder on the host."""
    dirs = {AGENT_VIEW_DIR}
    try:
        native = (json.loads(Path(config).read_text()).get('agent_timers') or {}).get('native_grant_dir')
    except (OSError, ValueError, AttributeError):
        native = None
    if isinstance(native, str) and native.startswith('/'):
        dirs.add(native)
    return {os.path.realpath(d) for d in dirs}


def checked_dir(grant_dir, owner, hidden):
    """The grant directory: never the agent-view placeholder, and the file's owner owns it (the broker maps
    only that owner to the agent; a file of anyone else is unreadable or refused inside the sandbox)."""
    path = Path(grant_dir)
    if os.path.realpath(path) in hidden:
        raise GrantError('grant_dir_not_agent_visible')
    if not path.is_dir() or path.is_symlink():
        raise GrantError('grant_dir_missing')
    file_uid = owner.pw_uid if owner is not None else os.getuid()
    if path.lstat().st_uid != file_uid:
        raise GrantError('grant_owner_mismatch')
    return path


def install(path, grant, owner=None):
    """Atomic 0600 write next to existing files; the directory itself is never changed."""
    if not (isinstance(grant, str) and len(grant) == 64 and set(grant) <= HEX64):
        raise GrantError('grant_receipt_refused')
    if not path.parent.is_dir() or path.parent.is_symlink():
        raise GrantError('grant_dir_missing')
    temporary = path.with_name('.' + path.name + '.pending')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    try:
        os.write(fd, (grant + '\n').encode())
        os.fsync(fd)
        if owner is not None:
            os.fchown(fd, owner.pw_uid, owner.pw_gid)
    finally:
        os.close(fd)
    os.replace(temporary, path)


def service_api():
    spec = importlib.util.spec_from_file_location('operator_service_clients', CLIENTS)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.Api('agent-timer-grants')


def server_state(api, kind, conversation):
    """{'issued': bool, 'generation': int} of the conversation's grant of this kind."""
    if kind == 'local-files':
        return api.call('GET', f'/api/v2/conversations/{conversation}/local-files-grant') or {}
    rows = (api.call('GET', '/api/v2/agent-timer-grants') or {}).get('conversations') or []
    row = next((r for r in rows if r.get('conversation_id') == conversation), None)
    if row is None:
        raise GrantError('conversation_not_found')
    return row.get('grant') or {}


def main(argv=None, api=None, server_hash=None, hidden=None):
    root = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    root.add_argument('--conversation', required=True)
    root.add_argument('--kind', choices=sorted(KINDS), default='local-files')
    root.add_argument('--grant-dir', default=CORE_GRANT_DIR)
    root.add_argument('--chown', default=CORE_USER)
    change = root.add_mutually_exclusive_group()
    change.add_argument('--rotate', action='store_true')
    change.add_argument('--revoke', action='store_true')
    root.add_argument('--dry-run', action='store_true')
    args = root.parse_args(argv)
    try:
        conversation = str(uuid.UUID(args.conversation))
        owner = pwd.getpwnam(args.chown) if args.chown else None
        directory = checked_dir(args.grant_dir, owner, agent_view_dirs() if hidden is None else hidden)
        kind = KINDS[args.kind]
        path = directory / f"{conversation}{kind['suffix']}"
        route = f"/api/v2/conversations/{conversation}/{kind['route']}"
        api = api or service_api()
        state = server_state(api, args.kind, conversation)
        issued = bool(state.get('issued'))
        lookup = server_hash or (lambda: core_hash(args.kind, conversation))
        # Without a server grant any file is stale; Core's hash is only read for an issued grant.
        found = file_state(path, args.kind, lookup) if issued else ('stale' if os.path.lexists(path) else 'missing')
        action = plan(issued, found == 'current', args.rotate, args.revoke)
        generation = state.get('generation')
        if not args.dry_run:
            if action == 'revoke':
                api.call('DELETE', route)
                path.unlink(missing_ok=True)
            elif action in ('issue', 'rotate'):
                issued = api.call('PUT', route) or {}
                install(path, issued.get('grant'), owner)
                generation = issued.get('generation', generation)
    except (ValueError, KeyError, RuntimeError, OSError) as failure:
        # GrantError and the service client's ServiceError carry a stable code; others only their type.
        first = failure.args[0] if isinstance(failure, RuntimeError) and failure.args else None
        code = first[:80] if isinstance(first, str) else type(failure).__name__
        print(json.dumps({'ok': False, 'code': code}), file=sys.stderr)
        return 2
    print(json.dumps({'conversation_id': conversation, 'kind': args.kind, 'action': action, 'file': found,
                      'generation': generation, 'dry_run': args.dry_run}, sort_keys=True))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
