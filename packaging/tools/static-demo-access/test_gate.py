import hashlib
from http.client import HTTPConnection
from pathlib import Path
import socket
from tempfile import TemporaryDirectory
import threading
import time
import unittest
from urllib.parse import urlencode

from gate import COOKIE, Gate, PREFIX, Request, Server, derive


class UnixConnection(HTTPConnection):
    def __init__(self, path):
        super().__init__("demo.example.invalid", timeout=4)
        self.path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


class GateTest(unittest.TestCase):
    def setUp(self):
        self.directory = TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.path = Path(self.directory.name) / "access.sock"
        self.origin = "https://demo.example.invalid"
        self.password = "synthetic-password"
        self.invite = "synthetic-invitation"
        salt = bytes(16)
        self.gate = Gate({
            "origin": self.origin,
            "title": "Synthetic <demo>",
            "password_salt": salt.hex(),
            "password_digest": derive(self.password, salt).hex(),
            "invite_digest": hashlib.sha256(self.invite.encode()).hexdigest(),
            "invite_expires": int(time.time()) + 3600,
            "session_key": bytes(32).hex(),
        }, b"")
        server = Server(str(self.path), Request)
        server.gate = self.gate
        worker = threading.Thread(target=server.serve_forever)
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)

    def request(self, method, path, body=None, headers=None):
        client = UnixConnection(self.path)
        try:
            client.request(method, path, body, headers or {})
            response = client.getresponse()
            return response.status, dict(response.getheaders()), response.read().decode()
        finally:
            client.close()

    def post(self, action, value, origin=None):
        return self.request("POST", f"{PREFIX}/{action}", urlencode({action: value}), {
            "Content-Type": "application/x-www-form-urlencoded",
            "Origin": self.origin if origin is None else origin,
            "Sec-Fetch-Site": "same-origin", "X-Demo-Client-IP": "192.0.2.1",
        })

    def assert_authenticated(self, cookie_header):
        cookie = cookie_header.split(";", 1)[0]
        self.assertTrue(cookie.startswith(COOKIE + "="))
        for flag in ("Secure", "HttpOnly", "SameSite=Lax", "Max-Age=28800"):
            self.assertIn(flag, cookie_header)
        self.assertEqual(self.request("GET", "/__demo/check", headers={"Cookie": cookie})[0], 204)
        self.assertEqual(self.request("GET", "/__demo/check", headers={"Cookie": cookie + "a"})[0], 401)

    def test_password_form_and_exchange(self):
        status, headers, body = self.request("GET", "/__demo/check")
        self.assertEqual(status, 401)
        self.assertNotIn("WWW-Authenticate", headers)
        self.assertEqual(body.count("<input "), 1)
        self.assertIn('type="password"', body)
        self.assertIn("Synthetic &lt;demo&gt;", body)
        status, headers, _ = self.post("password", "incorrect")
        self.assertEqual(status, 401)
        self.assertNotIn("Set-Cookie", headers)
        status, headers, _ = self.post("password", self.password)
        self.assertEqual((status, headers["Location"]), (303, "/"))
        self.assert_authenticated(headers["Set-Cookie"])

    def test_invite_exchange_scope_and_expiry(self):
        self.assertEqual(self.post("invite", self.invite, "https://other.invalid")[0], 403)
        status, headers, _ = self.post("invite", self.invite)
        self.assertEqual((status, headers["Location"]), (204, "/"))
        self.assertEqual(headers["Referrer-Policy"], "no-referrer")
        self.assert_authenticated(headers["Set-Cookie"])
        self.gate.invite_expires = int(time.time()) - 1
        self.assertEqual(self.post("invite", self.invite)[0], 401)
        self.assertEqual(self.request("GET", "/private.pdf")[0], 404)

    def test_rate_limit(self):
        for _ in range(8):
            self.assertTrue(self.gate.allow("password", "192.0.2.2", 100))
        self.assertFalse(self.gate.allow("password", "192.0.2.2", 100))
        self.assertTrue(self.gate.allow("password", "192.0.2.2", 600))


if __name__ == "__main__":
    unittest.main()
