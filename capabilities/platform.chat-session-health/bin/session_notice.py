"""Submit an episode to the Host owner router with digest and evidence custody."""
import errno
import json
import socket
import struct
import subprocess

SOCKET = '/run/orkestr/owner-notice.sock'
MAX_FRAME = 8192
FIELDS = {'key', 'severity', 'route', 'title', 'summary', 'impact', 'action', 'evidence'}


def owner_notice(args):
    if args[0] not in ('orkestr-notify', '/usr/local/bin/orkestr-notify') or len(args) != 1 + 2 * len(FIELDS):
        raise ValueError('session_notice_arguments')
    flags = args[1::2]
    if set(flags) != {'--' + field for field in FIELDS}:
        raise ValueError('session_notice_arguments')
    value = dict(zip((flag[2:] for flag in flags), args[2::2], strict=True))
    if value['route'] != 'digest' or value['severity'] != 'info' or not value['key'].startswith('chat-session-health:'):
        raise ValueError('session_notice_scope')
    value['evidence'] = [value['evidence']]
    return dict(value, body='', **{'email-subject': ''})


def submit(args, *, timeout=20, **_):
    payload = json.dumps(owner_notice(args), ensure_ascii=False, separators=(',', ':')).encode()
    if len(payload) > MAX_FRAME:
        raise OSError(errno.EMSGSIZE, 'owner_notice_bound')
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
        peer.settimeout(timeout)
        peer.connect(SOCKET)
        _, uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != 0:
            raise OSError(errno.EACCES, 'owner_notice_peer')
        if peer.send(payload) != len(payload) or peer.recv(MAX_FRAME + 1) != b'{"status":"accepted"}':
            raise OSError(errno.EIO, 'owner_notice_refused')
    return subprocess.CompletedProcess(args, 0, stdout='')
