"""Submit verified incident wakes to the enrolled coordinator route."""
from datetime import datetime, timezone
import json
import socket
import struct

SOCKET = '/run/orkestr/owner-notice.sock'


def notify(root, message, wake):
    with (root / 'notifications.log').open('a') as log:
        log.write(datetime.now(timezone.utc).isoformat() + ' ' + message + '\n')
    if wake:
        submit(message)


def submit(message, path=SOCKET):
    raw = json.dumps({'wake': message}, separators=(',', ':')).encode()
    if len(raw) > 4096:
        raise ValueError('coordinator_wake_bound')
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as peer:
        peer.settimeout(20)
        peer.connect(path)
        _, uid, _ = struct.unpack('3i', peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != 0 or peer.send(raw) != len(raw) or peer.recv(64) != b'{"status":"accepted"}':
            raise OSError('coordinator_wake_refused')
