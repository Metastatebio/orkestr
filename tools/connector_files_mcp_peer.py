"""Private Core peer for delegated file reads and staged inbox writes."""
import argparse
import concurrent.futures
import json
import os
import re
import selectors
import signal
import socket
import stat
import struct
import subprocess
import threading
import time

OCF = '/usr/local/libexec/orkestr-connector-files/ocf'
MAX_OUTPUT = 1 << 20
MAX_REQUEST = 8192
ID = re.compile(r'[a-zA-Z0-9_.-]{1,160}')
FILE_ID = re.compile(r'[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}')
STAGE_ID = re.compile(r'[0-9a-f]{16}')
FINISH_INGEST = {'commit-ingest', 'discard-ingest', 'rollback-ingest'}
MIME = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9!#$&^_.+-]{0,126}/[a-zA-Z0-9][a-zA-Z0-9!#$&^_.+-]{0,126}")


def validate(body):
    if not isinstance(body, dict) or set(body) != {'argv', 'stdin'}:
        raise ValueError('request')
    argv, data = body['argv'], body['stdin']
    if not isinstance(argv, list) or not 5 <= len(argv) <= 12 or any(not isinstance(arg, str) for arg in argv):
        raise ValueError('argv')
    cmd, thread_opt, thread, actor_opt, actor, *rest = argv
    if cmd not in FINISH_INGEST | {'list', 'read', 'link', 'ingest'} or thread_opt != '--thread' or actor_opt != '--actor':
        raise ValueError('operation')
    if not ID.fullmatch(thread) or not actor.startswith('assistant:') or not ID.fullmatch(actor[10:]):
        raise ValueError('scope')
    if cmd in FINISH_INGEST | {'ingest'}:
        if len(rest) < 2 or rest[-2] != '--stage-id' or not STAGE_ID.fullmatch(rest[-1]):
            raise ValueError('stage id')
        rest = rest[:-2]
        if cmd in FINISH_INGEST:
            if rest or data is not None:
                raise ValueError('finish ingest')
            return argv, b'', 8
        if len(rest) not in {3, 5} or rest[:2] != ['--url-stdin', '--name']:
            raise ValueError('ingest')
        name = rest[2]
        if not name or len(name.encode()) > 480 or any(ord(c) < 32 or ord(c) == 127 or c in '\\/' for c in name):
            raise ValueError('name')
        if len(rest) == 5 and (rest[3] != '--mime' or not MIME.fullmatch(rest[4])):
            raise ValueError('mime')
        if (not isinstance(data, str) or not data.endswith('\n') or len(data) > 2049
                or not re.fullmatch(r'https://[^\s]+', data[:-1], re.IGNORECASE)):
            raise ValueError('upload')
        return argv, data.encode(), 135
    if data is not None:
        raise ValueError('stdin')
    if cmd == 'list':
        if rest:
            raise ValueError('list')
        return argv, b'', 105
    if len(rest) < 2 or rest[0] != '--id' or not FILE_ID.fullmatch(rest[1]):
        raise ValueError('file')
    rest = rest[2:]
    if cmd == 'read' and len(rest) >= 2 and rest[0] == '--offset':
        if not re.fullmatch(r'[0-9]{1,20}', rest[1]):
            raise ValueError('offset')
        rest = rest[2:]
    if rest not in ([], ['--confirm-pii']):
        raise ValueError('flags')
    return argv, b'', 105


def reply(connection, code):
    connection.sendall(json.dumps({'ok': False, 'error': code}).encode())


def run(argv, data, timeout):
    with subprocess.Popen(
        ['/usr/bin/python3', '-I', '-S', '-B', OCF, *argv],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        env={'PATH': '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
             'LANG': 'C.UTF-8', 'PYTHONDONTWRITEBYTECODE': '1'},
        start_new_session=True,
    ) as child, selectors.DefaultSelector() as selector:
        child.stdin.write(data)
        child.stdin.close()
        selector.register(child.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + timeout
        output = bytearray()
        try:
            while time.monotonic() < deadline:
                if not selector.select(max(0, deadline - time.monotonic())):
                    break
                chunk = os.read(child.stdout.fileno(), min(65536, MAX_OUTPUT + 1 - len(output)))
                if not chunk:
                    child.wait(timeout=max(0, deadline - time.monotonic()))
                    return bytes(output)
                output.extend(chunk)
                if len(output) > MAX_OUTPUT:
                    return b'{"ok":false,"error":"connector_files_output_too_large"}'
        except subprocess.TimeoutExpired:
            pass
        finally:
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        return b'{"ok":false,"error":"connector_files_timeout"}'


def handle(connection):
    with connection:
        connection.settimeout(4)
        try:
            with connection.makefile('rb') as data:
                request = data.read(MAX_REQUEST + 1)
            if len(request) > MAX_REQUEST:
                return reply(connection, 'connector_files_bad_request')
            argv, data, timeout = validate(json.loads(request))
            connection.sendall(run(argv, data, timeout))
        except (ValueError, UnicodeError):
            reply(connection, 'connector_files_bad_request')
        except OSError:
            pass


def serve(listener, uid):
    slots = threading.BoundedSemaphore(2)
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
        while True:
            connection, _ = listener.accept()
            peer = connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize('3i'))
            if struct.unpack('3i', peer)[1] != uid:
                connection.close()
                continue
            if not slots.acquire(blocking=False):
                with connection:
                    reply(connection, 'connector_files_busy')
                continue
            workers.submit(handle, connection).add_done_callback(lambda _: slots.release())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--socket', required=True)
    parser.add_argument('--uid', required=True, type=int)
    parser.add_argument('--gid', required=True, type=int)
    args = parser.parse_args()
    if os.geteuid() != 0 or args.uid <= 0 or args.gid <= 0:
        parser.error('the vault peer requires root and an explicit unprivileged peer user and group')
    parent = os.stat(os.path.dirname(args.socket), follow_symlinks=False)
    binary = os.stat(OCF, follow_symlinks=False)
    if (parent.st_uid != 0 or parent.st_mode & 0o022 or not stat.S_ISDIR(parent.st_mode)
            or binary.st_uid != 0 or binary.st_mode & 0o022 or not stat.S_ISREG(binary.st_mode)):
        parser.error('unexpected socket directory or connector executable custody')
    if os.path.lexists(args.socket):
        parser.error('socket path already exists; use a service-owned runtime directory')
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(args.socket)
        try:
            os.chown(args.socket, 0, args.gid)
            os.chmod(args.socket, 0o660)
            listener.listen(8)
            serve(listener, args.uid)
        finally:
            os.unlink(args.socket)


if __name__ == '__main__':
    main()
