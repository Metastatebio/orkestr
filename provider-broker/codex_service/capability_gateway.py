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
import json
import os
from pathlib import Path
import re
import selectors
import stat
import subprocess
import threading
import time
import uuid

from .contract import Refused, canonical, identifier, require, unique

FAMILY = 'orkestr_capability'
LIST, DESCRIBE, CALL = FAMILY + '_list', FAMILY + '_describe', FAMILY + '_call'
NAMES = (LIST, DESCRIBE, CALL)
GRANT_HEADER = 'x-orkestr-agent-timer-grant'
CHAT_REGISTRY = '/api/v2/conversations/%s/capabilities?after=%d'
INVENTORY_FORMAT = 'orkestr-installed-capabilities-v1'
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
# One 16 KiB managed HTTP frame carries the value as escaped text and, when
# it fits, again as structured content.
MAX_REPLY = 6000
MAX_LISTED = 40
MAX_CONCURRENT = 4
CORE_TIMEOUT_S = 3.0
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
    'NoNewPrivileges=yes', 'ProtectSystem=strict', 'ProtectHome=yes', 'PrivateTmp=yes',
    'PrivateDevices=yes', 'PrivateIPC=yes', 'ProtectKernelTunables=yes', 'ProtectKernelModules=yes',
    'ProtectKernelLogs=yes', 'ProtectControlGroups=yes', 'ProtectClock=yes', 'ProtectHostname=yes',
    'ProtectProc=invisible', 'ProcSubset=pid', 'RestrictSUIDSGID=yes', 'RestrictRealtime=yes',
    'RestrictNamespaces=yes', 'LockPersonality=yes', 'MemoryDenyWriteExecute=yes',
    'CapabilityBoundingSet=', 'AmbientCapabilities=', 'SystemCallArchitectures=native',
    'SystemCallFilter=@system-service', 'SystemCallFilter=~@privileged @resources', 'UMask=0077',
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


def callable_status(row):
    """Core already filters the running agent's view; refuse anything else too."""
    return row['kind'] == 'host_tool' and row['lifecycle'] == 'active' and row['health'] == 'healthy'


class CoreHttp:
    """Core's running-agent registry view over loopback, per request.

    `authorize_capability_call` and `finish_capability_call` are not on Core's
    HTTP surface (W1-02 keeps dispatch off the registry routes). Until Core
    exposes a dispatch binding for this gateway, a call is refused before any
    runner exists. See the W1-04 proposal for that binding.
    """

    def __init__(self, port, grants, authority_uid, timeout=CORE_TIMEOUT_S):
        require(type(port) is int and 1024 <= port <= 65535, 'capability_core_port')
        self.port, self.grants, self.authority_uid, self.timeout = port, grants, authority_uid, timeout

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
        connection = http.client.HTTPConnection('127.0.0.1', self.port, timeout=self.timeout)
        try:
            connection.putrequest('GET', path, skip_accept_encoding=True)
            connection.putheader('Accept', 'application/json')
            connection.putheader(GRANT_HEADER, grant)
            connection.endheaders()
            response = connection.getresponse()
            body = response.read(MAX_CORE_BODY + 1)
        except (OSError, http.client.HTTPException):
            raise Refused('capability_core_unavailable') from None
        finally:
            connection.close()
        # 401/404: grant or conversation refused; 409: no running turn.
        require(response.status not in (401, 403, 404, 409), 'capability_core_denied')
        require(response.status == 200 and len(body) <= MAX_CORE_BODY, 'capability_core_unavailable')
        try:
            return json.loads(body.decode('utf-8', 'strict'), object_pairs_hook=unique)
        except (ValueError, UnicodeError, Refused):
            raise Refused('capability_registry_reply') from None

    def authorize(self, conversation, call):
        raise Refused('capability_dispatch_unavailable')

    def finish(self, invocation, outcome):
        raise Refused('capability_dispatch_unavailable')


# --- Installed packages --------------------------------------------------------

def _read_protected(path, maximum, custody):
    path = Path(path)
    custody(path)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
    try:
        handle = os.open(path, flags)
    except OSError:
        raise Refused('capability_package_unavailable') from None
    try:
        info = os.fstat(handle)
        require(stat.S_ISREG(info.st_mode) and info.st_size <= maximum and info.st_nlink == 1,
                'capability_package_custody')
        raw = os.read(handle, maximum + 1)
    finally:
        os.close(handle)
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
        require(type(operations) is dict and 0 < len(operations) <= 64, reason)
        self.operations = {}
        for name, operation in operations.items():
            _match(OPERATION, name, 64, reason)
            require(type(operation) is dict and set(operation) == {'permissions', 'input_schema'}
                    and type(operation['permissions']) is list and operation['permissions']
                    and set(operation['permissions']) <= set(permissions), reason)
            _match(SCHEMA_PATH, operation['input_schema'], 200, reason)
            self.operations[name] = {'permissions': tuple(operation['permissions']),
                                     'input_schema': operation['input_schema']}
        files = entry['files']
        require(type(files) is dict and len(files) <= 256, reason)
        for relative, digest in files.items():
            _match(PACKAGE_PATH, relative, 200, reason)
            _hex(digest, 64, reason)
        for name, operation in self.operations.items():
            require(operation['input_schema'] in files and 'bin/' + name in files, reason)
        self.files = dict(files)
        self.custody = custody

    def operation(self, name):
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
        require(hashlib.sha256(raw).hexdigest() == expected, 'capability_package_changed')
        return path, raw, info

    def schema(self, name):
        _, raw, _ = self.verified(self.operation(name)['input_schema'], MAX_SCHEMA)
        value = _json(raw, 'capability_schema_invalid')
        check_schema(value)
        return value

    def entry(self, name):
        self.operation(name)
        path, _, info = self.verified('bin/' + name, 16 << 20)
        require(info.st_mode & stat.S_IXUSR, 'capability_package_custody')
        return path


class Installed:
    """Root-owned inventory the train writes after a verified install."""

    def __init__(self, path, custody=_root_custody):
        self.path, self.custody = Path(path), custody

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
        except re.error:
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
        require('pattern' not in schema or re.search(schema['pattern'], value) is not None, reason)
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


# --- Runner --------------------------------------------------------------------

class Plan:
    """Runner properties derived only from the operation's reviewed permissions."""

    def __init__(self, package, operation, entry, read_paths, write_paths, network, credentials, user):
        self.package, self.operation, self.entry = package, operation, entry
        self.read_paths, self.write_paths = tuple(read_paths), tuple(write_paths)
        self.network, self.credentials, self.user = network, tuple(credentials), user


class SystemdRunner:
    """Transient hardened systemd unit per invocation.

    Runner ABI v1: the unit executes the package's `bin/<operation>` with the
    canonical JSON arguments on stdin and must write one JSON object (at most
    8 KiB) to stdout. Exit status 0 means succeeded. Granted credentials
    arrive through systemd `LoadCredential=` from the credential service
    socket, never argv, environment or this process.
    """

    FIELDS = frozenset({'systemd_run', 'systemctl', 'areas', 'egress', 'identities', 'credential_socket'})

    def __init__(self, config):
        validate_runner(config)
        self.systemd_run, self.systemctl = config['systemd_run'], config['systemctl']
        self.areas = dict(config.get('areas', {}))
        self.egress = frozenset(config.get('egress', ()))
        self.identities = dict(config.get('identities', {}))
        self.credential_socket = config.get('credential_socket')

    def prepare(self, package, name, entry):
        """Map permissions to unit properties before Core authorization.

        Unknown or unmapped permission classes refuse: the runner never widens
        access beyond what host configuration explicitly maps.
        """
        operation = package.operation(name)
        reads, writes, network, credentials = [], [], False, []
        for permission in operation['permissions']:
            kind, verb, target = permission.split(':')
            if kind == 'fs' and verb in ('read', 'write'):
                path = self.areas.get(target)
                require(path is not None, 'capability_permission_unsupported')
                (reads if verb == 'read' else writes).append(path)
            elif kind == 'net' and verb == 'egress':
                require(target in self.egress, 'capability_permission_unsupported')
                network = True
            elif permission == 'credential:read:granted':
                require(self.credential_socket is not None, 'capability_credentials_unavailable')
                credentials = list(package.secrets)
            else:
                raise Refused('capability_permission_unsupported')
        return Plan(package, name, entry, reads, writes, network, credentials, self.identities.get(package.id))

    def command(self, plan, invocation, conversation, deadline_ms, now_ms):
        unit = unit_name(invocation)
        seconds = max(1, (deadline_ms - now_ms) // 1000)
        properties = [*HARDENING, 'RuntimeMaxSec=%d' % seconds]
        properties.append('User=' + plan.user if plan.user else 'DynamicUser=yes')
        if plan.network:
            properties.append('RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6')
        else:
            properties += ['PrivateNetwork=yes', 'RestrictAddressFamilies=AF_UNIX', 'IPAddressDeny=any']
        properties += ['BindReadOnlyPaths=' + path for path in plan.read_paths]
        properties += ['ReadWritePaths=' + path for path in plan.write_paths]
        if plan.package.state is not None:
            properties += ['StateDirectory=orkestr/cap/' + plan.package.id, 'StateDirectoryMode=0700']
        properties += ['LoadCredential=%s:%s' % (name, self.credential_socket) for name in plan.credentials]
        environment = {'ORKESTR_CAPABILITY_ID': plan.package.id, 'ORKESTR_CAPABILITY_VERSION': plan.package.version,
                       'ORKESTR_CAPABILITY_OPERATION': plan.operation, 'ORKESTR_CAPABILITY_INVOCATION': invocation,
                       'ORKESTR_CAPABILITY_CONVERSATION': conversation,
                       'ORKESTR_CAPABILITY_DEADLINE_MS': str(deadline_ms)}
        return unit, [self.systemd_run, '--quiet', '--wait', '--pipe', '--collect', '--service-type=exec',
                      '--unit=' + unit, *('--property=' + p for p in properties),
                      *('--setenv=%s=%s' % item for item in sorted(environment.items())),
                      '--', str(plan.entry)]

    def run(self, plan, invocation, conversation, arguments, deadline_ms, job):
        """Run once under Core's absolute deadline. Returns (outcome, result)."""
        now = int(time.time() * 1000)
        require(deadline_ms > now, 'capability_deadline_passed')
        unit, argv = self.command(plan, invocation, conversation, deadline_ms, now)
        with job.lock:
            require(not job.cancelled, 'capability_call_cancelled')
            job.unit = unit
            job.dispatched = True
        process = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, close_fds=True,
                                   env={'PATH': '/usr/sbin:/usr/bin', 'LANG': 'C.UTF-8'})
        deadline = min(deadline_ms, job.deadline_ms)
        try:
            output, finished = exchange(process, arguments, deadline)
            code = process.wait(timeout=max(0.1, deadline / 1000 - time.time())) if finished else None
        except subprocess.TimeoutExpired:
            finished = False
        except BaseException:
            self.halt(unit, process)
            raise
        if not finished:
            self.halt(unit, process)
            return ('cancelled' if job.cancelled else 'timed_out'), None
        if output is None:
            return 'failed', {'kind': 'capability_result_bound'}
        try:
            value = _json(output, 'capability_result_invalid')
            require(type(value) is dict, 'capability_result_invalid')
        except Refused:
            return 'failed', {'kind': 'capability_result_invalid'}
        return ('succeeded' if code == 0 else 'failed'), value

    def halt(self, unit, process):
        self.stop(unit)
        process.kill()
        process.wait()

    def stop(self, unit):
        """Stop exactly this invocation's unit; never a pattern."""
        try:
            subprocess.run([self.systemctl, 'stop', '--no-block', unit], stdin=subprocess.DEVNULL,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5,
                           env={'PATH': '/usr/sbin:/usr/bin', 'LANG': 'C.UTF-8'}, check=False)
        except (OSError, subprocess.SubprocessError):
            pass


def unit_name(invocation):
    identifier(invocation)
    return 'orkestr-cap-' + invocation + '.service'


def exchange(process, payload, deadline_ms):
    """Write the arguments, read at most MAX_RESULT bytes until EOF or deadline.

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
            if remaining <= 0:
                return None, False
            for key, _ in selector.select(min(remaining, 0.5)):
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
                        return (bytes(output) if len(output) <= MAX_RESULT else None), True
                    output.extend(chunk)
                    if len(output) > MAX_RESULT:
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
                                        'incarnation', 'provider', 'native_session_id', 'resume_setup_id')}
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
        self.value = self.error = self.unit = None
        self.cancelled = self.dispatched = False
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

    def cancel(self):
        with self.lock:
            self.cancelled = True
            unit = self.unit
        if unit is not None and not self.done.is_set():
            self.gateway.runner.stop(unit)


class Gateway:
    def __init__(self, core, installed, runner, audit, timeout_ms=DEFAULT_TIMEOUT_MS,
                 clock=time.time, slots=MAX_CONCURRENT):
        require(type(timeout_ms) is int and 1000 <= timeout_ms <= 25000, 'capability_gateway_timeout')
        self.core, self.installed, self.runner, self.audit = core, installed, runner, audit
        self.timeout_ms, self.clock = timeout_ms, clock
        self.slots = threading.BoundedSemaphore(slots)

    def advertisements(self):
        return advertisements()

    def start(self, tool, scope, arguments, request_key, deadline_ms):
        request(tool, arguments)
        conversation_of(scope)
        job = Job(self, tool, scope, arguments, request_key, deadline_ms)
        job.thread.start()
        return job

    def serve(self, tool, scope, arguments, request_key, job):
        request(tool, arguments)
        if tool == LIST:
            return self.list(scope)
        if tool == DESCRIBE:
            return self.describe(scope, arguments)
        return self.call(scope, arguments, request_key, job)

    def granted(self, conversation):
        return [row for row in self.core.granted(conversation) if callable_status(row)]

    def entry(self, conversation, capability, version=None):
        """Ungranted, revoked, inactive, unhealthy and unknown look identical."""
        rows = [row for row in self.granted(conversation) if row['id'] == capability]
        require(len(rows) == 1, 'capability_not_found')
        require(version is None or rows[0]['version'] == version, 'capability_version_mismatch')
        return rows[0]

    def list(self, scope):
        conversation = conversation_of(scope)
        listed = []
        rows = self.granted(conversation)
        inventory, unreadable = None, 'capability_inventory'
        try:
            inventory = self.installed.read() if rows else None
        except Refused as error:
            unreadable = reason_of(error)
        for row in rows[:MAX_LISTED]:
            item = {key: row[key] for key in ('id', 'version', 'owner', 'health', 'last_run_at_ms')}
            try:
                require(inventory is not None, unreadable)
                package = self.installed.get(row['id'], row['version'], inventory)
                item.update(operations=sorted(package.operations), callable=True)
            except Refused as error:
                item.update(operations=[], callable=False, reason=reason_of(error))
            listed.append(item)
        return bounded({'schema_version': 1, 'family': FAMILY, 'conversation_id': conversation,
                        'freshness': 'per_request', 'truncated': len(rows) > MAX_LISTED,
                        'capabilities': listed})

    def describe(self, scope, arguments):
        conversation = conversation_of(scope)
        row = self.entry(conversation, arguments['id'], arguments.get('version'))
        package = self.installed.get(row['id'], row['version'])
        return bounded({'schema_version': 1, 'family': FAMILY, 'conversation_id': conversation,
                        **{key: row[key] for key in ('id', 'version', 'owner', 'health', 'last_run_at_ms')},
                        'operations': [{'name': name, 'input_schema': package.schema(name)}
                                       for name in sorted(package.operations)]})

    def call(self, scope, arguments, request_key, job):
        started = time.monotonic()
        conversation = conversation_of(scope)
        raw = canonical(arguments['arguments'])
        record = {'provider': scope['provider'], 'conversation_id': conversation, 'capability': arguments['id'],
                  'version': arguments['version'], 'operation': arguments['operation'],
                  'argument_sha256': hashlib.sha256(raw).hexdigest()}
        invocation, authorized = None, False

        def elapsed():
            return int((time.monotonic() - started) * 1000)

        if not self.slots.acquire(blocking=False):
            self._audit_refusal(record, None, 'capability_gateway_busy', elapsed())
            raise Refused('capability_gateway_busy')
        try:
            self.entry(conversation, arguments['id'], arguments['version'])
            package = self.installed.get(arguments['id'], arguments['version'])
            package.operation(arguments['operation'])
            validate_arguments(package.schema(arguments['operation']), arguments['arguments'])
            plan = self.runner.prepare(package, arguments['operation'], package.entry(arguments['operation']))
            invocation = request_uuid(scope, request_key, record)
            authorization = self.core.authorize(conversation, {
                'request_id': invocation, 'timeout_ms': self.timeout_ms, 'id': package.id,
                'version': package.version, 'operation': arguments['operation'],
                'installed_package': package.evidence, 'arguments': raw})
            if authorization.get('state') == 'recorded':
                outcome = authorization.get('outcome')
                require(outcome in (*OUTCOMES, 'running'), 'capability_authorization_reply')
                self._audit(record, invocation, 'replayed', None, elapsed())
                return {'kind': 'capability_receipt', 'invocation': invocation, 'outcome': outcome,
                        'replayed': True}
            require(authorization.get('state') == 'start' and authorization.get('id') == invocation
                    and authorization.get('operation') == arguments['operation']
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
                outcome, result = self.runner.run(plan, invocation, conversation, raw,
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
            self.slots.release()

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


def validate_runner(value):
    reason = 'capability_runner_configuration'
    require(type(value) is dict and {'systemd_run', 'systemctl'} <= set(value) <= SystemdRunner.FIELDS, reason)
    _absolute(value['systemd_run'], reason)
    _absolute(value['systemctl'], reason)
    areas = value.get('areas', {})
    require(type(areas) is dict and len(areas) <= 64, reason)
    for name, path in areas.items():
        require(type(name) is str and re.fullmatch(r'[a-z][a-z0-9._-]{0,63}', name) is not None, reason)
        _absolute(path, reason)
        require(not any(ch.isspace() for ch in path), reason)
    egress = value.get('egress', [])
    require(type(egress) is list and len(egress) <= 64 and all(
        type(name) is str and re.fullmatch(r'[a-z][a-z0-9._-]{0,63}', name) for name in egress), reason)
    identities = value.get('identities', {})
    require(type(identities) is dict and len(identities) <= 256, reason)
    for capability, user in identities.items():
        _match(ID, capability, 96, reason)
        _match(USER, user, 32, reason)
        require(user != 'root', reason)
    if 'credential_socket' in value:
        _absolute(value['credential_socket'], reason)
    return value


def validate_configuration(value, runtime):
    reason = 'capability_gateway_configuration'
    require(type(value) is dict and {'installed', 'runner'} <= set(value) <= {'installed', 'runner', 'timeout_ms'},
            reason)
    require(runtime.get('managed_operations') is True and type(runtime.get('agent_timer_grants')) is dict, reason)
    _absolute(value['installed'], reason)
    validate_runner(value['runner'])
    timeout = value.get('timeout_ms', DEFAULT_TIMEOUT_MS)
    require(type(timeout) is int and 1000 <= timeout <= 25000, reason)
    return value


def configured(package):
    """The gateway selected by the sealed service runtime, or None."""
    runtime = getattr(package, 'runtime', {})
    if 'capability_gateway' not in runtime:
        return None
    value = validate_configuration(runtime['capability_gateway'], runtime)
    core = CoreHttp(runtime['port'], runtime['agent_timer_grants']['source'], package.authority_uid)
    return Gateway(core, Installed(value['installed']), SystemdRunner(value['runner']),
                   Audit(package.ledger_directory / 'capability-gateway-audit'),
                   value.get('timeout_ms', DEFAULT_TIMEOUT_MS))
