"""Shared parts of the operator tools that provision per-conversation grants:
one machine login, the selection of conversations and the atomic grant file.
Imported by agent_timer_provision.py; it has no command of its own.
"""
import json
import os
from pathlib import Path
import stat
import tempfile
from urllib import error, parse, request


class CoreResponseProcessor(request.HTTPErrorProcessor):
    def http_response(self, req, response):
        # Reject any 3xx before urllib reads its Location header.
        if 300 <= response.status < 400:
            raise error.HTTPError(req.full_url, response.status, response.reason,
                                  response.headers, response)
        return super().http_response(req, response)

    https_response = http_response


class ProvisionError(RuntimeError):
    def __init__(self, status, code):
        super().__init__(f'{status}:{code}')
        self.status, self.code = status, code


def private_json(path):
    path = Path(path)
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.getuid():
        raise ProvisionError(0, 'credentials_must_be_private')
    value = json.loads(path.read_text())
    if not isinstance(value, dict) or not value.get('username') or not value.get('password'):
        raise ProvisionError(0, 'credentials_invalid')
    return value


class Api:
    def __init__(self, base_url, timeout=30):
        parsed = parse.urlsplit(base_url)
        if parsed.scheme not in {'http', 'https'} or not parsed.netloc or parsed.path not in {'', '/'}:
            raise ProvisionError(0, 'invalid_base_url')
        self.base, self.timeout, self.token = f'{parsed.scheme}://{parsed.netloc}', timeout, None

    def call(self, method, path, body=None):
        data = None if body is None else json.dumps(body).encode()
        headers = {'Accept': 'application/json'}
        if data is not None:
            headers['Content-Type'] = 'application/json'
        if self.token:
            headers['Authorization'] = 'Bearer ' + self.token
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
            raise ProvisionError(failure.code, code) from None
        except (error.URLError, OSError):
            raise ProvisionError(0, 'unreachable') from None
        return json.loads(raw) if raw else None

    def login(self, credentials):
        value = self.call('POST', '/api/v2/machine/session',
                          {'username': credentials['username'], 'password': credentials['password']})
        self.token = value['token']


def valid_grant_file(path):
    try:
        info = path.lstat()
        value = path.read_text().strip()
    except OSError:
        return False
    return (stat.S_ISREG(info.st_mode) and not info.st_mode & 0o077 and len(value) == 64
            and all(c in '0123456789abcdef' for c in value))


def install(path, grant, owner=None):
    """Atomic 0600 write; optional chown so the agent's user can read it."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix='.grant-')
    try:
        os.fchmod(fd, 0o600)
        if owner is not None:
            os.fchown(fd, owner.pw_uid, owner.pw_gid)
        os.write(fd, (grant + '\n').encode())
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, path)


def select(rows, only):
    """Conversation IDs named by `only` (UUIDs or exact, case-insensitive names)."""
    by_id = {r['conversation_id']: r for r in rows}
    chosen = set()
    for item in only:
        if item in by_id:
            chosen.add(item)
            continue
        matches = [r['conversation_id'] for r in rows if r['name'].casefold() == item.casefold()]
        if len(matches) != 1:
            raise ProvisionError(0, ('ambiguous_conversation:' if matches else 'unknown_conversation:') + item[:40])
        chosen.add(matches[0])
    return chosen
