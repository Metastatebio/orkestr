"""Submit report Markdown and its short notice through the owner router."""
import errno
import json
import socket
import struct

SOCKET = '/run/orkestr/owner-notice.sock'
MAX_FRAME = 131_072
FIELDS = {'key', 'severity', 'title', 'summary', 'body', 'route', 'evidence'}


def report_notice(args):
    if args[0] != 'orkestr-notify' or args.count('--report') != 1:
        raise ValueError('report_notice_arguments')
    pairs = args[1:]
    pairs.remove('--report')
    flags = pairs[::2]
    if len(flags) != len(FIELDS) or set(flags) != {'--' + field for field in FIELDS}:
        raise ValueError('report_notice_arguments')
    value = dict(zip((flag[2:] for flag in flags), pairs[1::2], strict=True))
    if value['key'] != 'latency-report-daily' or value['severity'] != 'info' or value['route'] != 'immediate':
        raise ValueError('report_notice_scope')
    value['evidence'] = [value['evidence']]
    return dict(value, report=True, impact='', action='', **{'email-subject': ''})


def submit(args, *, timeout=60):
    payload = json.dumps(report_notice(args), ensure_ascii=False, separators=(',', ':')).encode()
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
    return 0
