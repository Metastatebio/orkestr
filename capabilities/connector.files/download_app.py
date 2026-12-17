#!/usr/bin/python3 -I -S -B
"""Connector files download app: an Orkestr Sites socket app (slug `files`), standard library only.

GET /d/<token> streams one pending link copy from the links folder (tmpfs, written by `ocf link`) once, then deletes
it. The Sites gate puts exactly one X-Orkestr-Owner-Sub (the signed-in owner's Keycloak id) on every request; anything
else is 403. The app never reads /srv/orkestr-vault, never logs paths (they hold the token) and never lists links.

  download_app.py --socket /run/orkestr-sites-apps/files/app.sock --links-root /run/orkestr-connector-files/links
  owner id from env ORKESTR_OWNER_SUB (systemd EnvironmentFile)
"""
import argparse
import hashlib
import hmac
import http.server
import json
import os
import re
import secrets
import shutil
import socket
import socketserver
import sys
import time

TOKEN_RE = re.compile(r'^/d/([A-Za-z0-9_-]{43})$')
SUB_RE = re.compile(r'^[A-Za-z0-9][A-Za-z0-9._:@-]{0,254}$')


class Handler(http.server.BaseHTTPRequestHandler):
    server_version = 'ocf-download'
    sys_version = ''
    protocol_version = 'HTTP/1.1'

    def log_message(self, fmt, *args):  # never log the request line: it holds the token
        sys.stderr.write('download %s\n' % (args[1] if len(args) > 1 else '-'))

    def plain(self, code, text):
        body = (text + '\n').encode()
        self.send_response(code)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Cache-Control', 'no-store')
        self.send_header('X-Content-Type-Options', 'nosniff')
        self.send_header('Connection', 'close')
        self.end_headers()
        if self.command != 'HEAD':
            self.wfile.write(body)

    def owner_ok(self):
        subs = self.headers.get_all('X-Orkestr-Owner-Sub') or []
        want = self.server.owner_sub
        return len(subs) == 1 and bool(want) and hmac.compare_digest(subs[0].encode(), want.encode())

    def do_GET(self):
        if not self.owner_ok():
            return self.plain(403, 'Forbidden')
        m = TOKEN_RE.match(self.path)
        if not m:
            return self.plain(404, 'Not found')
        root = self.server.links_root
        h = hashlib.sha256(m.group(1).encode()).hexdigest()
        src = os.path.join(root, h)
        claimed = os.path.join(root, '.used-' + secrets.token_hex(8))
        try:
            os.rename(src, claimed)  # atomic claim: a second request finds nothing
        except OSError:
            return self.plain(404, 'Not found')
        try:
            try:
                with open(os.path.join(claimed, 'meta.json'), 'rb') as fh:
                    meta = json.loads(fh.read())
                fd = os.open(os.path.join(claimed, 'blob'), os.O_RDONLY | os.O_NOFOLLOW)
            except (OSError, ValueError):
                return self.plain(404, 'Not found')
            if float(meta.get('expires_ts', 0)) <= time.time():
                os.close(fd)
                return self.plain(410, 'Gone')
            shutil.rmtree(claimed, ignore_errors=True)  # the open descriptor keeps the bytes readable
            name = re.sub(r'[^A-Za-z0-9._ -]', '_', str(meta.get('name', 'file')))[:120] or 'file'
            with os.fdopen(fd, 'rb') as fh:
                size = os.fstat(fh.fileno()).st_size
                self.send_response(200)
                self.send_header('Content-Type', 'application/octet-stream')
                self.send_header('Content-Length', str(size))
                self.send_header('Content-Disposition', 'attachment; filename="%s"' % name)
                self.send_header('X-Content-Type-Options', 'nosniff')
                self.send_header('Cache-Control', 'no-store')
                self.send_header('Connection', 'close')
                self.end_headers()
                while True:
                    chunk = fh.read(1 << 16)
                    if not chunk:
                        break
                    self.wfile.write(chunk)
        finally:
            shutil.rmtree(claimed, ignore_errors=True)

    def do_HEAD(self):
        self.plain(405, 'Method not allowed')

    do_POST = do_PUT = do_DELETE = do_PATCH = do_HEAD


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    request_queue_size = 16

    def __init__(self, path, links_root, owner_sub, mode=0o660):
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        self.links_root, self.owner_sub, self.server_name, self.server_port = links_root, owner_sub, 'files', 0
        super().__init__(path, Handler)
        os.chmod(path, mode)

    def get_request(self):
        request, _ = super().get_request()
        return request, ('unix', 0)


def main(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument('--socket', required=True)
    p.add_argument('--links-root', required=True)
    p.add_argument('--socket-mode', default='0660')
    a = p.parse_args(argv)
    sub = os.environ.get('ORKESTR_OWNER_SUB', '')
    if not SUB_RE.match(sub):
        sys.stderr.write('ORKESTR_OWNER_SUB is missing or invalid\n')
        return 1
    os.umask(0o077)
    srv = Server(a.socket, a.links_root, sub, int(a.socket_mode, 8))
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == '__main__':
    sys.exit(main())
