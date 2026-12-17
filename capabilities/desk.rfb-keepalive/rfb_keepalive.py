"""Hold one passive viewer on a local x11vnc -reflect framebuffer.

x11vnc 0.9.16 in -reflect mode reads its upstream VNC server (here QEMU) on
every poll only while at least one viewer is connected. With none, its
watch_loop handles one upstream message per 10 s (screen.c, `lastone + 10`).
QEMU sends cursor-shape updates unrequested, so a busy cursor queues hundreds
of them ahead of the next screen update, and a short-lived client such as the
native desk controller gets x11vnc's stale copy for minutes.

This viewer keeps one shared connection open so x11vnc keeps reading. After
the handshake it sends nothing: no input, no update request, no encodings.
It discards anything the server sends, and exits when the connection ends so
that systemd restarts it.

Run: python3 -I -S -B rfb_keepalive.py PORT
"""
import socket
import sys

HANDSHAKE_TIMEOUT_SECONDS = 10


def require(value, reason):
    if not value:
        raise ConnectionError(reason)


def read_exact(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        require(chunk, 'connection_closed')
        data.extend(chunk)
    return bytes(data)


def connect(port):
    """Open a shared RFB 3.8 session without authentication; return the socket."""
    require(type(port) is int and 1 <= port <= 65535, 'port_invalid')
    sock = socket.create_connection(('127.0.0.1', port), timeout=HANDSHAKE_TIMEOUT_SECONDS)
    try:
        require(read_exact(sock, 12) in (b'RFB 003.007\n', b'RFB 003.008\n'), 'protocol_invalid')
        sock.sendall(b'RFB 003.008\n')
        count = read_exact(sock, 1)[0]
        require(count and 1 in read_exact(sock, count), 'auth_required')
        sock.sendall(b'\x01')
        require(read_exact(sock, 4) == b'\0\0\0\0', 'auth_refused')
        sock.sendall(b'\x01')  # Shared: never disconnect other viewers.
        init = read_exact(sock, 24)
        read_exact(sock, int.from_bytes(init[20:24], 'big'))
        sock.settimeout(None)
        return sock
    except BaseException:
        sock.close()
        raise


def drain(sock):
    """Discard server output until the connection ends."""
    while sock.recv(65536):
        pass


def main(argv):
    if len(argv) != 2 or not argv[1].isdigit():
        print('usage: rfb_keepalive.py PORT', file=sys.stderr)
        return 2
    sock = connect(int(argv[1]))
    print(f'holding a passive viewer on 127.0.0.1:{argv[1]}', flush=True)
    try:
        drain(sock)
    finally:
        sock.close()
    print('connection ended', flush=True)
    return 1


if __name__ == '__main__':
    try:
        raise SystemExit(main(sys.argv))
    except OSError as error:
        print(f'keepalive failed: {type(error).__name__}: {error}', flush=True)
        raise SystemExit(1)
