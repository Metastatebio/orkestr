#!/usr/bin/python3
"""Password and invitation exchange for a standalone static demo."""
import argparse
import base64
from collections import Counter
import hashlib
import hmac
from html import escape
from http.cookies import CookieError, SimpleCookie
from http.server import BaseHTTPRequestHandler
from ipaddress import ip_address
import json
from pathlib import Path
import secrets
from socketserver import ThreadingMixIn, UnixStreamServer
import threading
import time
from urllib.parse import parse_qs, urlsplit


PREFIX = "/__demo/access"
COOKIE = "__Host-orkestr_demo"
SESSION_SECONDS = 8 * 60 * 60
ITERATIONS = 600_000
FORM = """<!doctype html><html lang="{lang}"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title><script src="/__demo/access/invite.js" defer></script>
<style>body{margin:0;min-height:100vh;display:grid;place-items:center;background:#f6f7f5;color:#182a23;
font:1rem/1.5 system-ui,sans-serif}main{box-sizing:border-box;width:min(26rem,calc(100% - 2rem));
padding:clamp(1.25rem,5vw,2.25rem);background:white;border:1px solid #dfe5df;border-radius:.75rem}
h1{font-size:1.55rem;margin:0 0 1.15rem}label{display:block;font-weight:600}
input,button{box-sizing:border-box;width:100%;margin-top:.45rem;padding:.7rem;font:inherit;border-radius:.35rem}
input{border:1px solid #64746b}button{border:0;background:#235641;color:white;cursor:pointer;margin-top:.85rem}
input:focus,button:focus{outline:2px solid #235641;outline-offset:2px}p:empty{display:none}
</style></head><body><main><h1>{title}</h1><p id="access-status" role="status" data-check="{check_message}" data-fail="{fail_message}">{message}</p>
<form action="/__demo/access/password" method="post"><label for="password">{password_label}</label>
<input id="password" name="password" type="password" autocomplete="current-password" maxlength="128" required>
<button type="submit">{open_label}</button></form></main></body></html>"""

FORM_COPY = {
    "en": {
        "password_label": "Demo password", "open_label": "Open demo",
        "check_message": "Checking invitation link …",
        "fail_message": "This invitation link could not be verified. Enter the demo password.",
        "invalid": "Access denied. Enter the demo password.",
        "limited": "Too many attempts. Please try again later.",
        "busy": "Please try again in a moment.",
    },
    "de": {
        "password_label": "Demo-Passwort", "open_label": "Demo öffnen",
        "check_message": "Einladungslink wird geprüft …",
        "fail_message": "Der Einladungslink konnte nicht bestätigt werden. Bitte geben Sie das Demo-Passwort ein.",
        "invalid": "Zugangsdaten ungültig. Bitte geben Sie das Demo-Passwort ein.",
        "limited": "Zu viele Versuche. Bitte versuchen Sie es später erneut.",
        "busy": "Bitte versuchen Sie es gleich erneut.",
    },
}


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def derive(password, salt):
    return hashlib.pbkdf2_hmac("sha256", password.encode(), salt, ITERATIONS)


class Gate:
    def __init__(self, config, script):
        self.origin = config["origin"]
        origin = urlsplit(self.origin)
        self.host = origin.netloc
        self.key = bytes.fromhex(config["session_key"])
        self.salt = bytes.fromhex(config["password_salt"])
        self.password = bytes.fromhex(config["password_digest"])
        self.invite = bytes.fromhex(config["invite_digest"])
        self.invite_expires = int(config["invite_expires"])
        if (origin.scheme != "https" or not origin.hostname or origin.username is not None
                or self.origin != f"https://{self.host}"
                or len(self.key) != 32 or len(self.salt) != 16 or len(self.password) != 32 or len(self.invite) != 32):
            raise ValueError("Invalid static demo gate configuration")
        self.lang = config.get("language", "en")
        self.title = config.get("title", "Protected demo")
        if self.lang not in FORM_COPY or not isinstance(self.title, str) or not 1 <= len(self.title) <= 80:
            raise ValueError("Invalid static demo display settings")
        self.copy = FORM_COPY[self.lang]
        self.script = script
        self.lock = threading.Lock()
        self.password_slots = threading.BoundedSemaphore(4)
        self.buckets = {"password": {}, "invite": {}}
        self.totals = {"password": Counter(), "invite": Counter()}

    def allow(self, action, client, now):
        window, global_window = now // 600, now // 60
        per_client, total = (8, 60) if action == "password" else (20, 150)
        with self.lock:
            totals = self.totals[action]
            if global_window not in totals:
                totals.clear()
            counts = self.buckets[action]
            if counts and next(iter(counts))[0] != window:
                counts.clear()
            key = (window, client)
            if totals[global_window] >= total or counts.get(key, 0) >= per_client:
                return False
            totals[global_window] += 1
            counts[key] = counts.get(key, 0) + 1
            return True

    def session(self, now):
        exp = now + SESSION_SECONDS
        data = f"{exp}.{secrets.token_urlsafe(18)}"
        sig = b64(hmac.digest(self.key, data.encode(), "sha256"))
        return f"{data}.{sig}"

    def verify_session(self, header, now):
        if len(header) > 4096:
            return False
        try:
            cookie = SimpleCookie(header).get(COOKIE)
            if not cookie:
                return False
            exp, nonce, signature = cookie.value.split(".")
            value = (exp + "." + nonce).encode("ascii")
            valid_until = int(exp)
        except (CookieError, ValueError):
            return False
        expected = b64(hmac.digest(self.key, value, "sha256"))
        return now < valid_until <= now + SESSION_SECONDS and hmac.compare_digest(expected.encode(), signature.encode())


class Request(BaseHTTPRequestHandler):
    server_version = "DemoAccess"
    sys_version = ""

    def log_message(self, *_):
        return

    def reply(self, status, data=b"", content_type="text/plain; charset=utf-8", headers=None):
        self.send_response_only(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "private, no-store")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("X-Robots-Tag", "noindex, nofollow")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Connection", "close")
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        try:
            self.end_headers()
            if data and self.command != "HEAD":
                self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            return

    def form(self, status, message=""):
        gate = self.server.gate
        fields = {**gate.copy, "lang": gate.lang, "title": gate.title, "message": gate.copy.get(message, "")}
        page = FORM
        for key in ("lang", "password_label", "open_label", "check_message", "fail_message", "message", "title"):
            page = page.replace("{" + key + "}", escape(fields[key], quote=True))
        page = page.encode()
        self.reply(status, page, "text/html; charset=utf-8")

    def do_GET(self):
        if self.headers.get("Host") != self.server.gate.host:
            return self.reply(404)
        if self.path == "/__demo/check":
            if self.server.gate.verify_session(self.headers.get("Cookie", ""), int(time.time())):
                return self.reply(204)
            return self.form(401)
        if self.path == PREFIX + "/":
            return self.form(200)
        if self.path == PREFIX + "/invite.js":
            return self.reply(200, self.server.gate.script, "text/javascript; charset=utf-8")
        self.reply(404)

    do_HEAD = do_GET

    def do_POST(self):
        gate = self.server.gate
        action = self.path.removeprefix(PREFIX + "/")
        if (self.headers.get("Host") != gate.host or not self.path.startswith(PREFIX + "/")
                or action not in ("password", "invite")):
            return self.reply(404)
        origin = self.headers.get("Origin")
        fetch_site = self.headers.get("Sec-Fetch-Site")
        same_origin = origin == gate.origin and fetch_site in (None, "same-origin")
        # Referrer-Policy: no-referrer gives native same-origin form posts an opaque Origin.
        if not (same_origin or origin == "null" and fetch_site == "same-origin"):
            return self.reply(403)
        try:
            length = int(self.headers.get("Content-Length", ""))
            client = str(ip_address(self.headers.get("X-Demo-Client-IP", "")))
            if not 0 < length <= 2048 or self.headers.get_content_type() != "application/x-www-form-urlencoded":
                raise ValueError
            submitted = parse_qs(self.rfile.read(length).decode(), keep_blank_values=True, max_num_fields=1)
            value, = submitted[action]
        except (KeyError, ValueError):
            return self.reply(400)
        now = int(time.time())
        if not gate.allow(action, client, now):
            return self.form(429, "limited")
        if action == "password":
            if not gate.password_slots.acquire(blocking=False):
                return self.form(429, "busy")
            try:
                valid = len(value) <= 128 and hmac.compare_digest(derive(value.strip(), gate.salt), gate.password)
            finally:
                gate.password_slots.release()
        else:
            digest = hashlib.sha256(value.encode()).digest()
            valid = now < gate.invite_expires and hmac.compare_digest(digest, gate.invite)
        if not valid:
            return self.form(401, "invalid")
        cookie = (f"{COOKIE}={gate.session(now)}; Path=/; Max-Age={SESSION_SECONDS}; "
                  "Secure; HttpOnly; SameSite=Lax")
        self.reply(204 if action == "invite" else 303, headers={"Set-Cookie": cookie, "Location": "/"})


class Server(ThreadingMixIn, UnixStreamServer):
    daemon_threads = True
    request_queue_size = 32

    def get_request(self):
        conn, address = super().get_request()
        conn.settimeout(4)
        return conn, address


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--socket", type=Path, required=True)
    options = parser.parse_args()
    gate = Gate(json.loads(options.config.read_text()), Path(__file__).with_name("invite.js").read_bytes())
    with Server(str(options.socket), Request) as server:
        server.gate = gate
        options.socket.chmod(0o660)
        server.serve_forever()


if __name__ == "__main__":
    main()
