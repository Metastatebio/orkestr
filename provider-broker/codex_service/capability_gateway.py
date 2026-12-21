"""Grant-gated host tools on the managed MCP surface (ADR 0004, ORK-921 W1-04).

The tools `orkestr_capability_list`, `orkestr_capability_describe` and
`orkestr_capability_call` are the `orkestr_capability.{list,describe,call}`
family. Codex and Claude both restrict MCP tool names to [A-Za-z0-9_-].

Identity: the conversation comes only from the Root-attested caller scope
(`managed_ingress.source`), which Root bound to Core's launch request. No tool
argument names a chat, owner, grant or role. Root reads the conversation's own
Core-issued grant and Core verifies it against that conversation on every
request.

Freshness: every list, describe and call reads the current grants from Core
and the installed inventory from disk. Nothing is cached across requests, so a
revoke or disable committed in Core applies to the next request.

A call checks, in order: request shape, Core grant (granted, active, healthy,
current install), registered version equal to the requested and the installed
version, the operation, installed schema and entry digests, the arguments, the
runner's permission plan, then Core authorization (the invocation receipt).
Only then does the runner start. A refusal before the runner runs nothing.
The audit holds conversation, capability ID and version, operation, argument
digest, outcome, reason and duration; never arguments, results or credentials.
"""
import hashlib
import http.client
import ipaddress
import json
import os
from pathlib import Path
import pwd
import re
import secrets
import selectors
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from . import capability_dispatch as dispatch, model_switch_runner
from .contract import Refused, canonical, identifier, require, unique

FAMILY = 'orkestr_capability'
LIST, DESCRIBE, CALL = FAMILY + '_list', FAMILY + '_describe', FAMILY + '_call'
NAMES = (LIST, DESCRIBE, CALL)
GRANT_HEADER = 'x-orkestr-agent-timer-grant'
CORE_SOCKET = 'capability-registry.sock'
ACCEPTED_RELEASES = '/etc/orkestr/capability-governance/accepted-releases.json'
CHAT_REGISTRY = '/api/v2/conversations/%s/capabilities?after=%d'
INVENTORY_FORMAT = 'orkestr-installed-capabilities-v2'
PROVIDERS = ('codex', 'claude')

ID = re.compile(r'[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*')
OPERATION = re.compile(r'[a-z][a-z0-9_-]*')
VERSION = re.compile(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
                     r'(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?')
PERMISSION = re.compile(r'[a-z][a-z0-9_-]*:[a-z][a-z0-9_-]*:[a-z][a-z0-9._-]*')
SECRET = re.compile(r'[a-z][a-z0-9]*(-[a-z0-9]+)*')
OWNER = re.compile(r'thread:[a-zA-Z0-9][a-zA-Z0-9._-]*')
PACKAGE_PATH = re.compile(r'([a-zA-Z0-9_-][a-zA-Z0-9._-]*/)*[a-zA-Z0-9_-][a-zA-Z0-9._-]*')
SCHEMA_PATH = re.compile(PACKAGE_PATH.pattern + r'\.json')
USER = re.compile(r'[a-z_][a-z0-9_-]{0,31}')
REASON = re.compile(r'[a-z][a-z0-9_]{0,63}')
HEX = frozenset('0123456789abcdef')

MAX_CORE_BODY = 1 << 20
MAX_CORE_PAGES = 8
MAX_INVENTORY = 1 << 20
MAX_SCHEMA = 65536
MAX_SCHEMA_DEPTH = 16
MAX_ARGUMENTS = 8192
MAX_RESULT = 6000
MAX_CORE_CALL_RESULT = 4 * 1024 * 1024
CORE_CALL_CLAIM = '/internal/v1/capability-calls/claim'
CORE_CALL_SETTLE = '/internal/v1/capability-calls/settle'
OPERATOR_ALERT_PERMISSION = 'core:deliver:operator-alert'
OWNER_NOTICE_PERMISSION = 'host:deliver:owner-notice'
OWNER_NOTICE_SOCKET = '/run/orkestr/owner-notice.sock'
DELIVERY_READERS = {'platform.delivery-slo', 'platform.latency-report'}
ROUTE_FORMAT = 'orkestr-monitor-route-v1'
ROUTE_KEYS = (frozenset({'format', 'mode'}), frozenset({'format', 'mode', 'changed_at_ms', 'changed_by'}))
ROUTE_ROW = re.compile(r'[a-z][a-z0-9-]{0,63}')
ROUTE_BY = re.compile(r'[A-Za-z0-9][A-Za-z0-9._@-]{0,63}')
MAX_ROUTE = 4096
DELIVERY_READER = 'usr/libexec/orkestr-delivery-evidence'
DELIVERY_MOUNTS = 'usr/libexec/orkestr-delivery-mounts.json'
DELIVERY_PYTHON_IMPORTS = """
import argparse, ast, fcntl, hashlib, http.client, json, pathlib, re
import socket, struct, sys, sysconfig, tempfile, uuid, zoneinfo
import encodings.ascii, encodings.idna, encodings.latin_1

parser = argparse.ArgumentParser(description='Delivery watcher')
parser.add_argument('fixture', help='probe the scoped runtime')
parser.parse_args(['fixture'])
parser.format_help()
zoneinfo.ZoneInfo('Europe/Berlin')
stdlib = pathlib.Path(sysconfig.get_path('stdlib'))
files = sorted({
    str(pathlib.Path(module.__file__).relative_to(stdlib))
    for module in list(sys.modules.values())
    if getattr(module, '__file__', None) and pathlib.Path(module.__file__).is_relative_to(stdlib)
})
print(json.dumps([str(stdlib), files]))
"""
OWNER_DELIVERY_WATCHER = 'platform.owner-notify-delivery'
OWNER_ENQUEUE = 'platform.owner-notify'
# One 16 KiB managed HTTP frame carries the value as escaped text and, when
# it fits, again as structured content.
MAX_REPLY = 6000
MAX_LISTED = 40
MAX_CONCURRENT = 4
CORE_TIMEOUT_S = 3.0
VALIDATION_TIMEOUT_S = 1.0
MAX_PACKAGE = 64 << 20
MAX_PACKAGE_FILE = 16 << 20
MANIFEST = 'orkestr.json'
DEFAULT_TIMEOUT_MS = 20000
LIFECYCLES = ('proposed', 'reviewed', 'installed', 'active', 'disabled', 'retired')
HEALTH = ('not_required', 'unknown', 'healthy', 'failed', 'stale')
KINDS = ('skill', 'watcher', 'hook', 'host_tool')
OUTCOMES = ('succeeded', 'failed', 'timed_out', 'cancelled')
# Refusals after Core recorded a running receipt: the caller must not assume
# that nothing ran.
UNSETTLED = ('capability_settlement_unknown', 'capability_runner_unknown')

# Fixed hardening for every runner unit. Per-call properties add only what the
# operation's reviewed permissions require.
HARDENING = (
    'NoNewPrivileges=yes', 'ProtectSystem=strict', 'ProtectHome=yes',
    'PrivateDevices=yes', 'PrivateIPC=yes', 'ProtectKernelTunables=yes', 'ProtectKernelModules=yes',
    'ProtectKernelLogs=yes', 'ProtectControlGroups=yes', 'ProtectClock=yes', 'ProtectHostname=yes',
    'ProtectProc=invisible', 'ProcSubset=pid', 'RestrictSUIDSGID=yes', 'RestrictRealtime=yes',
    'RestrictNamespaces=yes', 'LockPersonality=yes', 'MemoryDenyWriteExecute=yes',
    'CapabilityBoundingSet=', 'AmbientCapabilities=', 'SystemCallArchitectures=native',
    'SystemCallFilter=@system-service',
    'SystemCallFilter=~@privileged @resources @debug @ipc io_uring_setup io_uring_enter io_uring_register '
    'socketpair bind listen accept accept4 kill tkill tgkill pidfd_open pidfd_send_signal '
    'rt_sigqueueinfo rt_tgsigqueueinfo',
    'SystemCallErrorNumber=EPERM', 'UMask=0077',
    'KeyringMode=private', 'MemoryMax=512M', 'TasksMax=64', 'CPUWeight=20', 'LimitCORE=0')


def _match(pattern, value, cap, reason):
    require(type(value) is str and 0 < len(value) <= cap and pattern.fullmatch(value) is not None, reason)
    return value


def _hex(value, length, reason):
    require(type(value) is str and len(value) == length and set(value) <= HEX, reason)
    return value


def reason_of(error):
    """A fixed refusal category; never payload text."""
    reason = error.args[0] if isinstance(error, Refused) and error.args else None
    return reason if type(reason) is str and REASON.fullmatch(reason) else 'capability_refused'


def _text(pattern, cap):
    return {'type': 'string', 'minLength': 1, 'maxLength': cap, 'pattern': '^' + pattern.pattern + '$'}


def advertisements():
    """Fixed tool definitions. No capability name, schema or chat appears here."""
    ident, version, operation = _text(ID, 96), _text(VERSION, 128), _text(OPERATION, 64)
    read = {'readOnlyHint': True, 'destructiveHint': False, 'idempotentHint': True, 'openWorldHint': False}
    return [
        {'name': LIST, 'description':
            'List the host tools Core currently grants to this conversation with their versions and '
            'operations. Grants are read fresh on every call; listing grants no authority.',
         'inputSchema': {'type': 'object', 'properties': {}, 'additionalProperties': False},
         'annotations': read},
        {'name': DESCRIBE, 'description':
            'Describe one host tool granted to this conversation: version, owner, health and the input '
            'schema of each operation.',
         'inputSchema': {'type': 'object', 'properties': {'id': ident, 'version': version},
                         'required': ['id'], 'additionalProperties': False},
         'annotations': read},
        {'name': CALL, 'description':
            'Call one operation of a host tool granted to this conversation, at its listed version. Core '
            'rechecks the grant on every call. A refused call ran nothing; never repeat an unknown outcome '
            'automatically.',
         'inputSchema': {'type': 'object', 'properties': {
             'id': ident, 'version': version, 'operation': operation, 'arguments': {'type': 'object'}},
             'required': ['id', 'version', 'operation', 'arguments'], 'additionalProperties': False},
         'annotations': {'readOnlyHint': False, 'destructiveHint': True, 'idempotentHint': False,
                         'openWorldHint': True}}]


def request(tool, arguments):
    """Closed request shape. A chat, owner, grant or role field is refused here."""
    fields = {LIST: (frozenset(), frozenset()), DESCRIBE: (frozenset({'id'}), frozenset({'version'})),
              CALL: (frozenset({'id', 'version', 'operation', 'arguments'}), frozenset())}
    require(tool in fields and type(arguments) is dict, 'capability_gateway_arguments')
    required, optional = fields[tool]
    require(required <= set(arguments) <= required | optional, 'capability_gateway_arguments')
    if 'id' in arguments:
        _match(ID, arguments['id'], 96, 'capability_gateway_arguments')
    if 'version' in arguments:
        _match(VERSION, arguments['version'], 128, 'capability_gateway_arguments')
    if tool == CALL:
        _match(OPERATION, arguments['operation'], 64, 'capability_gateway_arguments')
        require(type(arguments['arguments']) is dict, 'capability_gateway_arguments')
        require(len(canonical(arguments['arguments'])) <= MAX_ARGUMENTS, 'capability_arguments_bound')
    return arguments


def conversation_of(scope):
    """The Root-attested conversation and provider. Never a tool argument."""
    require(type(scope) is dict and scope.get('provider') in PROVIDERS, 'capability_scope')
    return identifier(scope.get('conversation_id'))


# --- Core identity and grants -------------------------------------------------

def conversation_grant(directory, conversation, authority_uid):
    """Read the Core-issued grant of exactly this conversation.

    The value goes only into the Core request header. It is never logged,
    returned or passed to a runner.
    """
    identifier(conversation)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC
    try:
        folder = os.open(directory, flags | os.O_DIRECTORY)
    except OSError:
        raise Refused('capability_identity_unavailable') from None
    try:
        info = os.fstat(folder)
        require(info.st_uid == authority_uid and not info.st_mode & 0o022, 'capability_identity_custody')
        try:
            handle = os.open(conversation + '.grant', flags | os.O_NONBLOCK, dir_fd=folder)
        except OSError:
            raise Refused('capability_identity_unavailable') from None
        try:
            info = os.fstat(handle)
            require(stat.S_ISREG(info.st_mode) and info.st_uid == authority_uid and not info.st_mode & 0o077
                    and info.st_nlink == 1 and info.st_size <= 80, 'capability_identity_custody')
            raw = os.read(handle, 81)
        finally:
            os.close(handle)
    finally:
        os.close(folder)
    value = raw.strip()
    require(len(value) == 64 and all(c in b'0123456789abcdef' for c in value), 'capability_identity_custody')
    return value.decode('ascii')


def status(row):
    """Project one Core `CapabilityStatus` onto its known fields."""
    require(type(row) is dict and {'id', 'version', 'owner', 'kind', 'lifecycle', 'health',
                                   'last_run_at_ms'} <= set(row), 'capability_registry_reply')
    _match(ID, row['id'], 96, 'capability_registry_reply')
    _match(VERSION, row['version'], 128, 'capability_registry_reply')
    _match(OWNER, row['owner'], 128, 'capability_registry_reply')
    require(row['kind'] in KINDS and row['lifecycle'] in LIFECYCLES and row['health'] in HEALTH
            and (row['last_run_at_ms'] is None or type(row['last_run_at_ms']) is int and row['last_run_at_ms'] >= 0),
            'capability_registry_reply')
    return {key: row[key] for key in ('id', 'version', 'owner', 'kind', 'lifecycle', 'health', 'last_run_at_ms')}


def registry_eligible(row):
    """Core already filters the running agent's view; refuse anything else too."""
    return row['kind'] == 'host_tool' and row['lifecycle'] == 'active' and row['health'] == 'healthy'


def discovery_status(reason=None):
    if reason is None:
        return {'registry_eligible': True, 'callable': True, 'status': 'callable'}
    return {'registry_eligible': True, 'callable': False, 'reason': reason, 'status': 'not callable: ' + reason}


class CoreHttp:
    """Private Core transport. Authenticate Core before writing any header."""

    DISPATCH_VERSION = 1

    def __init__(self, path, grants, authority_uid, timeout=CORE_TIMEOUT_S, selected=None):
        self.path, self.grants = Path(path), grants
        self.authority_uid, self.timeout = authority_uid, timeout
        self.selected = selected

    def _connect(self, deadline=None):
        reason = 'capability_core_peer'
        parent = self.path.parent
        for directory in (parent, *parent.parents):
            info = directory.lstat()
            private = directory == parent
            require(stat.S_ISDIR(info.st_mode) and info.st_uid in (0, self.authority_uid)
                    and not info.st_mode & (0o077 if private else 0o022)
                    and (not private or info.st_uid == self.authority_uid), reason)
        info = self.path.lstat()
        require(stat.S_ISSOCK(info.st_mode) and info.st_uid == self.authority_uid
                and stat.S_IMODE(info.st_mode) == 0o600, reason)
        stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            timeout = self.timeout if deadline is None else deadline - time.monotonic()
            require(timeout > 0, 'capability_core_unavailable')
            stream.settimeout(timeout)
            stream.connect(str(self.path))
            _, uid, _ = struct.unpack('3i', stream.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(uid == self.authority_uid, reason)
            return stream
        except BaseException:
            stream.close()
            raise

    def granted(self, conversation):
        grant = conversation_grant(self.grants, conversation, self.authority_uid)
        rows, after = [], 0
        for _ in range(MAX_CORE_PAGES):
            page = self._get(CHAT_REGISTRY % (conversation, after), grant)
            require(type(page) is dict and type(page.get('capabilities')) is list, 'capability_registry_reply')
            rows.extend(status(row) for row in page['capabilities'])
            following = page.get('next_after')
            if following is None:
                return rows
            require(type(following) is int and following > after, 'capability_registry_reply')
            after = following
        raise Refused('capability_registry_page_bound')

    def _get(self, path, grant):
        return self._request('GET', path, grant)

    def _request(self, method, path, grant=None, bearer=None, value=None, settle_token=None, deadline=None):
        connection = http.client.HTTPConnection('localhost', timeout=self.timeout)
        timer = None
        try:
            stream = self._connect(deadline)
            connection.sock = stream
            if deadline is not None:
                # Bound the entire exchange, including a response arriving in pieces.
                def interrupt():
                    try:
                        stream.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass

                remaining = deadline - time.monotonic()
                require(remaining > 0, 'capability_core_unavailable')
                timer = threading.Timer(remaining, interrupt)
                timer.start()
            connection.putrequest(method, path, skip_accept_encoding=True)
            connection.putheader('Accept', 'application/json')
            if grant is not None:
                connection.putheader(GRANT_HEADER, grant)
            if settle_token is not None:
                connection.putheader(dispatch.SETTLE_TOKEN_HEADER, settle_token)
            if bearer is not None:
                connection.putheader(dispatch.BROKER_HEADER, bearer)
            body = None if value is None else canonical(value)
            if body is not None:
                connection.putheader('Content-Type', 'application/json')
                connection.putheader('Content-Length', str(len(body)))
            connection.endheaders(body)
            response = connection.getresponse()
            body = response.read(MAX_CORE_BODY + 1)
            if deadline is not None:
                require(time.monotonic() < deadline, 'capability_core_unavailable')
        except (OSError, http.client.HTTPException):
            raise Refused('capability_core_unavailable') from None
        finally:
            if timer is not None:
                timer.cancel()
                timer.join()
            connection.close()
        if response.status == 409 and path == dispatch.SETTLE:
            raise dispatch.SettlementConflict('capability_core_denied')
        require(response.status not in (401, 403, 404, 409), 'capability_core_denied')
        require(response.status == 200 and len(body) <= MAX_CORE_BODY, 'capability_core_unavailable')
        return _json(body, 'capability_registry_reply')

    def core_call(self, path, value, *, deadline=None):
        require(self.selected is not None and self.selected == self.DISPATCH_VERSION,
                'capability_dispatch_unavailable')
        request_deadline = time.monotonic() + self.timeout
        if deadline is not None:
            request_deadline = min(request_deadline, deadline)
        bearer = _hex(dispatch.broker_credential(), 64, 'capability_credentials_custody')
        return self._request('POST', path, bearer=bearer, value=value, deadline=request_deadline)

    def authorize(self, conversation, call):
        raise Refused('capability_dispatch_unavailable')

    def dispatch_credentials(self, scope):
        require(self.selected is not None and self.selected == self.DISPATCH_VERSION,
                'capability_dispatch_unavailable')
        return (conversation_grant(self.grants, identifier(scope['conversation_id']), self.authority_uid),
                _hex(dispatch.broker_credential(), 64, 'capability_credentials_custody'))

    def dispatch_available(self, scope):
        if self.selected is None or self.selected != self.DISPATCH_VERSION:
            return False
        try:
            reply = self._request('GET', dispatch.START + '?' + dispatch.readiness_query(scope),
                                  *self.dispatch_credentials(scope))
            return (type(reply) is dict and type(reply.get('dispatch_version')) is int
                    and reply == {'dispatch_version': self.selected})
        except Refused:
            return False

    def claim_watcher(self, binding, credentials):
        response = self._request('POST', dispatch.START, *credentials, value={'watch': binding})
        require(type(response) is dict and response.get('dispatch_version') == self.selected,
                'capability_authorization_reply')
        return response.get('claim')

    def authorize_dispatch(self, call, credentials):
        reply = self._request('POST', dispatch.START, *credentials, value=call)
        require(type(reply) is dict and reply.get('dispatch_version') == self.selected,
                'capability_authorization_reply')
        return reply

    def settle_dispatch(self, call, outcome, stop, token, operator_alerts=None):
        value = {'scope': call['scope'], 'invocation': call['invocation'], 'outcome': outcome, 'stop': stop}
        if operator_alerts:
            value['operator_alerts'] = operator_alerts
        reply = self._request('POST', dispatch.SETTLE, settle_token=token, value=value)
        if reply in ({'state': 'no_receipt'}, {'state': 'abandoned'}):
            return False
        if operator_alerts:
            effects = alert_receipt(reply)
            require(type(reply) is dict and reply.get('deadline_at_ms') == call['deadline_at_ms']
                    and set(reply) == {'outcome', 'deadline_at_ms'} | effects.keys()
                    and effects and ('alert_post_ids' not in effects
                        or set(effects['alert_post_ids']) == {alert['event_id'] for alert in operator_alerts}),
                    'capability_settlement_unknown')
            return effects
        require(type(reply) is dict and set(reply) == {'outcome', 'deadline_at_ms'}
                and reply['outcome'] == outcome and reply['deadline_at_ms'] == call['deadline_at_ms'],
                'capability_settlement_unknown')
        return True


def owner_delivery_events(alerts):
    """The owner delivery event IDs of an alert list, or none when any entry is malformed."""
    if type(alerts) is not list or not all(
            type(alert) is dict and type(alert.get('event_id')) is str
            and re.fullmatch(r'owner:[a-f0-9]{64}', alert['event_id']) for alert in alerts):
        return []
    return [alert['event_id'] for alert in alerts]


def alert_receipt(receipt):
    if type(receipt) is not dict or 'alert_status' not in receipt:
        return {}
    outcome, status = receipt.get('outcome'), receipt['alert_status']
    require((outcome, status) in (('succeeded', 'committed'), ('failed', 'refused')),
            'capability_settlement_unknown')
    effects = {'alert_status': status}
    if 'alert_post_ids' in receipt:
        posts = receipt['alert_post_ids']
        require(status == 'committed' and type(posts) is dict and 1 <= len(posts) <= 8,
                'capability_settlement_unknown')
        effects['alert_post_ids'] = {event: identifier(post) for event, post in posts.items()}
    return effects


# --- Installed packages --------------------------------------------------------

def _pin_directory(path):
    flags = os.O_PATH | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    handle = os.open('/', flags)
    try:
        for part in Path(path).parts[1:]:
            child = os.open(part, flags, dir_fd=handle)
            os.close(handle)
            handle = child
        return handle
    except BaseException:
        os.close(handle)
        raise


def _pin_regular_file(path):
    path = Path(path)
    parent = _pin_directory(path.parent)
    try:
        fd = os.open(path.name, os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=parent)
    finally:
        os.close(parent)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise OSError('capability file mount requires a regular file')
    except BaseException:
        os.close(fd)
        raise
    return fd


SQLITE_SIDECARS = ('-wal', '-shm')


def _removed_sidecar(target, path, mounts):
    """Whether an absent exact file is a SQLite sidecar of a mounted database.

    SQLite removes both sidecars when the last writer closes the database. The
    database itself must be mounted from the matching source path.
    """
    sources = {name: source for name, (source, _, pin) in mounts if pin is _pin_regular_file}
    return any(target.endswith(suffix) and sources.get(target[:-len(suffix)]) is not None
               and sources[target[:-len(suffix)]] + suffix == path for suffix in SQLITE_SIDECARS)


def _read_protected(path, maximum, custody):
    path = Path(path)
    custody(path)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
    try:
        folder = _pin_directory(path.parent)
        try:
            handle = os.open(path.name, flags, dir_fd=folder)
        finally:
            os.close(folder)
        with os.fdopen(handle, 'rb') as file:
            info = os.fstat(file.fileno())
            require(stat.S_ISREG(info.st_mode) and info.st_size <= maximum and info.st_nlink == 1
                    and (custody is not _root_custody or info.st_uid == 0 and not info.st_mode & 0o022),
                    'capability_package_custody')
            raw = file.read(maximum + 1)
    except OSError:
        raise Refused('capability_package_unavailable') from None
    require(len(raw) <= maximum, 'capability_package_custody')
    return raw, info


def _json(raw, reason):
    try:
        return json.loads(raw.decode('utf-8', 'strict'), object_pairs_hook=unique,
                          parse_constant=lambda _value: (_ for _ in ()).throw(Refused(reason)))
    except (ValueError, UnicodeError, RecursionError, Refused):
        raise Refused(reason) from None


def _root_custody(path):
    """Root-owned file with no group/world-writable or symlinked ancestor."""
    from codex_bounded import trust
    try:
        trust.protected(path)
    except trust.Refused:
        raise Refused('capability_package_custody') from None
    except OSError:
        raise Refused('capability_package_unavailable') from None


class Package:
    """One installed capability version from the train-written inventory."""

    def __init__(self, capability, entry, custody):
        reason = 'capability_inventory'
        require(type(entry) is dict and set(entry) == {'version', 'root', 'package', 'permissions', 'secrets',
                                                       'state', 'operations', 'files'}, reason)
        self.id = _match(ID, capability, 96, reason)
        self.version = _match(VERSION, entry['version'], 128, reason)
        root = entry['root']
        require(type(root) is str and root.startswith('/') and '\0' not in root and len(root) <= 4096
                and all(part not in ('', '.', '..') for part in root.split('/')[1:]), reason)
        self.root = Path(root)
        self.custody = custody
        package = entry['package']
        require(type(package) is dict and set(package) == {'version', 'manifest_sha256', 'source_commit',
                                                           'package_sha256', 'release_lock_sha256'}
                and package['version'] == self.version, reason)
        for field in ('manifest_sha256', 'package_sha256', 'release_lock_sha256'):
            _hex(package[field], 64, reason)
        _hex(package['source_commit'], 40, reason)
        self.evidence = dict(package)
        permissions = entry['permissions']
        require(type(permissions) is list and permissions and len(set(permissions)) == len(permissions), reason)
        for permission in permissions:
            _match(PERMISSION, permission, 128, reason)
        secrets = entry['secrets']
        require(type(secrets) is list and len(set(secrets)) == len(secrets) and len(secrets) <= 16, reason)
        for secret in secrets:
            _match(SECRET, secret, 96, reason)
        require(not secrets or any(p.startswith('credential:read:') for p in permissions), reason)
        self.permissions, self.secrets = tuple(permissions), tuple(secrets)
        require(entry['state'] in (None, '/var/lib/orkestr/cap/' + self.id), reason)
        self.state = entry['state']
        operations = entry['operations']
        require(type(operations) is dict and len(operations) <= 64, reason)
        self.operations = {}
        for name, operation in operations.items():
            _match(OPERATION, name, 64, reason)
            require(type(operation) is dict and set(operation) == {'permissions', 'input_schema'}
                    and type(operation['permissions']) is list and operation['permissions']
                    and set(operation['permissions']) <= set(permissions), reason)
            _match(SCHEMA_PATH, operation['input_schema'], 200, reason)
            self.operations[name] = {'name': name, 'permissions': tuple(operation['permissions']),
                                     'input_schema': operation['input_schema']}
        files = entry['files']
        require(type(files) is dict and len(files) <= 256 and MANIFEST in files, reason)
        for relative, file in files.items():
            _match(PACKAGE_PATH, relative, 200, reason)
            require(relative.split('/')[0] not in {'proc', 'sys', 'dev', 'run', 'tmp', 'var', 'areas', 'state'}
                    and type(file) is dict and set(file) == {'sha256', 'executable'}
                    and type(file['executable']) is bool, reason)
            _hex(file['sha256'], 64, reason)
        require(files[MANIFEST]['sha256'] == self.evidence['manifest_sha256'], 'capability_package_changed')
        descriptor = {'id': self.id, **{key: entry[key] for key in
                      ('version', 'permissions', 'secrets', 'state', 'operations', 'files')}}
        self.payload_digest = hashlib.sha256(canonical(descriptor)).hexdigest()
        for name, operation in self.operations.items():
            require(operation['input_schema'] in files and files.get('bin/' + name, {}).get('executable') is True, reason)
        self.files = dict(files)

    def verify_manifest(self):
        reason = 'capability_package_changed'
        manifest = _json(self.verified(MANIFEST, MAX_SCHEMA), reason)
        kind = 'host_tool' if self.operations else 'watcher'
        require(type(manifest) is dict and manifest.get('schema_version') == 1 and manifest.get('kind') == kind
                and manifest.get('id') == self.id and manifest.get('version') == self.version
                and manifest.get('permissions') == list(self.permissions)
                and manifest.get('secrets', []) == list(self.secrets), reason)
        state, rows = manifest.get('state'), manifest.get('operations', [])
        require((state is None and self.state is None) or
                (type(state) is dict and self.state is not None and state.get('path') == self.state), reason)
        require(type(rows) is list and len(rows) == len(self.operations), reason)
        expected = {key: {**op, 'permissions': list(op['permissions'])} for key, op in self.operations.items()}
        for operation in rows:
            require(type(operation) is dict and type(operation.get('name')) is str
                    and expected.pop(operation['name'], None) == operation, reason)

    def operation(self, name, watcher=False):
        if watcher:
            require(not self.operations and not self.secrets
                    and self.files.get('bin/' + name, {}).get('executable') is True
                    and all(p.startswith(('core:read:', 'fs:read:'))
                            or p in (OPERATOR_ALERT_PERMISSION, OWNER_NOTICE_PERMISSION)
                            for p in self.permissions), 'capability_operation_not_found')
            return {'name': name, 'permissions': self.permissions, 'input_schema': None}
        operation = self.operations.get(name)
        require(operation is not None, 'capability_operation_not_found')
        return operation

    def verified(self, relative, maximum):
        """Fresh bytes of one listed file whose digest matches the inventory."""
        expected = self.files.get(relative)
        require(expected is not None, 'capability_package_changed')
        path = self.root / relative
        require(self.root in path.parents, 'capability_package_custody')
        raw, info = _read_protected(path, maximum, self.custody)
        require(hashlib.sha256(raw).hexdigest() == expected['sha256']
                and bool(info.st_mode & stat.S_IXUSR) == expected['executable'], 'capability_package_changed')
        return raw

    def schema(self, name):
        raw = self.verified(self.operation(name)['input_schema'], MAX_SCHEMA)
        value = _json(raw, 'capability_schema_invalid')
        check_schema(value)
        return value

    def verified_payload(self):
        """Read and verify every file within the runner's payload limits."""
        total = 0
        for relative, meta in self.files.items():
            raw = self.verified(relative, MAX_PACKAGE_FILE)
            total += len(raw)
            require(total <= MAX_PACKAGE, 'capability_package_custody')
            yield relative, raw, meta['executable']

    def snapshot(self, name, invocation, staging, watcher=False):
        """Populate a private chroot from the exact bytes hashed on this read."""
        self.operation(name, watcher=watcher)
        directory = Path(tempfile.mkdtemp(prefix='runner-' + invocation + '-', dir=staging))
        root = directory / 'root'
        try:
            root.mkdir(mode=0o755)
            for relative, raw, executable in self.verified_payload():
                target = root / relative
                target.parent.mkdir(mode=0o755, parents=True, exist_ok=True)
                target.write_bytes(raw)
                target.chmod(0o555 if executable else 0o444)
            gate = directory / 'admission'
            gate.touch(mode=0o600)
            return Snapshot(directory, root, gate)
        except BaseException:
            shutil.rmtree(directory)
            raise


class Snapshot:
    def __init__(self, directory, root, gate):
        self.directory, self.root, self.gate = directory, root, gate
        self.retained = False



class Installed:
    """Root-owned inventory the train writes after a verified install."""

    def __init__(self, path, custody=_root_custody, accepted=ACCEPTED_RELEASES):
        self.path, self.custody, self.accepted = Path(path), custody, Path(accepted)

    def read(self):
        """One fresh read per request; never kept across requests."""
        raw, _ = _read_protected(self.path, MAX_INVENTORY, self.custody)
        value = _json(raw, 'capability_inventory')
        require(type(value) is dict and set(value) == {'format', 'capabilities'}
                and value['format'] == INVENTORY_FORMAT and type(value['capabilities']) is dict,
                'capability_inventory')
        return value

    def get(self, capability, version, value=None):
        value = self.read() if value is None else value
        entry = value['capabilities'].get(capability)
        require(entry is not None, 'capability_not_installed')
        package = Package(capability, entry, self.custody)
        require(package.version == version, 'capability_installed_version_mismatch')
        raw, _ = _read_protected(self.accepted, MAX_INVENTORY, self.custody)
        record = _json(raw, 'capability_package_changed')
        selected = record.get('current') if type(record) is dict else None
        qualifying = self.accepted.with_name('qualifying-releases.json')
        if os.path.lexists(qualifying):
            pending_raw, _ = _read_protected(qualifying, MAX_INVENTORY, self.custody)
            pending = _json(pending_raw, 'capability_package_changed')
            require(type(selected) is dict and type(selected.get('lock_sha256')) is str
                    and type(pending) is dict and set(pending) == {'current', 'previous'}
                    and all(type(value) is dict for value in pending.values())
                    and selected.get('lock_sha256') in {value.get('lock_sha256') for value in pending.values()},
                    'capability_package_changed')
            selected = pending['current']
        require(type(selected) is dict and selected.get('lock_sha256') == package.evidence['release_lock_sha256']
                and type(selected.get('packages')) is list and any(
                    type(item) is dict and item.get('sha256') == package.evidence['package_sha256']
                    and item.get('source_sha') == package.evidence['source_commit']
                    and item.get('payload_sha256') == package.payload_digest
                    for item in selected['packages']), 'capability_package_changed')
        package.verify_manifest()
        return package


# --- Argument schemas ----------------------------------------------------------

SCHEMA_KEYWORDS = frozenset({'$schema', '$id', 'title', 'description', 'type', 'properties', 'required',
                             'additionalProperties', 'items', 'minItems', 'maxItems', 'minLength',
                             'maxLength', 'pattern', 'enum', 'const', 'minimum', 'maximum'})
SCHEMA_TYPES = frozenset({'object', 'array', 'string', 'integer', 'number', 'boolean', 'null'})


def check_schema(schema, depth=0):
    """Accept only the closed keyword subset the validator implements."""
    reason = 'capability_schema_unsupported'
    require(type(schema) is dict and depth < MAX_SCHEMA_DEPTH and set(schema) <= SCHEMA_KEYWORDS, reason)
    if 'type' in schema:
        kinds = schema['type'] if type(schema['type']) is list else [schema['type']]
        require(kinds and all(type(k) is str and k in SCHEMA_TYPES for k in kinds), reason)
    for key in ('minItems', 'maxItems', 'minLength', 'maxLength'):
        require(key not in schema or type(schema[key]) is int and schema[key] >= 0, reason)
    for key in ('minimum', 'maximum'):
        require(key not in schema or type(schema[key]) in (int, float), reason)
    if 'pattern' in schema:
        require(type(schema['pattern']) is str and len(schema['pattern']) <= 512, reason)
        try:
            re.compile(schema['pattern'])
        except (re.error, RecursionError):
            raise Refused(reason) from None
    require('enum' not in schema or type(schema['enum']) is list and schema['enum'], reason)
    require('required' not in schema or type(schema['required']) is list
            and all(type(k) is str for k in schema['required']), reason)
    if 'properties' in schema:
        require(type(schema['properties']) is dict, reason)
        for value in schema['properties'].values():
            check_schema(value, depth + 1)
    extra = schema.get('additionalProperties', True)
    require(type(extra) in (bool, dict), reason)
    if type(extra) is dict:
        check_schema(extra, depth + 1)
    if 'items' in schema:
        check_schema(schema['items'], depth + 1)


def _is(kind, value):
    if kind == 'object':
        return type(value) is dict
    if kind == 'array':
        return type(value) is list
    if kind == 'string':
        return type(value) is str
    if kind == 'integer':
        return type(value) is int
    if kind == 'number':
        return type(value) in (int, float)
    if kind == 'boolean':
        return type(value) is bool
    return value is None


def validate_arguments(schema, value, depth=0):
    """Validate operation arguments against a checked schema; refuse on any miss."""
    reason = 'capability_arguments_invalid'
    require(depth < MAX_SCHEMA_DEPTH, reason)
    if 'type' in schema:
        kinds = schema['type'] if type(schema['type']) is list else [schema['type']]
        require(any(_is(kind, value) for kind in kinds), reason)
    if 'enum' in schema:
        require(canonical(value) in {canonical(item) for item in schema['enum']}, reason)
    if 'const' in schema:
        require(canonical(value) == canonical(schema['const']), reason)
    if type(value) is str:
        require(len(value) >= schema.get('minLength', 0), reason)
        require('maxLength' not in schema or len(value) <= schema['maxLength'], reason)
        # The whole string must match: `$` alone would also accept a trailing newline.
        require('pattern' not in schema or re.fullmatch(schema['pattern'], value) is not None, reason)
    if type(value) in (int, float):
        require('minimum' not in schema or value >= schema['minimum'], reason)
        require('maximum' not in schema or value <= schema['maximum'], reason)
    if type(value) is list:
        require(len(value) >= schema.get('minItems', 0), reason)
        require('maxItems' not in schema or len(value) <= schema['maxItems'], reason)
        if 'items' in schema:
            for item in value:
                validate_arguments(schema['items'], item, depth + 1)
    if type(value) is dict:
        properties = schema.get('properties', {})
        require(set(schema.get('required', ())) <= set(value), reason)
        extra = schema.get('additionalProperties', True)
        for key, item in value.items():
            if key in properties:
                validate_arguments(properties[key], item, depth + 1)
            else:
                require(extra is not False, reason)
                if type(extra) is dict:
                    validate_arguments(extra, item, depth + 1)



_VALIDATOR = """
import json, sys
sys.path.insert(0, sys.argv[1])
from codex_service.capability_gateway import validate_arguments, Refused
try:
    validate_arguments(*json.load(sys.stdin.buffer))
except Refused:
    sys.exit(2)
"""


def validate_in_subprocess(schema, arguments, deadline_ms):
    timeout = min(VALIDATION_TIMEOUT_S, deadline_ms / 1000 - time.time())
    require(timeout > 0, 'capability_deadline_passed')
    try:
        result = subprocess.run([sys.executable, '-I', '-S', '-B', '-c', _VALIDATOR,
                                 str(Path(__file__).resolve().parents[1])],
                                input=canonical([schema, arguments]), timeout=timeout,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                env={'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'}, check=False)
    except subprocess.TimeoutExpired:
        raise Refused('capability_schema_validation_timeout') from None
    except OSError:
        raise Refused('capability_schema_validation_unavailable') from None
    require(result.returncode != 2, 'capability_arguments_invalid')
    require(result.returncode == 0, 'capability_schema_validation_unavailable')

# --- Runner --------------------------------------------------------------------

RUNNER_ENV = {'PATH': '/usr/sbin:/usr/bin', 'LANG': 'C.UTF-8'}
STOP_BUDGET_S = 5
# Leave the poller time to release its snapshot and exit before the manager joins.
SHUTDOWN_JOIN_MARGIN_S = 0.25
NFT = '/usr/sbin/nft'
SLICE = 'system.slice'
CGROUPS = Path('/sys/fs/cgroup') / SLICE
# The condition is trusted host code. The capability itself runs in the chroot.
ADMISSION = ('+/usr/bin/python3 -I -S -B -c "import os,sys,time; '
             'sys.exit(255*int(time.time_ns()//1000000 >= int(sys.argv[1]) or '
             'not os.path.isfile(sys.argv[2])))"')


class Plan:
    def __init__(self, package, operation, mounts, endpoints, credentials, identity):
        self.package, self.operation = package, operation
        self.mounts, self.endpoints = tuple(mounts), tuple(endpoints)
        self.credentials, self.identity = tuple(credentials), identity
        self.operator_alerts = False
        self.owner_notice = False
        self.watcher = False


class SystemdRunner:
    """One bounded, isolated transient unit per invocation (runner ABI v1)."""

    FIELDS = frozenset({'systemd_run', 'systemctl', 'areas', 'read_only_files', 'egress', 'identities',
                        'credential_socket', 'core_read_peer', 'owner_notice_peer', 'model_switch'})
    environment = RUNNER_ENV
    delivery_python = Path('/usr/bin/python3')
    unit_name = staticmethod(lambda invocation: unit_name(invocation))

    def __init__(self, config, custody=_root_custody, delivery_reader=None):
        validate_runner(config)
        self.systemd_run, self.systemctl = config['systemd_run'], config['systemctl']
        self.nft, self.custody = NFT, custody
        self.areas = dict(config.get('areas', {}))
        self.read_only_files = {area: dict(files) for area, files in config.get('read_only_files', {}).items()}
        self.egress = {name: (ipaddress.ip_address(row['address']), row['port'])
                       for name, row in config.get('egress', {}).items()}
        self.identities = dict(config.get('identities', {}))
        self.credential_socket = config.get('credential_socket')
        self.core_read_peer = config.get('core_read_peer')
        self.owner_notice_peer = config.get('owner_notice_peer')
        self.delivery_reader = delivery_reader
        self.model_switch = config.get('model_switch')
        self.unconfirmed = {}

    def prepare(self, package, name, watcher=False):
        mounts, endpoints, credentials, core_read = {}, set(), [], False
        permissions = package.operation(name, watcher=watcher)['permissions']
        owner_enqueue = not watcher and package.id == OWNER_ENQUEUE and name == 'enqueue'
        for permission in permissions:
            kind, verb, target = permission.split(':')
            if kind == 'fs' and verb in ('read', 'write'):
                if verb == 'read' and target in self.read_only_files:
                    for relative, source in self.read_only_files[target].items():
                        mounts[target + '/' + relative] = (source, False, _pin_regular_file)
                else:
                    require(not watcher and target in self.areas, 'capability_permission_unsupported')
                    writable = verb == 'write' or mounts.get(target, ('', False))[1]
                    mounts[target] = (self.areas[target], writable, _pin_directory)
            elif kind == 'net' and verb == 'egress':
                require(target in self.egress, 'capability_permission_unsupported')
                endpoints.add(self.egress[target])
            elif kind == 'core' and verb == 'read' and self.core_read_peer is not None:
                core_read = True
            elif permission == OPERATOR_ALERT_PERMISSION:
                # The sandbox gets no additional mounts or credential for this effect.
                continue
            elif permission == OWNER_NOTICE_PERMISSION:
                require((watcher or owner_enqueue) and self.owner_notice_peer is not None,
                        'capability_permission_unsupported')
            elif permission == 'credential:read:granted':
                require(self.credential_socket is not None, 'capability_credentials_unavailable')
                credentials = list(package.secrets)
            else:
                raise Refused('capability_permission_unsupported')
        user = self.identities.get(package.id)
        identity = self.dedicated_identity(user) if user is not None else None
        if package.state is not None and not owner_enqueue:
            mounts['state'] = (package.state, True, _pin_directory)
        require(identity is not None or not endpoints and all(not writable for _, writable, _ in mounts.values()),
                'capability_runner_identity')
        if core_read:
            exact_files_only = all(pin is _pin_regular_file for _, _, pin in mounts.values())
            stateful_watcher = (watcher and identity is not None and package.state is not None
                                and all(target == 'state' or pin is _pin_regular_file
                                        for target, (_, _, pin) in mounts.items())
                                and not credentials)
            require(not endpoints and (stateful_watcher or
                    identity is None and (not mounts or exact_files_only and not credentials)),
                    'capability_read_runner_isolation')
        plan = Plan(package, name, mounts.items(), sorted(endpoints, key=lambda x: (x[0].version, x[0], x[1])),
                    credentials, identity)
        plan.core_read = core_read
        plan.operator_alerts = OPERATOR_ALERT_PERMISSION in permissions
        plan.owner_notice = OWNER_NOTICE_PERMISSION in permissions
        if plan.owner_notice:
            delivery_runner = watcher and package.id == OWNER_DELIVERY_WATCHER and plan.operator_alerts
            producer = not plan.operator_alerts and (
                owner_enqueue or watcher and package.state is not None)
            require(identity is not None and not endpoints and not credentials and (delivery_runner or producer),
                    'capability_owner_notice_isolation')
        plan.watcher = watcher
        plan.result_limit = MAX_RESULT
        return plan

    def prepare_model_switch(self, package, name, arguments, conversation, owner):
        reason = 'capability_model_switch_unavailable'
        require(self.model_switch is not None and self.model_switch['owner'] == owner
                and package.id == model_switch_runner.CAPABILITY
                and package.operation(name)['permissions'] == [model_switch_runner.PERMISSIONS[name]]
                and not package.secrets and package.state is None, reason)
        if name == 'run':
            try:
                model_switch_runner.timeout(arguments, conversation)
            except ValueError:
                raise Refused('capability_schema_invalid') from None
        else:
            require(arguments == {}, 'capability_schema_invalid')
        plan = Plan(package, name, (), (), (), None)
        plan.model_switch = True
        return plan

    def dedicated_identity(self, user):
        try:
            account = pwd.getpwnam(user)
            groups = os.getgrouplist(user, account.pw_gid)
        except (KeyError, OSError):
            raise Refused('capability_runner_identity') from None
        require(account.pw_uid > 0 and account.pw_gid > 0 and groups == [account.pw_gid]
                and account.pw_shell in ('/usr/sbin/nologin', '/sbin/nologin', '/bin/false', '/usr/bin/false')
                and all(other.pw_uid != account.pw_uid or other.pw_name == user for other in pwd.getpwall()),
                'capability_runner_identity')
        return account.pw_uid, account.pw_gid

    def delivery_runtime(self, root, mounts):
        """Stage the paired Store reader, its mount identities and its Python runtime."""
        require(self.delivery_reader is not None, 'capability_runner_unavailable')
        source, digest = self.delivery_reader
        self.custody(source)
        destination = root / DELIVERY_READER
        require(not destination.exists(), 'capability_package_custody')
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
        with destination.open('rb') as binary:
            require(hashlib.file_digest(binary, 'sha256').hexdigest() == digest,
                    'capability_package_changed')
        destination.chmod(0o555)

        identities = {}
        for target, (fd, writable) in mounts:
            if target.startswith('delivery-evidence/'):
                info = os.fstat(fd)
                require(not writable and stat.S_ISREG(info.st_mode), 'capability_runner_area_custody')
                identities['/areas/' + target] = [info.st_dev, info.st_ino]
        with (root / DELIVERY_MOUNTS).open('xb') as manifest:
            manifest.write(canonical(identities))
        (root / DELIVERY_MOUNTS).chmod(0o444)

        for target, path in self.delivery_runtime_files().items():
            path = path.resolve(strict=True)
            self.custody(path)
            staged = root / target.relative_to('/')
            staged.parent.mkdir(parents=True, exist_ok=True)
            with staged.open('xb') as output, path.open('rb') as source_file:
                shutil.copyfileobj(source_file, output)
            staged.chmod(0o555 if os.access(path, os.X_OK) else 0o444)

    def delivery_runtime_files(self):
        arch = os.uname().machine
        loaders = {'x86_64': '/lib64/ld-linux-x86-64.so.2',
                   'aarch64': '/lib/ld-linux-aarch64.so.1'}
        require(arch in loaders, 'capability_runner_unavailable')
        libraries = ('libc.so.6', 'libm.so.6', 'libgcc_s.so.1', 'libz.so.1', 'libexpat.so.1',
                     'libbz2.so.1.0', 'liblzma.so.5', 'libssl.so.3', 'libcrypto.so.3', 'libuuid.so.1')
        interpreter = self.delivery_python.resolve(strict=True)
        self.custody(interpreter)
        try:
            raw = subprocess.check_output([interpreter, '-I', '-S', '-B', '-c', DELIVERY_PYTHON_IMPORTS],
                                          env=RUNNER_ENV, timeout=5, stderr=subprocess.DEVNULL)
            stdlib, modules = _json(raw, 'capability_runner_unavailable')
        except (OSError, ValueError, subprocess.SubprocessError):
            raise Refused('capability_runner_unavailable') from None
        require(stdlib == '/usr/lib/' + interpreter.name and type(modules) is list and len(modules) <= 128,
                'capability_runner_unavailable')
        paths = {Path(path): Path(path) for path in (
            loaders[arch], '/usr/share/zoneinfo/Europe/Berlin',
            *('/lib/' + arch + '-linux-gnu/' + lib for lib in libraries),
        )}
        paths[Path('/usr/bin/python3')] = interpreter
        for module in modules:
            _match(PACKAGE_PATH, module, 256, 'capability_runner_unavailable')
            path = Path(stdlib) / module
            require(path.suffix in ('.py', '.so'), 'capability_runner_unavailable')
            paths[path] = path
        return paths

    def command(self, plan, snapshot, mounts, invocation, conversation, deadline_ms, remaining_ms, delivery=None):
        unit = unit_name(invocation)
        gate = _literal_path(str(snapshot.gate), 'capability_runner_configuration')
        if getattr(plan, 'model_switch', False):
            # Use only the broker's fixed launcher, never an executable from
            # the capability payload. The tool needs the host namespaces.
            launcher = str(Path(model_switch_runner.__file__).resolve())
            self.custody(launcher)
            properties = ['Slice=' + SLICE, 'KillMode=control-group', 'SendSIGKILL=yes',
                          'TimeoutStopSec=2s', 'TimeoutStartSec=%dms' % remaining_ms,
                          'RuntimeMaxSec=%dms' % remaining_ms, 'WorkingDirectory=/',
                          'LimitCORE=0', 'NoNewPrivileges=yes',
                          'ConditionPathExists=' + gate, 'ExecCondition=%s %d %s' % (ADMISSION, deadline_ms, gate)]
            return unit, [self.systemd_run, '--quiet', '--wait', '--pipe', '--service-type=exec',
                          '--unit=' + unit, *('--property=' + p for p in properties),
                          '--', '/usr/bin/python3', '-I', '-S', '-B', launcher,
                          plan.operation, conversation, str(deadline_ms), self.model_switch['tool_sha256']]
        properties = [*HARDENING, 'Slice=' + SLICE, 'KillMode=control-group', 'SendSIGKILL=yes',
                      'TimeoutStopSec=2s', 'TimeoutStartSec=%dms' % remaining_ms,
                      'RuntimeMaxSec=%dms' % remaining_ms,
                      'RootDirectory=' + str(snapshot.root), 'RootDirectoryStartOnly=yes', 'WorkingDirectory=/', 'MountAPIVFS=no', 'PrivateMounts=yes',
                      'TemporaryFileSystem=/tmp:mode=1777,nosuid,nodev,noexec /var/tmp:mode=1777,nosuid,nodev,noexec',
                      'InaccessiblePaths=-+/proc -+/sys', 'NoExecPaths=-+/areas -+/state',
                      'ConditionPathExists=' + gate, 'ExecCondition=%s %d %s' % (ADMISSION, deadline_ms, gate)]
        if plan.watcher and plan.package.id in DELIVERY_READERS:
            self.delivery_runtime(snapshot.root, mounts)
        if plan.identity is None:
            properties.append('DynamicUser=yes')
        else:
            properties.extend(('User=%d' % plan.identity[0], 'Group=%d' % plan.identity[1]))
        if delivery is not None:
            timer = dispatch.guard_name(unit) + '.timer'
            properties.extend(('BindsTo=' + timer, 'After=' + timer, 'KillSignal=SIGKILL'))
        peers = []
        if delivery is not None and delivery.get('core_read'):
            peers.append((delivery['socket'], dispatch.RUNNER_SOCKET, delivery['gid']))
        if delivery is not None and delivery.get('owner_notice'):
            peer = delivery['owner_notice']
            peers.append((peer['socket'], OWNER_NOTICE_SOCKET, peer['gid']))
        if peers:
            properties.extend(('PrivateNetwork=yes', 'RestrictAddressFamilies=AF_UNIX', 'IPAddressDeny=any',
                               'SupplementaryGroups=' + ' '.join(map(str, sorted({p[2] for p in peers})))))
            properties.extend('BindReadOnlyPaths=' + source + ':' + destination for source, destination, _ in peers)
        elif plan.endpoints:
            properties.append('RestrictAddressFamilies=AF_INET AF_INET6')
        else:
            properties.extend(('PrivateNetwork=yes', 'RestrictAddressFamilies=AF_INET AF_INET6',
                               'IPAddressDeny=any', 'SystemCallFilter=~socket socketpair'))
        for target, (fd, writable) in mounts:
            destination = '/state' if target == 'state' else '/areas/' + target
            source = '/proc/%d/fd/%d' % (os.getpid(), fd)
            properties.append('%s=%s:%s:norbind' %
                              ('BindPaths' if writable else 'BindReadOnlyPaths', source, destination))
            if writable:
                properties.append('ReadWritePaths=+' + destination)
        if delivery is not None:
            properties.extend('LoadCredential=%s:%s' % (name, path) for name, path in delivery['files'].items())
        else:
            require(not plan.credentials, 'capability_credentials_unavailable')
        environment = {'ORKESTR_CAPABILITY_ID': plan.package.id, 'ORKESTR_CAPABILITY_VERSION': plan.package.version,
                       'ORKESTR_CAPABILITY_OPERATION': plan.operation, 'ORKESTR_CAPABILITY_INVOCATION': invocation,
                       'ORKESTR_CAPABILITY_CONVERSATION': conversation,
                       'ORKESTR_CAPABILITY_DEADLINE_MS': str(deadline_ms)}
        if delivery is not None and delivery.get('core_read'):
            environment['ORKESTR_CORE_READ_SOCKET'] = dispatch.RUNNER_SOCKET
            environment['ORKESTR_CORE_READ_UID'] = str(delivery['uid'])
        return unit, [self.systemd_run, '--quiet', '--wait', '--pipe', '--service-type=exec',
                      '--unit=' + unit, *('--property=' + p for p in properties),
                      *('--setenv=%s=%s' % item for item in sorted(environment.items())),
                      '--', '/bin/' + plan.operation]

    def firewall(self, uid, endpoints, timeout, invocation=None):
        """Install the whole UID policy atomically before systemd receives a start."""
        table = ('orkestr_cap_%d' % uid if invocation is None else 'orkestr_cap_' + uuid.UUID(invocation).hex)
        if not endpoints:
            rules = 'delete table inet %s\n' % table
        else:
            rules = 'create table inet %s\n' % table
            rules += 'add chain inet %s output { type filter hook output priority 300; policy accept; }\n' % table
            for address, port in endpoints:
                family = 'ip' if address.version == 4 else 'ip6'
                rules += 'add rule inet %s output meta skuid %d %s daddr %s tcp dport %d accept\n' % (
                    table, uid, family, address, port)
            rules += 'add rule inet %s output meta skuid %d drop\n' % (table, uid)
        try:
            result = subprocess.run([self.nft, '-f', '-'], input=rules.encode('ascii'),
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                    timeout=timeout, env=RUNNER_ENV, check=False)
        except (OSError, subprocess.SubprocessError):
            raise Refused('capability_egress_unavailable') from None
        require(result.returncode == 0, 'capability_egress_unavailable')

    def clear_firewall(self, uid, invocation):
        self.custody(self.nft)
        table = 'orkestr_cap_' + uuid.UUID(invocation).hex
        result = subprocess.run([self.nft, 'list', 'tables'], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=STOP_BUDGET_S, env=RUNNER_ENV, check=False)
        require(result.returncode == 0, 'capability_egress_unavailable')
        if ('table inet ' + table).encode('ascii') in result.stdout.splitlines():
            self.firewall(uid, (), STOP_BUDGET_S, invocation)

    def run(self, plan, snapshot, invocation, conversation, arguments, deadline_ms, job, delivery=None):
        deadline = min(deadline_ms, job.deadline_ms)
        remaining = deadline - int(time.time() * 1000)
        require(remaining > 0, 'capability_deadline_passed')
        mounts, firewall_installed = [], False
        unit = unit_name(invocation)
        require(not self.unconfirmed, 'capability_runner_unavailable')
        try:
            self.custody(self.systemd_run)
            self.custody(self.systemctl)
            if plan.endpoints:
                self.custody(self.nft)
            for target, (path, writable, pin) in plan.mounts:
                try:
                    if plan.watcher and target == 'state':
                        dispatch.protected_directories(Path(path).parent, 0)
                    fd = pin(path)
                except FileNotFoundError:
                    if pin is _pin_regular_file and _removed_sidecar(target, path, plan.mounts):
                        continue
                    raise Refused('capability_runner_area_custody') from None
                except OSError:
                    raise Refused('capability_runner_area_custody') from None
                mounts.append((target, (fd, writable)))
                if plan.watcher and target == 'state':
                    info = os.fstat(fd)
                    require((info.st_uid, info.st_gid) == plan.identity and stat.S_IMODE(info.st_mode) == 0o700,
                            'capability_runner_area_custody')
            if plan.endpoints:
                self.firewall(plan.identity[0], plan.endpoints, remaining / 1000,
                              invocation if delivery is not None else None)
                firewall_installed = True
            with job.lock:
                require(not job.cancelled.is_set(), 'capability_call_cancelled')
                remaining = deadline - int(time.time() * 1000)
                require(remaining > 0, 'capability_deadline_passed')
                _, argv = self.command(plan, snapshot, mounts, invocation, conversation, deadline, remaining, delivery)
                job.gate = snapshot.gate
                job.dispatched = True
            try:
                process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                           stderr=subprocess.DEVNULL, close_fds=True, env=RUNNER_ENV)
            except OSError:
                # The local launcher did not exec and could not submit a start.
                job.dispatched = False
                raise Refused('capability_runner_unavailable') from None
            try:
                output, eof = (exchange(process, arguments, deadline, job.cancelled)
                               if plan.result_limit == MAX_RESULT else
                               exchange(process, arguments, deadline, job.cancelled, plan.result_limit))
                code = self.wait_launcher(process, deadline, job.cancelled) if eof else None
                expired = dispatch.millis() >= deadline - (dispatch.STOP_MARGIN_MS if delivery is not None else 0)
            finally:
                # Until proven stopped, preserve the snapshot, bind descriptors and firewall.
                snapshot.retained = True
                self.unconfirmed[unit] = mounts
                try:
                    snapshot.gate.unlink(missing_ok=True)
                finally:
                    if self.halt(unit, process, job.shutdown_deadline):
                        del self.unconfirmed[unit]
                        snapshot.retained = delivery is not None
            require(unit not in self.unconfirmed, 'capability_runner_unknown')
            if job.cancelled.is_set() or expired:
                return ('cancelled' if job.cancelled.is_set() else 'timed_out'), None
            if output is None:
                return 'failed', {'kind': 'capability_result_bound'}
            try:
                value = _json(output, 'capability_result_invalid')
                require(type(value) is dict, 'capability_result_invalid')
            except Refused:
                return 'failed', {'kind': 'capability_result_invalid'}
            return ('succeeded' if code == 0 else 'failed'), value
        finally:
            if unit not in self.unconfirmed:
                for _, (fd, _) in mounts:
                    os.close(fd)
                if firewall_installed and delivery is None:
                    self.firewall(plan.identity[0], (), STOP_BUDGET_S)

    def wait_launcher(self, process, deadline_ms, cancelled):
        while not cancelled.is_set():
            remaining = deadline_ms / 1000 - time.time()
            if remaining <= 0:
                return None
            try:
                return process.wait(timeout=min(remaining, 0.1))
            except subprocess.TimeoutExpired:
                continue
        return None

    def halt(self, unit, process, shutdown_deadline=None):
        """Fence the launcher, stop this unit and require an empty cgroup."""
        deadline = time.monotonic() + STOP_BUDGET_S
        if shutdown_deadline is not None:
            deadline = min(deadline, shutdown_deadline - CORE_TIMEOUT_S)
        completed = process.poll() == 0
        try:
            if process.returncode is None:
                process.kill()
            process.wait(timeout=max(0.01, deadline - time.monotonic()))
            stop = self.systemctl_call(['stop', unit], deadline)
            state = self.systemctl_call(['show', '--property=LoadState,ActiveState,Job,ControlGroup', unit], deadline)
            if state.returncode:
                return False
            fields = dict(line.split('=', 1) for line in state.stdout.decode('ascii').splitlines() if '=' in line)
            if fields.get('Job') != '' or fields.get('ActiveState') not in ('inactive', 'failed'):
                return False
            if fields.get('LoadState') == 'not-found':
                # A pending start may still be in transit if the launcher never acknowledged it.
                if not completed and stop.returncode:
                    return False
            elif stop.returncode or fields.get('LoadState') != 'loaded':
                return False
            group = fields.get('ControlGroup')
            if group not in ('', '/%s/%s' % (SLICE, unit)) or not self.empty_cgroup(unit):
                return False
            if fields.get('ActiveState') == 'failed':
                try:
                    self.systemctl_call(['reset-failed', unit], deadline)
                except (OSError, subprocess.SubprocessError):
                    pass
            return True
        except (OSError, UnicodeError, subprocess.SubprocessError):
            return False

    def systemctl_call(self, arguments, deadline):
        self.custody(self.systemctl)
        return subprocess.run([self.systemctl, *arguments], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, timeout=max(0.01, deadline - time.monotonic()),
                              env=RUNNER_ENV, check=False)

    @staticmethod
    def cgroup_path(unit):
        return CGROUPS / unit

    @staticmethod
    def cgroup_available():
        return CGROUPS.parent.joinpath('cgroup.controllers').is_file()

    def confirm_stopped(self, unit):
        deadline = time.monotonic() + STOP_BUDGET_S
        try:
            self.systemctl_call(['stop', unit], deadline)
            state = self.systemctl_call(['show', '--property=LoadState,ActiveState,Job,ControlGroup', unit], deadline)
            fields = dict(line.split('=', 1) for line in state.stdout.decode('ascii').splitlines() if '=' in line)
            return state.returncode == 0 and fields.get('LoadState') in ('loaded', 'not-found') \
                and fields.get('ActiveState') in ('inactive', 'failed') and fields.get('Job') == '' \
                and fields.get('ControlGroup') in ('', '/%s/%s' % (SLICE, unit)) and self.empty_cgroup(unit)
        except (OSError, UnicodeError, subprocess.SubprocessError):
            return False

    def disarm(self, unit):
        guard = dispatch.guard_name(unit)
        self.systemctl_call(['stop', guard + '.timer', guard + '.service'], time.monotonic() + STOP_BUDGET_S)

    def deliver(self, plan, snapshot, call, authorization):
        reason = 'capability_credentials_unavailable'
        names = authorization.get('credentials')
        require(type(names) is list and sorted(names) == sorted(plan.credentials), reason)
        delivery = {'files': {}}
        token = authorization.get('core_read')
        require((token is not None) == plan.core_read, reason)
        if plan.owner_notice:
            peer = self.owner_notice_peer
            path = Path(peer['socket'])
            dispatch.protected_directories(path.parent, 0)
            info = path.lstat()
            require(stat.S_ISSOCK(info.st_mode) and info.st_uid == 0 and info.st_gid == peer['gid']
                    and stat.S_IMODE(info.st_mode) == 0o660, 'capability_owner_notice_unavailable')
            delivery['owner_notice'] = peer
        values = {}
        if token is not None:
            peer = self.core_read_peer
            path = Path(peer['socket'])
            dispatch.protected_directories(path.parent, peer['uid'])
            info = path.lstat()
            require(stat.S_ISSOCK(info.st_mode) and info.st_uid == peer['uid']
                    and info.st_gid == peer['gid'] and stat.S_IMODE(info.st_mode) == 0o660, reason)
            delivery.update(core_read=True, socket=str(path), uid=peer['uid'], gid=peer['gid'])
            values['core-read'] = _hex(token, 64, reason).encode('ascii')
        for name in names:
            require(name != 'core-read', reason)
            timeout = min(CORE_TIMEOUT_S, (call['deadline_at_ms'] - dispatch.millis()) / 1000)
            require(timeout > 0, 'capability_deadline_passed')
            request = {'format': 1, 'invocation': call['invocation'], 'scope': call['scope'],
                       'unit': unit_name(call['invocation']), 'id': plan.package.id,
                       'version': plan.package.version, 'operation': plan.operation,
                       'name': name, 'deadline_at_ms': call['deadline_at_ms']}
            values[name] = dispatch.provider_secret(Path(self.credential_socket), request, timeout)
        for name, raw in values.items():
            path = snapshot.directory / ('credential-' + name)
            dispatch.write_private(path, raw)
            delivery['files'][name] = _literal_path(str(path), reason)
        return delivery

    def empty_cgroup(self, unit):
        if not CGROUPS.parent.joinpath('cgroup.controllers').is_file():
            return False
        try:
            return 'populated 0' in (CGROUPS / unit / 'cgroup.events').read_text().splitlines()
        except FileNotFoundError:
            return not (CGROUPS / unit).exists()


def unit_name(invocation):
    identifier(invocation)
    return 'orkestr-cap-' + invocation + '.service'


def exchange(process, payload, deadline_ms, cancelled, result_limit=MAX_RESULT):
    """Write the arguments and read the bounded result until EOF or deadline.

    Returns (bytes or None when the output exceeded the bound, finished)."""
    selector = selectors.DefaultSelector()
    os.set_blocking(process.stdin.fileno(), False)
    os.set_blocking(process.stdout.fileno(), False)
    pending, output = memoryview(payload), bytearray()
    selector.register(process.stdout, selectors.EVENT_READ)
    if pending:
        selector.register(process.stdin, selectors.EVENT_WRITE)
    else:
        process.stdin.close()
    try:
        while True:
            remaining = deadline_ms / 1000 - time.time()
            if remaining <= 0 or cancelled.is_set():
                return None, False
            for key, _ in selector.select(min(remaining, 0.1)):
                if key.fileobj is process.stdin:
                    try:
                        written = os.write(process.stdin.fileno(), pending[:65536])
                    except BlockingIOError:
                        written = 0
                    except BrokenPipeError:
                        written = len(pending)
                    pending = pending[written:]
                    if not pending:
                        selector.unregister(process.stdin)
                        process.stdin.close()
                else:
                    chunk = os.read(process.stdout.fileno(), 65536)
                    if not chunk:
                        return (bytes(output) if len(output) <= result_limit else None), True
                    output.extend(chunk)
                    if len(output) > result_limit:
                        return None, False
    finally:
        selector.close()
        if not process.stdin.closed:
            process.stdin.close()
        process.stdout.close()


# --- Audit ---------------------------------------------------------------------

class Audit:
    """Append-only JSON lines in a Root-private directory. Never payloads."""

    FIELDS = ('at_ms', 'provider', 'conversation_id', 'capability', 'version', 'operation',
              'argument_sha256', 'invocation', 'outcome', 'reason', 'duration_ms')

    def __init__(self, directory, clock=time.time):
        self.directory, self.clock = Path(directory), clock
        self.directory.mkdir(mode=0o700, exist_ok=True)
        info = self.directory.lstat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid()
                and stat.S_IMODE(info.st_mode) == 0o700, 'capability_audit_custody')
        self.lock = threading.Lock()

    def record(self, **fields):
        require(set(fields) <= set(self.FIELDS) - {'at_ms'}, 'capability_audit_fields')
        row = {key: fields.get(key) for key in self.FIELDS}
        row['at_ms'] = int(self.clock() * 1000)
        require(row['outcome'] in (*OUTCOMES, 'refused', 'dispatching', 'replayed', 'unknown'),
                'capability_audit_fields')
        require(row['reason'] is None or type(row['reason']) is str and REASON.fullmatch(row['reason']),
                'capability_audit_fields')
        line = canonical(row) + b'\n'
        require(len(line) <= 2048, 'capability_audit_fields')
        name = time.strftime('%Y-%m-%d', time.gmtime(row['at_ms'] / 1000)) + '.jsonl'
        with self.lock:
            handle = os.open(self.directory / name, os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW
                             | os.O_CLOEXEC, 0o600)
            try:
                require(os.write(handle, line) == len(line), 'capability_audit_write')
                os.fsync(handle)
            finally:
                os.close(handle)


# --- Gateway -------------------------------------------------------------------

def request_uuid(scope, request_key, call):
    """Stable across an exact transport retry, so Core answers with the receipt."""
    stable = {k: scope.get(k) for k in ('owner_id', 'conversation_id', 'session_id', 'generation',
                                        'incarnation', 'provider', 'native_session_id', 'resume_setup_id', 'run_id', 'dispatch_fence')}
    digest = hashlib.sha256(canonical({'scope': stable, 'key': request_key, 'call': call})).digest()
    return str(uuid.UUID(bytes=digest[:16], version=4))


def bounded(value):
    require(len(canonical(value)) <= MAX_REPLY, 'capability_reply_bound')
    return value


class Job:
    """One gateway request on a worker thread; the manager loop never blocks."""

    def __init__(self, gateway, tool, scope, arguments, request_key, deadline_ms):
        self.gateway, self.tool, self.scope = gateway, tool, scope
        self.arguments, self.request_key, self.deadline_ms = arguments, request_key, deadline_ms
        self.lock = threading.Lock()
        self.done = threading.Event()
        self.value = self.error = self.gate = None
        self.cancelled = threading.Event()
        self.shutdown_deadline = None
        self.dispatched = False
        self.thread = threading.Thread(target=self._run, name='capability-gateway', daemon=True)

    def _run(self):
        try:
            self.value = self.gateway.serve(self.tool, self.scope, self.arguments, self.request_key, self)
        except Refused as error:
            self.error = reason_of(error)
        except Exception:
            self.error = 'capability_gateway_failed'
        finally:
            self.done.set()

    def cancel(self, shutdown_deadline=None):
        with self.lock:
            if shutdown_deadline is not None:
                self.shutdown_deadline = shutdown_deadline
            self.cancelled.set()
            if self.gate is not None:
                try:
                    self.gate.unlink(missing_ok=True)
                except OSError:
                    pass  # The worker still stops and verifies the unit.


class Route:
    """Host route file that keeps gated watchers idle until it names Core.

    A host shares this file with the legacy units that a gated watcher
    replaces. The broker claims a gated watcher only while the file is a
    regular file owned by `trusted_uid`, not writable by group or others,
    inside a directory with the same two properties, valid, and in mode
    `core`. Any other state, including a missing file,
    leaves the row with the legacy runtime. The broker then does not claim the
    watcher, and Core keeps its run due until a later pass claims it.
    """

    def __init__(self, config, trusted_uid=0):
        self.path = config['file']
        self.rows = dict(config['rows'])
        self.trusted_uid = trusted_uid

    def gated(self, capability):
        return capability in self.rows

    def mode(self):
        try:
            directory = os.lstat(os.path.dirname(self.path))
        except OSError:
            return 'legacy'
        if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != self.trusted_uid
                or directory.st_mode & 0o022):
            return 'legacy'
        try:
            fd = os.open(self.path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
        except OSError:
            return 'legacy'
        try:
            info = os.fstat(fd)
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != self.trusted_uid
                    or info.st_mode & 0o022 or info.st_size > MAX_ROUTE):
                return 'legacy'
            raw = os.read(fd, MAX_ROUTE + 1)
        except OSError:
            return 'legacy'
        finally:
            os.close(fd)
        try:
            value = json.loads(raw)
        except ValueError:
            return 'legacy'
        if (type(value) is not dict or frozenset(value) not in ROUTE_KEYS or len(raw) > MAX_ROUTE
                or value['format'] != ROUTE_FORMAT or value['mode'] not in ('legacy', 'core')):
            return 'legacy'
        if 'changed_at_ms' in value and not (
                type(value['changed_at_ms']) is int and value['changed_at_ms'] > 0
                and type(value['changed_by']) is str and ROUTE_BY.fullmatch(value['changed_by'])):
            return 'legacy'
        return value['mode']


class Gateway:
    def __init__(self, core, installed, runner, audit, timeout_ms=DEFAULT_TIMEOUT_MS,
                 clock=time.time, slots=MAX_CONCURRENT, journal=None, watchers=(), recovery_only=False,
                 core_calls=False, route=None):
        require(type(timeout_ms) is int and 1000 <= timeout_ms <= 25000, 'capability_gateway_timeout')
        self.core, self.installed, self.runner, self.audit = core, installed, runner, audit
        self.route = route
        self.timeout_ms, self.clock = timeout_ms, clock
        self.slots = threading.BoundedSemaphore(slots)
        self.journal = None if recovery_only else journal
        self.lock = threading.Lock()
        self.stopping = threading.Event()
        self.shutdown_deadline = None
        self.workers = []
        self.jobs = []
        self.watcher_job = None
        self.core_call_job = None
        workers = []
        if journal is not None:
            workers.append(threading.Thread(target=self.reconcile, args=(journal,),
                                           name='capability-recovery', daemon=True))
        if watchers and self.journal is not None:
            workers.append(threading.Thread(target=self.watch, args=(watchers,),
                                           name='capability-watchers', daemon=True))
        if core_calls and self.journal is not None:
            workers.append(threading.Thread(target=self.poll_core_calls,
                                           name='capability-core-calls', daemon=True))
        try:
            for worker in workers:
                worker.start()
                self.workers.append(worker)
        except RuntimeError:
            self.close()
            raise

    def close(self):
        with self.lock:
            if self.shutdown_deadline is None:
                self.shutdown_deadline = time.monotonic() + 2 * STOP_BUDGET_S
            deadline = self.shutdown_deadline
            self.stopping.set()
            jobs = list(self.jobs)
            watcher, core_call = self.watcher_job, self.core_call_job
        if core_call is not None:
            core_call.cancel(deadline - SHUTDOWN_JOIN_MARGIN_S)
        if watcher is not None:
            watcher.cancel()
        for job in jobs:
            if job.thread.is_alive():
                job.cancel()
        workers = [*self.workers, *(job.thread for job in jobs)]
        for worker in workers:
            worker.join(max(0, deadline - time.monotonic()))
        require(not any(worker.is_alive() for worker in workers), 'capability_gateway_shutdown')

    def poll_core_calls(self):
        while not self.stopping.is_set():
            try:
                self.run_core_call()
            except (OSError, Refused, subprocess.SubprocessError):
                pass
            self.stopping.wait(1)

    def run_core_call(self):
        if self.stopping.is_set() or not self.slots.acquire(blocking=False):
            return
        snapshot = None
        try:
            claim = self.core.core_call(CORE_CALL_CLAIM, {}).get('claim')
            if claim is None:
                return
            require(type(claim) is dict and set(claim) == {
                'id', 'owner', 'conversation', 'capability', 'operation', 'arguments', 'package',
                'deadline_ms', 'claim'
            }, 'capability_authorization_reply')
            invocation = identifier(claim['id'])
            owner = identifier(claim['owner'])
            conversation = identifier(claim['conversation'])
            claim_id = identifier(claim['claim'])
            require((claim['capability'], claim['operation']) in (
                ('orkestr.coordinator-lanes', 'read'), (model_switch_runner.CAPABILITY, 'run'),
                (model_switch_runner.CAPABILITY, 'history'),
            ) and type(claim['deadline_ms']) is int and type(claim['package']) is dict,
                'capability_authorization_reply')
            deadline = claim['deadline_ms']
            job = Job(self, None, None, None, None, deadline)
            with self.lock:
                if self.stopping.is_set():
                    job.cancel(self.shutdown_deadline - SHUTDOWN_JOIN_MARGIN_S)
                self.core_call_job = job
            outcome, result = 'failed', None
            try:
                require(not job.cancelled.is_set(), 'capability_call_cancelled')
                package = self.installed.get(claim['capability'], claim['package'].get('version'))
                require(package.evidence == claim['package'], 'capability_package_custody')
                operation = package.operation(claim['operation'])['name']
                validate_in_subprocess(package.schema(operation), claim['arguments'], deadline)
                if package.id == model_switch_runner.CAPABILITY:
                    plan = self.runner.prepare_model_switch(package, operation, claim['arguments'], conversation, owner)
                else:
                    plan = self.runner.prepare(package, operation)
                plan.result_limit = MAX_CORE_CALL_RESULT
                snapshot = package.snapshot(operation, invocation, self.audit.directory)
                self.audit.record(provider='core', conversation_id=conversation, capability=package.id,
                                  version=package.version, operation=operation,
                                  argument_sha256=hashlib.sha256(canonical(claim['arguments'])).hexdigest(),
                                  invocation=invocation, outcome='dispatching', reason=None, duration_ms=0)
                outcome, result = self.runner.run(plan, snapshot, invocation, conversation,
                                                  canonical(claim['arguments']), deadline, job)
            except (OSError, Refused, subprocess.SubprocessError) as error:
                if job.dispatched and unit_name(invocation) in self.runner.unconfirmed:
                    return
                if reason_of(error) == 'capability_call_cancelled':
                    outcome = 'cancelled'
            if result is not None and len(canonical(result)) > MAX_CORE_CALL_RESULT:
                outcome, result = 'failed', None
            settlement = {'id': invocation, 'claim': claim_id, 'outcome': outcome, 'result': result}
            for attempts_left in (2, 1):
                attempt_deadline = None
                if job.shutdown_deadline is not None:
                    now = time.monotonic()
                    remaining = job.shutdown_deadline - now
                    if remaining <= 0:
                        break
                    # Preserve time for a retry if the first exchange times out.
                    attempt_deadline = now + min(CORE_TIMEOUT_S, remaining / attempts_left)
                try:
                    reply = self.core.core_call(CORE_CALL_SETTLE, settlement, deadline=attempt_deadline)
                    require(reply == {'settled': True}, 'capability_settlement_unknown')
                    break
                except Refused:
                    # Core can still record cancellation after the invocation deadline.
                    if outcome != 'cancelled' and dispatch.millis() >= deadline:
                        break
        finally:
            with self.lock:
                self.core_call_job = None
            try:
                if snapshot is not None and not snapshot.retained:
                    shutil.rmtree(snapshot.directory)
            finally:
                self.slots.release()

    def reconcile(self, journal):
        try:
            while not self.stopping.is_set():
                journal.reconcile(self.stopping)
                self.stopping.wait(2)
        finally:
            journal.close()

    def watch(self, watchers):
        while not self.stopping.is_set():
            # One route read per pass: every gated binding in a pass sees the same mode.
            legacy = self.route is not None and self.route.mode() != 'core'
            for binding in watchers:
                if self.stopping.is_set():
                    return
                if legacy and self.route.gated(binding['id']):
                    continue
                try:
                    self.run_watcher(binding)
                except (OSError, Refused, subprocess.SubprocessError):
                    continue
            self.stopping.wait(2)

    def run_watcher(self, binding):
        if not self.slots.acquire(blocking=False):
            return
        snapshot = None
        try:
            scope = {'owner_id': binding['owner'], 'conversation_id': binding['conversation'],
                     'provider': 'watcher', 'watcher_target': binding['target']}
            package = self.installed.get(binding['id'], binding['version'])
            plan = self.runner.prepare(package, binding['operation'], watcher=True)
            auth = self.core.dispatch_credentials(scope)
            claim = self.core.claim_watcher(binding, auth)
            if claim is None:
                return
            require(type(claim) is dict and type(claim.get('scope')) is dict
                    and type(claim.get('deadline_at_ms')) is int, 'capability_authorization_reply')
            attested = claim['scope']
            require(attested.get('owner') == binding['owner'] and attested.get('conversation') == binding['conversation'],
                    'capability_scope')
            scope.update(run_id=identifier(attested.get('run')), dispatch_fence=attested.get('fence'),
                         watcher=identifier(attested.get('watcher')))
            invocation = scope['run_id']
            snapshot = package.snapshot(plan.operation, invocation, self.audit.directory, watcher=True)
            job = Job(self, None, scope, None, None, claim['deadline_at_ms'])
            with self.lock:
                if self.stopping.is_set():
                    job.cancel()
                self.watcher_job = job
            audit = {'provider': 'watcher', 'conversation_id': scope['conversation_id'],
                     'capability': package.id, 'version': package.version, 'operation': plan.operation,
                     'argument_sha256': hashlib.sha256(b'{}').hexdigest()}
            started = time.monotonic()
            result = self.call_dispatch(scope, package, plan, snapshot, invocation, b'{}', audit, job,
                                        lambda: int((time.monotonic() - started) * 1000))
            if package.id == OWNER_DELIVERY_WATCHER:
                self.confirm_owner_delivery(result)
            return result
        finally:
            with self.lock:
                self.watcher_job = None
            if snapshot is not None and not snapshot.retained:
                shutil.rmtree(snapshot.directory)
            self.slots.release()

    def confirm_owner_delivery(self, result):
        """Return each committed post ID or Core refusal to the owner notice ingress."""
        frames = [{'event_id': event, 'post_id': identifier(post)}
                  for event, post in result.get('alert_post_ids', {}).items()]
        frames += [{'event_id': event, 'status': 'rejected'} for event in result.get('alert_refused', ())]
        for frame in frames:
            require(re.fullmatch(r'owner:[a-f0-9]{64}', frame['event_id']) is not None,
                    'capability_owner_delivery_event')
            path = Path(self.runner.owner_notice_peer['socket'])
            dispatch.protected_directories(path.parent, 0)
            with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
                peer.settimeout(4)
                peer.connect(str(path))
                _, uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                require(uid == 0, 'capability_owner_notice_unavailable')
                peer.sendall(canonical(frame))
                require(peer.recv(64) == b'{"status":"accepted"}', 'capability_owner_delivery_unconfirmed')

    def advertisements(self):
        return advertisements()

    def start(self, tool, scope, arguments, request_key, deadline_ms):
        request(tool, arguments)
        conversation_of(scope)
        job = Job(self, tool, scope, arguments, request_key, deadline_ms)
        with self.lock:
            require(not self.stopping.is_set(), 'capability_gateway_shutdown')
            self.jobs = [active for active in self.jobs if active.thread.is_alive()]
            job.thread.start()
            self.jobs.append(job)
        return job

    def serve(self, tool, scope, arguments, request_key, job):
        request(tool, arguments)
        if tool == LIST:
            return self.list(scope)
        if tool == DESCRIBE:
            return self.describe(scope, arguments)
        return self.call(scope, arguments, request_key, job)

    def granted(self, conversation):
        return [row for row in self.core.granted(conversation)
                if registry_eligible(row) and row['id'] != model_switch_runner.CAPABILITY]

    def entry(self, conversation, capability, version=None):
        """Ungranted, revoked, inactive, unhealthy and unknown look identical."""
        rows = [row for row in self.granted(conversation) if row['id'] == capability]
        require(len(rows) == 1, 'capability_not_found')
        require(version is None or rows[0]['version'] == version, 'capability_version_mismatch')
        return rows[0]

    def readiness(self, scope, package):
        try:
            for _ in package.verified_payload():
                pass
            require(self.core.dispatch_available(scope), 'capability_dispatch_unavailable')
        except Refused as error:
            return discovery_status(reason_of(error))
        return discovery_status()

    def list(self, scope):
        conversation = conversation_of(scope)
        listed = []
        rows = self.granted(conversation)
        inventory, unreadable = None, 'capability_inventory'
        try:
            inventory = self.installed.read() if rows else None
        except Refused as error:
            unreadable = reason_of(error)
        result = {'schema_version': 1, 'family': FAMILY, 'conversation_id': conversation,
                  'freshness': 'per_request', 'truncated': len(rows) > MAX_LISTED,
                  'capabilities': listed}
        for row in rows[:MAX_LISTED]:
            item = {key: row[key] for key in ('id', 'version', 'owner', 'health', 'last_run_at_ms')}
            try:
                require(inventory is not None, unreadable)
                package = self.installed.get(row['id'], row['version'], inventory)
            except Refused as error:
                item.update(operations=[], **discovery_status(reason_of(error)))
            else:
                item.update(operations=sorted(package.operations), **self.readiness(scope, package))
            listed.append(item)
            if len(canonical(result)) > MAX_REPLY:
                listed.pop()
                result['truncated'] = True
                break
        return bounded(result)

    def describe(self, scope, arguments):
        conversation = conversation_of(scope)
        row = self.entry(conversation, arguments['id'], arguments.get('version'))
        package = self.installed.get(row['id'], row['version'])
        return bounded({'schema_version': 1, 'family': FAMILY, 'conversation_id': conversation,
                        **{key: row[key] for key in ('id', 'version', 'owner', 'health', 'last_run_at_ms')},
                        **self.readiness(scope, package),
                        'operations': [{'name': name, 'input_schema': package.schema(name)}
                                       for name in sorted(package.operations)]})

    def call(self, scope, arguments, request_key, job):
        started = time.monotonic()
        conversation = conversation_of(scope)
        raw = canonical(arguments['arguments'])
        record = {'provider': scope['provider'], 'conversation_id': conversation,
                  'argument_sha256': hashlib.sha256(raw).hexdigest()}
        snapshot = None
        invocation, authorized = None, False

        def elapsed():
            return int((time.monotonic() - started) * 1000)

        if not self.slots.acquire(blocking=False):
            self._audit_refusal(record, None, 'capability_gateway_busy', elapsed())
            raise Refused('capability_gateway_busy')
        try:
            row = self.entry(conversation, arguments['id'], arguments['version'])
            record.update(capability=row['id'], version=row['version'])
            package = self.installed.get(row['id'], row['version'])
            operation = package.operation(arguments['operation'])['name']
            record['operation'] = operation
            validate_in_subprocess(package.schema(operation), arguments['arguments'], job.deadline_ms)
            plan = self.runner.prepare(package, operation)
            invocation = request_uuid(scope, request_key, record)
            snapshot = package.snapshot(operation, invocation, self.audit.directory)
            if self.journal is not None:
                return self.call_dispatch(scope, package, plan, snapshot, invocation, raw, record, job, elapsed)
            require(not plan.operator_alerts, 'capability_dispatch_unavailable')
            authorization = self.core.authorize(conversation, {
                'request_id': invocation, 'timeout_ms': self.timeout_ms, 'id': package.id,
                'version': package.version, 'operation': operation,
                'installed_package': package.evidence, 'arguments': raw})
            if authorization.get('state') == 'recorded':
                outcome = authorization.get('outcome')
                require(outcome in (*OUTCOMES, 'running'), 'capability_authorization_reply')
                self._audit(record, invocation, 'replayed', None, elapsed())
                return {'kind': 'capability_receipt', 'invocation': invocation, 'outcome': outcome,
                        'replayed': True}
            require(authorization.get('state') == 'start' and authorization.get('id') == invocation
                    and authorization.get('operation') == operation
                    and authorization.get('package') == package.evidence
                    and type(authorization.get('deadline_at_ms')) is int, 'capability_authorization_reply')
            authorized = True
            # Fail closed: no runner without a durable dispatch record.
            try:
                self.audit.record(**record, invocation=invocation, outcome='dispatching', reason=None,
                                  duration_ms=elapsed())
            except (OSError, Refused):
                raise Refused('capability_audit_unavailable') from None
            try:
                outcome, result = self.runner.run(plan, snapshot, invocation, conversation, raw,
                                                  authorization['deadline_at_ms'], job)
            except Exception as error:
                if job.dispatched:
                    raise Refused('capability_runner_unknown') from None
                if isinstance(error, Refused):
                    raise
                raise Refused('capability_runner_unavailable') from None
            settled = True
            try:
                self.core.finish(invocation, outcome)
            except Refused:
                settled = False
            # The dispatch record already exists; a lost final record must not lose the result.
            self._audit(record, invocation, outcome, None if settled else 'capability_settlement_unknown', elapsed())
            return {'kind': 'capability_result', 'invocation': invocation, 'outcome': outcome,
                    'settled': settled, 'result': result}
        except Refused as error:
            reason = reason_of(error)
            if authorized and not job.dispatched:
                try:
                    self.core.finish(invocation, 'cancelled')
                except Refused:
                    pass
            self._audit_refusal(record, invocation, reason, elapsed(),
                                'unknown' if reason in UNSETTLED else 'refused')
            raise
        finally:
            try:
                if snapshot is not None and not snapshot.retained:
                    shutil.rmtree(snapshot.directory)
            finally:
                self.slots.release()

    def call_dispatch(self, scope, package, plan, snapshot, invocation, raw, audit, job, elapsed):
        auth = self.core.dispatch_credentials(scope)
        with self.journal.open(invocation) as entry:
            record = entry.read()
            if record is not None:
                # A lost first response can only produce a receipt here. Even
                # an unexpected second API start reply has no local authority.
                try:
                    reply = self.core.authorize_dispatch({**record['call'], 'replay_only': True}, auth)
                except Refused:
                    raise Refused('capability_settlement_unknown') from None
                return self.recorded(invocation, reply, audit, elapsed)
            deadline = min(job.deadline_ms, dispatch.millis() + self.timeout_ms)
            schema = package.operation(plan.operation, watcher=plan.watcher)['input_schema']
            recovery_token = secrets.token_hex(32)
            call = {'scope': dispatch.attestation(scope), 'invocation': invocation, 'id': package.id,
                    'version': package.version, 'operation': plan.operation, 'schema': schema,
                    'schema_sha256': package.files[schema]['sha256'] if schema else None, 'snapshot_sha256': package.payload_digest,
                    'argument_sha256': audit['argument_sha256'], 'package': package.evidence,
                    'deadline_at_ms': deadline, 'watcher_target': scope.get('watcher_target'),
                    'recovery_sha256': dispatch.settlement_digest(recovery_token)}
            if plan.watcher:
                call['scope']['watcher'] = scope['watcher']
            else:
                reply = self.core.authorize_dispatch({**call, 'replay_only': True}, auth)
                if reply.get('state') != 'unrecorded':
                    return self.recorded(invocation, reply, audit, elapsed)
            unit = unit_name(invocation)
            self.runner.custody(self.runner.systemd_run)
            self.runner.custody(self.runner.systemctl)
            record = entry.begin(call, snapshot, recovery_token, plan.identity[0] if plan.endpoints else None)
            snapshot.retained = True
            try:
                dispatch.arm(self.runner, unit, snapshot.gate, deadline)
            except Refused:
                entry.retire(record)
                raise
            try:
                require(not job.cancelled.is_set() and dispatch.millis() < deadline - dispatch.STOP_MARGIN_MS,
                        'capability_call_cancelled')
                authorization = self.core.authorize_dispatch(call, auth)
                if authorization.get('state') == 'recorded':
                    entry.retire(record)
                    return self.recorded(invocation, authorization, audit, elapsed)
                require(authorization.get('state') == 'start' and authorization.get('id') == invocation
                        and authorization.get('operation') == plan.operation and authorization.get('package') == package.evidence
                        and authorization.get('deadline_at_ms') == deadline
                        and authorization.get('operator_alerts', False) is plan.operator_alerts,
                        'capability_authorization_reply')
                record['settle_token'] = _hex(authorization.get('settle_token'), 64,
                                              'capability_authorization_reply')
                entry.save(record)
                self.audit.record(**audit, invocation=invocation, outcome='dispatching',
                                  reason=None, duration_ms=elapsed())
                delivery = self.runner.deliver(plan, snapshot, call, authorization)
                outcome, result = self.runner.run(plan, snapshot, invocation, scope['conversation_id'], raw,
                                                  deadline, job, delivery)
            except (OSError, Refused, subprocess.SubprocessError) as error:
                snapshot.retained = True
                try:
                    entry.finish(record, 'timed_out' if dispatch.millis() >= deadline else 'cancelled')
                except (OSError, Refused, subprocess.SubprocessError):
                    raise Refused('capability_settlement_unknown') from None
                if job.dispatched:
                    raise Refused('capability_runner_unknown') from None
                raise error
            operator_alerts, refused = [], []
            if outcome == 'succeeded' and 'operator_alerts' in result:
                operator_alerts = result.pop('operator_alerts')
                target = result.pop('owner_delivery_target', None)
                valid = dispatch.valid_operator_alerts(operator_alerts) and plan.operator_alerts
                if package.id == OWNER_DELIVERY_WATCHER:
                    valid = valid and target == scope.get('watcher_target') and len(operator_alerts) == 1
                if not valid:
                    refused = owner_delivery_events(operator_alerts)
                    outcome, result, operator_alerts = 'failed', {'kind': 'capability_alert_invalid'}, []
            snapshot.retained = True
            settled, effects = False, {}
            try:
                outcome, settled, effects = entry.finish(record, outcome, operator_alerts)
            except (OSError, Refused, subprocess.SubprocessError):
                pass
            self._audit(audit, invocation, outcome, None if settled else 'capability_settlement_unknown', elapsed())
            reply = {'kind': 'capability_result', 'invocation': invocation, 'outcome': outcome,
                     'settled': settled, 'result': result}
            reply.update(effects)
            if effects.get('alert_status') == 'refused':
                refused = owner_delivery_events(operator_alerts)
            if settled and refused and package.id == OWNER_DELIVERY_WATCHER:
                # The owner notice ingress hands a refused batch to the legacy route.
                reply['alert_refused'] = refused
            return reply

    def recorded(self, invocation, reply, audit, elapsed):
        receipt = reply.get('receipt')
        require(reply.get('state') == 'recorded' and type(receipt) is dict
                and receipt.get('outcome') in (*OUTCOMES, 'running'), 'capability_authorization_reply')
        self._audit(audit, invocation, 'replayed', None, elapsed())
        result = {'kind': 'capability_receipt', 'invocation': invocation, 'outcome': receipt['outcome'], 'replayed': True}
        result.update(alert_receipt(receipt))
        return result

    def _audit_refusal(self, record, invocation, reason, duration, outcome='refused'):
        self._audit(record, invocation, outcome, reason, duration)

    def _audit(self, record, invocation, outcome, reason, duration):
        """Best effort for records that follow a decision already taken."""
        try:
            self.audit.record(**record, invocation=invocation, outcome=outcome, reason=reason,
                              duration_ms=duration)
        except (Refused, OSError):
            pass


# --- Configuration -------------------------------------------------------------

def _absolute(value, reason):
    require(type(value) is str and value.startswith('/') and value != '/' and len(value) <= 4096
            and '\0' not in value and not any(ord(c) < 32 for c in value)
            and all(part not in ('', '.', '..') for part in value.split('/')[1:]), reason)
    return value


def _literal_path(value, reason):
    _absolute(value, reason)
    require(re.fullmatch(r'/[a-zA-Z0-9._/-]+', value) is not None, reason)
    return value


def validate_runner(value):
    reason = 'capability_runner_configuration'
    require(type(value) is dict and {'systemd_run', 'systemctl'} <= set(value) <= SystemdRunner.FIELDS, reason)
    _absolute(value['systemd_run'], reason)
    _absolute(value['systemctl'], reason)
    areas = value.get('areas', {})
    label = re.compile(r'[a-z][a-z0-9._-]{0,63}')
    require(type(areas) is dict and len(areas) <= 64 and 'state' not in areas, reason)
    for name, path in areas.items():
        _match(label, name, 64, reason)
        _literal_path(path, reason)
    read_only_files = value.get('read_only_files', {})
    require(type(read_only_files) is dict and len(read_only_files) <= 64
            and 'state' not in read_only_files and not areas.keys() & read_only_files.keys(), reason)
    file_count = 0
    for name, files in read_only_files.items():
        _match(label, name, 64, reason)
        require(type(files) is dict and 0 < len(files) <= 256, reason)
        file_count += len(files)
        require(file_count <= 256, reason)
        for target, source in files.items():
            _match(PACKAGE_PATH, target, 256, reason)
            require(not any(str(parent) in files for parent in Path(target).parents), reason)
            _literal_path(source, reason)
    egress = value.get('egress', {})
    require(type(egress) is dict and len(egress) <= 64, reason)
    for name, target in egress.items():
        _match(label, name, 64, reason)
        require(type(target) is dict and set(target) == {'address', 'port'} and
                type(target['address']) is str and type(target['port']) is int and
                0 < target['port'] <= 65535, reason)
        try:
            address = ipaddress.ip_address(target['address'])
        except ValueError:
            raise Refused(reason) from None
        require(str(address) == target['address'] and '%' not in target['address']
                and not (address.is_unspecified or address.is_multicast or address.is_loopback
                         or address.is_link_local or getattr(address, 'ipv4_mapped', None)), reason)
    identities = value.get('identities', {})
    require(type(identities) is dict and len(identities) <= 256, reason)
    for capability, user in identities.items():
        _match(ID, capability, 96, reason)
        _match(USER, user, 32, reason)
        require(user.startswith('orkestr-cap-'), reason)
    require(len(set(identities.values())) == len(identities), reason)
    if 'credential_socket' in value:
        _literal_path(value['credential_socket'], reason)
    if 'model_switch' in value:
        model_switch = value['model_switch']
        require(type(model_switch) is dict and set(model_switch) == {'owner', 'tool_sha256'}, reason)
        identifier(model_switch['owner'])
        _hex(model_switch['tool_sha256'], 64, reason)
    if 'core_read_peer' in value:
        peer = value['core_read_peer']
        require(type(peer) is dict and set(peer) == {'socket', 'uid', 'gid'}
                and all(type(peer[key]) is int and 0 < peer[key] < 2**32 - 1 for key in ('uid', 'gid')), reason)
        _literal_path(peer['socket'], reason)
    if 'owner_notice_peer' in value:
        peer = value['owner_notice_peer']
        require(type(peer) is dict and set(peer) == {'socket', 'gid'}
                and type(peer['gid']) is int and 0 < peer['gid'] < 2**32 - 1, reason)
        _literal_path(peer['socket'], reason)
        require(peer['socket'] != value.get('core_read_peer', {}).get('socket'), reason)
    return value


def validate_configuration(value, runtime):
    reason = 'capability_gateway_configuration'
    require(type(value) is dict and {'installed', 'runner'} <= set(value) <= {
        'installed', 'runner', 'timeout_ms', 'dispatch_version', 'watchers', 'core_calls', 'route'}, reason)
    require(runtime.get('managed_operations') is True and type(runtime.get('agent_timer_grants')) is dict, reason)
    if 'dispatch_version' in value:
        version = value['dispatch_version']
        require(type(version) is int and version == CoreHttp.DISPATCH_VERSION, 'capability_dispatch_unavailable')
    core_calls = value.get('core_calls', False)
    require(type(core_calls) is bool and (not core_calls or 'dispatch_version' in value), reason)
    watchers = value.get('watchers', [])
    require(type(watchers) is list and len(watchers) <= 16 and (not watchers or 'dispatch_version' in value), reason)
    for binding in watchers:
        require(type(binding) is dict and set(binding) == {'owner', 'conversation', 'id', 'version', 'target', 'operation'}, reason)
        for key in ('owner', 'conversation', 'target'):
            identifier(binding[key])
        _match(ID, binding['id'], 96, reason)
        _match(VERSION, binding['version'], 128, reason)
        _match(OPERATION, binding['operation'], 64, reason)
    if 'route' in value:
        route = value['route']
        require(type(route) is dict and set(route) == {'file', 'rows'}, reason)
        _literal_path(route['file'], reason)
        rows = route['rows']
        require(type(rows) is dict and 0 < len(rows) <= 16, reason)
        bound = {binding['id'] for binding in watchers}
        for capability, row in rows.items():
            _match(ID, capability, 96, reason)
            require(capability in bound and type(row) is str and ROUTE_ROW.fullmatch(row) is not None, reason)
    _absolute(value['installed'], reason)
    validate_runner(value['runner'])
    timeout = value.get('timeout_ms', DEFAULT_TIMEOUT_MS)
    require(type(timeout) is int and 1000 <= timeout <= 25000, reason)
    return value


def validate_dispatch_selection(gateway, registry):
    reason = 'capability_dispatch_registry_mismatch'
    require(type(registry) is dict, reason)
    runners = registry.get('live_runners', {})
    require(type(runners) is dict, reason)
    if 'dispatch_version' not in gateway:
        require(not runners, reason)
        return
    require(registry.get('lock_operations') is True, reason)
    watchers = gateway.get('watchers', [])
    require(set(runners) == {row['id'] for row in watchers}, reason)
    for row in watchers:
        pin = runners[row['id']]
        require(type(pin) is dict and set(pin) == {'target', 'package_sha256'} and pin['target'] == row['target'], reason)
        _hex(pin['package_sha256'], 64, reason)


def configured(package):
    """The gateway selected by the sealed service runtime, or None."""
    runtime = getattr(package, 'runtime', {})
    if 'capability_gateway' not in runtime:
        return None
    value = validate_configuration(runtime['capability_gateway'], runtime)
    core = CoreHttp(package.data / CORE_SOCKET, runtime['agent_timer_grants']['source'], package.authority_uid)
    core.selected = value.get('dispatch_version')
    runner = SystemdRunner(value['runner'], delivery_reader=(package.root / 'server',
                                                           package.manifest['files']['server']))
    journal_path = package.ledger_directory / 'capability-dispatch'
    journal = dispatch.Journal(journal_path, core, runner) \
        if core.selected is not None or journal_path.exists() else None
    return Gateway(core, Installed(value['installed']), runner,
                   Audit(package.ledger_directory / 'capability-gateway-audit'),
                   value.get('timeout_ms', DEFAULT_TIMEOUT_MS), journal=journal, watchers=value.get('watchers', ()),
                   recovery_only=core.selected is None, core_calls=value.get('core_calls', False),
                   route=Route(value['route']) if 'route' in value else None)
