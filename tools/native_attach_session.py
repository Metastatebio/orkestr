"""Owner browser session against the local Orkestr server, for terminal use.

`native_attach.py` talks to a served conversation the way the web composer
does: it signs in with the owner's stored login, reads the conversation's
agent and run updates, and sends owner-authored messages. The login never
leaves this process: it is read from a root-only file, sent only to a
loopback API over plain HTTP, never printed, logged or put on argv, and the
browser session is deleted again on exit.

The adapter service config names `origin` and `loopback_url`;
ORKESTR_V2_ORIGIN and ORKESTR_V2_API_BASE stand in on a host without it.
ORKESTR_V2_ADAPTER_CONFIG and ORKESTR_V2_OWNER_CREDENTIALS override the
default file paths. The `js_*` helpers give record and template values the
JavaScript semantics the server-side records and messages are written with.
"""
import collections
import datetime
import http.client
import json
import math
import re
import threading
from urllib import parse

DEFAULT_ADAPTER_CONFIG = '/etc/orkestr-v2-wa-adapter/service.json'
DEFAULT_OWNER_CREDENTIALS = '/var/lib/orkestr-v2-pilot/owner-credentials.json'
LOOPBACK_HOSTS = frozenset({'127.0.0.1', 'localhost', '::1'})
REQUEST_TIMEOUT_S = 30
UUID = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', re.IGNORECASE)
NUMERIC = re.compile(r'[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?')
EPOCH = datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)

Reply = collections.namedtuple('Reply', 'status json headers')


class _Undefined:
    """A missing property, as opposed to a JSON null."""

    def __bool__(self):
        return False

    def __repr__(self):
        return 'undefined'


UNDEFINED = _Undefined()


class AttachError(Exception):
    def __init__(self, code, message=''):
        super().__init__(f'{code}: {message}' if message else code)
        self.code = code


def prop(value, *keys):
    """`value?.a?.b`: UNDEFINED when any step is missing or not an object."""
    for key in keys:
        if not isinstance(value, dict) or key not in value:
            return UNDEFINED
        value = value[key]
    return value


def js_truthy(value):
    if value is None or value is UNDEFINED or value is False or value == '':
        return False
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return value != 0 and not math.isnan(value)
    return True


def js_or(value, fallback):
    return value if js_truthy(value) else fallback


def js_text(value):
    """`String(value)` / `${value}`."""
    if value is UNDEFINED:
        return 'undefined'
    if value is None:
        return 'null'
    if isinstance(value, bool):
        return 'true' if value else 'false'
    if isinstance(value, float):
        if math.isnan(value):
            return 'NaN'
        if math.isinf(value):
            return 'Infinity' if value > 0 else '-Infinity'
        return str(int(value)) if value.is_integer() and abs(value) < 1e21 else repr(value)
    if isinstance(value, list):
        return ','.join('' if item is None or item is UNDEFINED else js_text(item) for item in value)
    if isinstance(value, dict):
        return '[object Object]'
    return str(value)


def js_number(value):
    """`Number(value)` for JSON values and strings (NaN when not numeric)."""
    if value is None:
        return 0
    if isinstance(value, bool):
        return int(value)
    if isinstance(value, (int, float)):
        return value
    if isinstance(value, str):
        text = value.strip()
        if not text:
            return 0
        if NUMERIC.fullmatch(text):
            number = float(text)
            return int(number) if number.is_integer() and abs(number) <= 2 ** 53 else number
    return math.nan


def is_integer(value):
    """`Number.isInteger(value)`."""
    if isinstance(value, bool):
        return False
    return isinstance(value, int) or (isinstance(value, float) and value.is_integer())


def is_finite_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def js_json(value):
    """The value `JSON.stringify` serializes: missing properties dropped, NaN as null."""
    if isinstance(value, dict):
        return {key: js_json(item) for key, item in value.items() if item is not UNDEFINED}
    if isinstance(value, (list, tuple)):
        return [None if item is UNDEFINED else js_json(item) for item in value]
    if isinstance(value, float) and not math.isfinite(value):
        return None
    return value


def clean(value):
    return '' if value is None or value is UNDEFINED else js_text(value).strip()


def is_uuid(value):
    return UUID.fullmatch(clean(value)) is not None


def iso_ms(ms):
    """`new Date(ms).toISOString()`."""
    try:
        stamp = EPOCH + datetime.timedelta(milliseconds=int(ms))
    except (OverflowError, ValueError, TypeError):
        raise ValueError('Invalid time value') from None
    return (f'{stamp.year:04d}-{stamp.month:02d}-{stamp.day:02d}T{stamp.hour:02d}:'
            f'{stamp.minute:02d}:{stamp.second:02d}.{stamp.microsecond // 1000:03d}Z')


def _reject_constant(name):
    raise ValueError(f'not JSON: {name}')


def parse_json(text):
    return json.loads(text, parse_constant=_reject_constant)


def read_text(path):
    with open(path, 'rb') as handle:
        return handle.read().decode('utf-8', 'replace')


def read_private_json(path, label, read_file=read_text):
    """A private JSON object. Errors name the file and the fix, never its content."""
    try:
        text = read_file(path)
    except PermissionError:
        raise AttachError('v2_attach_root_required',
                          f'{label} ({path}) is readable by root only; run: sudo orkestr attach ...') from None
    except FileNotFoundError:
        raise AttachError('v2_attach_config_missing', f'{label} not found: {path}') from None
    except OSError:
        raise AttachError('v2_attach_config_unreadable', f'{label}: {path}') from None
    try:
        value = parse_json(text)
    except (ValueError, RecursionError):
        value = None
    if isinstance(value, dict):
        return value
    raise AttachError('v2_attach_config_invalid', f'{label} is not a JSON object: {path}')


def _url_parts(value, what):
    try:
        parts = parse.urlsplit(value)
        host, port = parts.hostname, parts.port
    except ValueError:
        raise AttachError('v2_attach_config_invalid', f'{what} is not a URL') from None
    if not parts.scheme or host is None:
        raise AttachError('v2_attach_config_invalid', f'{what} is not a URL')
    return parts, (f'[{host}]' if ':' in host else host), port


def loopback_api_base(value):
    """The owner login is sent in clear HTTP: only ever to this host."""
    parts, host, port = _url_parts(value, 'V2 API base')
    if parts.scheme != 'http' or parts.hostname not in LOOPBACK_HOSTS or port is None or port == 80:
        raise AttachError('v2_attach_config_invalid', 'V2 API base must be http://127.0.0.1:<port> (loopback)')
    return f'http://{host}:{port}'


def canonical_origin(value):
    parts, host, port = _url_parts(value, 'V2 origin')
    if parts.scheme not in ('http', 'https') or parts.path not in ('', '/') or parts.query or parts.fragment:
        raise AttachError('v2_attach_config_invalid', 'V2 origin must be a bare http(s) origin')
    default = 80 if parts.scheme == 'http' else 443
    return f'{parts.scheme}://{host}' + (f':{port}' if port is not None and port != default else '')


def attach_config(env, read_file=read_text):
    """Where the local server is: the adapter's service config, or the environment."""
    config_path = clean(env.get('ORKESTR_V2_ADAPTER_CONFIG')) or DEFAULT_ADAPTER_CONFIG
    data = {}
    try:
        data = read_private_json(config_path, 'V2 adapter config', read_file)
    except AttachError as error:
        if (error.code != 'v2_attach_config_missing' or not clean(env.get('ORKESTR_V2_ORIGIN'))
                or not clean(env.get('ORKESTR_V2_API_BASE'))):
            raise
    origin = clean(env.get('ORKESTR_V2_ORIGIN')) or clean(data.get('origin'))
    api_base = clean(env.get('ORKESTR_V2_API_BASE')) or clean(data.get('loopback_url'))
    if not origin or not api_base:
        raise AttachError('v2_attach_config_invalid', f'{config_path} names no origin/loopback_url')
    return {
        'config_path': config_path,
        'origin': canonical_origin(origin),
        'api_base': loopback_api_base(api_base),
        'credentials_path': clean(env.get('ORKESTR_V2_OWNER_CREDENTIALS')) or DEFAULT_OWNER_CREDENTIALS,
    }


class OwnerLogin:
    __slots__ = ('username', 'password')

    def __init__(self, username, password):
        self.username, self.password = username, password

    def __repr__(self):
        return '<owner login>'


def read_owner_login(config, read_file=read_text):
    value = read_private_json(config['credentials_path'], 'V2 owner login', read_file)
    username = value.get('username') if isinstance(value.get('username'), str) else ''
    password = value.get('password') if isinstance(value.get('password'), str) else ''
    if not username or not password:
        raise AttachError('v2_attach_config_invalid',
                          f"{config['credentials_path']} holds no owner username/password")
    return OwnerLogin(username, password)


def http_request(method, url, headers, body):
    """One request on a fresh connection, no proxy, no keep-alive."""
    parts = parse.urlsplit(url)
    connection = http.client.HTTPConnection(parts.hostname, parts.port, timeout=REQUEST_TIMEOUT_S)
    try:
        connection.putrequest(method, parts.path + (f'?{parts.query}' if parts.query else ''),
                              skip_host=True, skip_accept_encoding=True)
        for key, value in headers.items():
            connection.putheader(key, value)
        connection.endheaders(body)
        response = connection.getresponse()
        text = response.read().decode('utf-8', 'replace')
        return {'status': response.status, 'headers': {'set-cookie': response.headers.get_all('Set-Cookie') or []},
                'text': text}
    finally:
        connection.close()


class OwnerSession:
    """One owner browser session. `call` signs in again once on a 401 and repeats
    the request; every mutation it repeats carries its own idempotency key."""

    def __init__(self, config, login, request=None):
        self._origin = config['origin']
        self._host = parse.urlsplit(self._origin).netloc
        self._api = config['api_base']
        self._login = login
        self._request = request or http_request
        self._cookie = self._csrf = ''
        self._ended = False
        self._lock = threading.RLock()

    def __repr__(self):
        return '<owner session>'

    def _raw(self, method, path, body=None):
        headers = {'origin': self._origin, 'host': self._host, 'accept': 'application/json'}
        data = None
        if body is not None:
            data = json.dumps(body, separators=(',', ':'), ensure_ascii=False).encode()
            headers['content-type'] = 'application/json'
            headers['content-length'] = str(len(data))
        if self._cookie:
            headers['cookie'] = self._cookie
            if method != 'GET':
                headers['x-orkestr-csrf'] = self._csrf
        response = self._request(method=method, url=f'{self._api}{path}', headers=headers, body=data)
        try:
            parsed = parse_json(response['text']) if response.get('text') else None
        except (ValueError, RecursionError):
            parsed = None
        return Reply(response['status'], parsed, response.get('headers') or {})

    def sign_in(self):
        if self._ended:
            raise AttachError('v2_session_closed')
        self._cookie = self._csrf = ''
        response = self._raw('POST', '/api/v2/browser/session',
                             {'username': self._login.username, 'password': self._login.password})
        if response.status != 200:
            code = prop(response.json, 'code')
            raise AttachError('v2_login_failed', f'V2 owner sign-in answered HTTP {response.status}'
                              + (f' ({js_text(code)})' if js_truthy(code) else ''))
        cookies = response.headers.get('set-cookie')
        first = cookies[0] if isinstance(cookies, list) and cookies else cookies
        self._cookie = clean(js_text(first or '').split(';')[0])
        self._csrf = clean(prop(response.json, 'csrf_token'))
        if not self._cookie or not self._csrf:
            raise AttachError('v2_login_failed', 'V2 sign-in returned no session')

    def call(self, method, path, body=None):
        with self._lock:
            if not self._cookie:
                self.sign_in()
            response = self._raw(method, path, body)
            if response.status == 401:
                self.sign_in()
                response = self._raw(method, path, body)
            return response

    def close(self):
        """After close nothing signs in again, not even a late 401 retry."""
        self._ended = True
        if not self._cookie:
            return
        try:
            self._raw('DELETE', '/api/v2/browser/session')
        except Exception:
            pass
        self._cookie = self._csrf = ''


def try_call(session, method, path, body=None):
    try:
        return session.call(method, path, body)
    except Exception:
        return None


def resolve_target(conversation_id, env, read_file=read_text):
    config = attach_config(env, read_file)
    if not is_uuid(conversation_id):
        raise AttachError('v2_attach_conversation_invalid', '--conversation needs a V2 conversation UUID')
    return {'config': config, 'conversation_id': clean(conversation_id).lower()}


def conversation_path(target, suffix=''):
    return f"/api/v2/conversations/{target['conversation_id']}{suffix}"


def describe_agent(session, target):
    """The conversation's current agent (settings) and work phase. Read-only."""
    settings = session.call('GET', conversation_path(target, '/settings'))
    if settings.status == 404:
        raise AttachError('v2_attach_conversation_not_found', f"V2 has no conversation {target['conversation_id']}")
    if settings.status != 200 or prop(settings.json, 'conversation_id') != target['conversation_id']:
        raise AttachError('v2_attach_settings_unavailable', f'V2 settings answered HTTP {settings.status}')
    execution = try_call(session, 'GET', conversation_path(target, '/execution'))
    status = (execution.json if js_truthy(execution.json) else {}) if execution and execution.status == 200 else {}
    return {
        'provider': clean(prop(settings.json, 'provider')),
        'model': clean(prop(settings.json, 'model')),
        'reasoning_effort': clean(prop(settings.json, 'reasoning_effort')),
        'phase': clean(prop(status, 'phase')) or 'idle',
        'resolved_model': clean(js_or(prop(status, 'models', 'actual_model'), prop(status, 'models', 'resolved_model'))),
    }


def target_summary(target, agent=None):
    agent = agent or {}
    return {
        'attachKind': 'v2-owner-chat',
        'threadId': None,
        'name': None,
        'conversationId': target['conversation_id'],
        'remoteThreadId': None,
        'provider': agent.get('provider') or None,
        'model': agent.get('model') or None,
        'reasoningEffort': agent.get('reasoning_effort') or None,
        'phase': agent.get('phase') or None,
        'web': f"{target['config']['origin']}/#conversation/{target['conversation_id']}",
    }


def format_target_line(summary):
    fields = [
        f"v2-chat conversation={summary['conversationId']}",
        f"provider={summary['provider']}" if summary['provider'] else '',
        f"model={summary['model']}" if summary['model'] else '',
        f"effort={summary['reasoningEffort']}" if summary['reasoningEffort'] else '',
        f"web={summary['web']}",
    ]
    return ' '.join(field for field in fields if field) + '\n'
