"""Run with: python3 -I -S -B deployments/desktop-control/tests/test_rfb_keepalive.py"""
import importlib.util
from pathlib import Path
import socket
import threading
import unittest

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('rfb_keepalive', ROOT / 'rfb_keepalive.py')
k = importlib.util.module_from_spec(spec)
spec.loader.exec_module(k)


class FakeServer:
    """One-connection loopback RFB server that records every byte the client sends."""

    def __init__(self, banner=b'RFB 003.008\n', types=b'\x01', result=b'\0\0\0\0', extra=b''):
        self.listener = socket.socket()
        self.listener.bind(('127.0.0.1', 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.banner, self.types, self.result, self.extra = banner, types, result, extra
        self.received = bytearray()
        self.release = threading.Event()
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def read(self, conn, size):
        data = k.read_exact(conn, size)
        self.received.extend(data)
        return data

    def serve(self):
        conn, _ = self.listener.accept()
        conn.settimeout(5)
        try:
            conn.sendall(self.banner)
            self.read(conn, 12)
            conn.sendall(bytes([len(self.types)]) + self.types)
            if 1 not in self.types:
                return
            self.read(conn, 1)
            conn.sendall(self.result)
            if self.result != b'\0\0\0\0':
                return
            self.read(conn, 1)
            name = b'x11vnc'
            conn.sendall((1440).to_bytes(2, 'big') + (900).to_bytes(2, 'big') + bytes(16) +
                         len(name).to_bytes(4, 'big') + name)
            conn.sendall(self.extra)
            # Anything the client sends now would be input or an update request.
            conn.settimeout(0.3)
            try:
                while True:
                    data = conn.recv(4096)
                    if not data:
                        break
                    self.received.extend(data)
            except socket.timeout:
                pass
            self.release.wait(5)
        except OSError:
            pass  # The client refused the server and closed first.
        finally:
            conn.close()
            self.listener.close()


class Keepalive(unittest.TestCase):
    def test_handshake_is_shared_and_nothing_is_sent_afterwards(self):
        cut_text = b'\x03\0\0\0' + (5).to_bytes(4, 'big') + b'hello'
        server = FakeServer(extra=cut_text + b'\x02')
        sock = k.connect(server.port)
        try:
            server.thread.join(0.6)
            self.assertEqual(bytes(server.received), b'RFB 003.008\n\x01\x01')
        finally:
            server.release.set()
            sock.close()
        server.thread.join(5)

    def test_drain_discards_server_output_and_returns_when_the_server_closes(self):
        server = FakeServer(extra=b'\x02' * 200000)
        sock = k.connect(server.port)
        try:
            server.release.set()
            k.drain(sock)
        finally:
            sock.close()
        server.thread.join(5)
        self.assertEqual(bytes(server.received), b'RFB 003.008\n\x01\x01')

    def test_refuses_a_server_that_wants_a_password(self):
        server = FakeServer(types=b'\x02')
        with self.assertRaises(ConnectionError):
            k.connect(server.port)
        server.thread.join(5)

    def test_refuses_a_failed_security_result_and_a_non_rfb_banner(self):
        server = FakeServer(result=b'\0\0\0\1')
        with self.assertRaises(ConnectionError):
            k.connect(server.port)
        server.thread.join(5)
        server = FakeServer(banner=b'HTTP/1.1 200')
        with self.assertRaises(ConnectionError):
            k.connect(server.port)
        server.release.set()

    def test_main_exits_nonzero_so_systemd_restarts_it(self):
        server = FakeServer()
        server.release.set()
        self.assertEqual(k.main(['rfb_keepalive.py', str(server.port)]), 1)
        self.assertEqual(k.main(['rfb_keepalive.py']), 2)
        self.assertEqual(k.main(['rfb_keepalive.py', '-1']), 2)

    def test_connection_refused_is_an_oserror(self):
        probe = socket.socket()
        probe.bind(('127.0.0.1', 0))
        port = probe.getsockname()[1]
        probe.close()
        with self.assertRaises(OSError):
            k.connect(port)


if __name__ == '__main__':
    unittest.main()
