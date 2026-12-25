"""Submit a structured notice to the Host owner router's private ingress."""
import errno
import json
import socket
import struct
import subprocess

SOCKET = '/run/orkestr/owner-notice.sock'
MAX_FRAME = 8192
ACCEPTED = b'{"status":"accepted"}'


def submit(args, *, timeout=20, **_):
    if args[0] != 'orkestr-notify' or len(args) != 17:
        raise ValueError('owner_notice_arguments')
    flags = args[1::2]
    if any(not flag.startswith('--') for flag in flags) or len(set(flags)) != len(flags):
        raise ValueError('owner_notice_arguments')
    notice = dict(zip((flag[2:] for flag in flags), args[2::2], strict=True))
    payload = json.dumps(notice, ensure_ascii=False, separators=(',', ':')).encode()
    if len(payload) > MAX_FRAME:
        raise OSError(errno.EMSGSIZE, 'owner_notice_bound')
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
        peer.settimeout(timeout)
        peer.connect(SOCKET)
        _, uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != 0:
            raise OSError(errno.EACCES, 'owner_notice_peer')
        if peer.send(payload) != len(payload) or peer.recv(MAX_FRAME + 1) != ACCEPTED:
            raise OSError(errno.EIO, 'owner_notice_refused')
    return subprocess.CompletedProcess(args, 0)
