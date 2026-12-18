"""Isolated fixtures for the W1-11 proposed rewrites."""
import hashlib
from http.server import BaseHTTPRequestHandler
from socketserver import UnixStreamServer
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
HOST = os.environ.get("ORKESTR_PARITY_HOST_CHECKOUT")
NOW = 1_800_000_000_000


def load(package, entry):
    source = ROOT / package / "bin" / entry
    loader = SourceFileLoader(entry.replace(".", "_"), str(source))
    spec = spec_from_loader(loader.name, loader)
    module = module_from_spec(spec)
    loader.exec_module(module)
    return module


class Rewrites(unittest.TestCase):
    @unittest.skipUnless(HOST and shutil.which("bwrap"), "pinned Host checkout and bubblewrap required")
    def test_apps_links_legacy_and_offline_installer_replay(self):
        legacy = Path(HOST) / "ops/orkestr-app-links/install.sh"
        runner = ROOT / "orkestr.app-links/bin/install"
        with TemporaryDirectory() as work:
            root = Path(work)
            source = root / "source"
            source.mkdir()
            output = root / "output"
            output.mkdir()
            target = output / "app-links.json"
            overlay = source / target.name
            sandbox = ["bwrap", "--unshare-all", "--uid", "0", "--gid", "0", "--die-with-parent",
                       "--clearenv", "--setenv", "PATH", "/usr/bin", "--ro-bind", "/usr", "/usr",
                       "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
                       "--symlink", "usr/lib64", "/lib64", "--ro-bind", str(source), "/areas/app-links-source",
                       "--bind", str(output), "/areas/app-links"]
            old = [*sandbox, "--ro-bind", str(source), "/fixture/ops/orkestr-app-links",
                   "--setenv", "ORKESTR_V2_HOME", "/areas/app-links", "--chdir", "/fixture",
                   "--ro-bind", str(legacy), "/install-legacy", "--", "/bin/sh", "/install-legacy"]
            new = [*sandbox, "--ro-bind", str(runner), "/install", "--", "/install",
                   "--source", "/areas/app-links-source/app-links.json",
                   "--data-directory", "/areas/app-links"]

            def write(version):
                value = {"format": "orkestr-app-links-v1", "links": [
                    {"id": "fixture", "title": "Fixture", "url": f"https://example.test/{version}"}]}
                overlay.write_text(json.dumps(value))
                return overlay.read_bytes()

            def invoke(route):
                return subprocess.run(route, input="{}", text=True, capture_output=True, check=True, timeout=10).stdout

            first = write("legacy")
            self.assertIn("installed", invoke(old))
            old_inode = target.stat().st_ino
            self.assertEqual(json.loads(invoke(new)), {"status": "unchanged"})
            self.assertEqual(target.stat().st_ino, old_inode)

            second = write("core")
            self.assertEqual(json.loads(invoke(new)), {"status": "installed"})
            new_inode = target.stat().st_ino
            self.assertEqual(json.loads(invoke(new)), {"status": "unchanged"})
            self.assertIn("unchanged", invoke(old))
            self.assertEqual(target.stat().st_ino, new_inode)

            third = write("restored")
            self.assertIn("installed", invoke(old))
            self.assertEqual(target.read_bytes(), third)
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o600)
            self.assertEqual({file.read_bytes() for file in output.glob("app-links.json.*")}, {first, second})
            self.assertEqual(len(list(output.glob("app-links.json.*"))), 2)

    def test_apps_links_runner_uses_only_the_attested_core_publication(self):
        tool = load("orkestr.app-links", "install")
        invocation = "00000000-0000-4000-8000-000000000001"
        token = "b" * 64
        requests = []

        class Core(BaseHTTPRequestHandler):
            def do_POST(self):
                requests.append((self.path, self.headers["x-orkestr-capability-token"]))
                body = json.dumps({"invocation": invocation, "changed": True}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        with TemporaryDirectory() as work:
            socket_path = Path(work) / "core.sock"
            (Path(work) / "core-read").write_text(token)
            env = {"CREDENTIALS_DIRECTORY": work, "ORKESTR_CORE_READ_SOCKET": str(socket_path),
                   "ORKESTR_CORE_READ_UID": str(os.getuid()), "ORKESTR_CAPABILITY_INVOCATION": invocation}
            with UnixStreamServer(str(socket_path), Core) as server:
                thread = Thread(target=server.serve_forever)
                thread.start()
                try:
                    with patch.dict(os.environ, env, clear=True):
                        self.assertEqual(tool.publish(), {"status": "installed", "receipt": invocation})
                        with patch.dict(os.environ, {"ORKESTR_CORE_READ_UID": str(os.getuid() + 1)}):
                            with self.assertRaisesRegex(ValueError, "app_links_peer"):
                                tool.publish()
                finally:
                    server.shutdown()
                    thread.join()
        self.assertEqual(requests, [("/internal/v1/capability-effects/app-links", token)])

    def test_timer_lateness_skip_and_pause(self):
        watch = load("platform.timer-stall-watch", "watch")
        timer = {
            "namespace": "synthetic",
            "generation": 2,
            "controller_armed": True,
            "schedule": ["interval", 60_000],
            "next_due_ms": NOW - 121_000,
            "skip_dates": [],
            "skip_timezone": "UTC",
            "pause_until_ms": None,
            "policy_pause_until_ms": None,
        }
        active, counts = watch.evaluate([
            timer,
            {**timer, "controller_armed": False, "namespace": "unarmed"},
            {**timer, "pause_until_ms": NOW + 1000},
            {**timer, "skip_dates": ["2027-01-15"]},
            {**timer, "policy_pause_until_ms": NOW - 1000},
        ], NOW)
        self.assertEqual([item["reason"] for item in active], ["next_due_overdue", "controller_not_armed"])
        self.assertEqual(counts, {"enabled": 5, "paused": 1, "skipped_date": 1, "unknown_schedule": 0, "stalled": 2})

    def test_alert_report_downgrade_and_emergency(self):
        report = load("platform.alert-class-report", "report")
        posts = [
            (100, "⚠️ What happened: Retry for input 21\nImpact on you: none"),
            (110, "⚠️ What happened: Retry for input 22\nImpact on you: none"),
            (120, "🚨 What happened: Retry for input 22\nImpact on you: outage"),
        ]
        classes = [{"name": "retry", "title": "Retry for input", "route": "digest",
                    "mask": [[r"\d+", "N"]], "severities": ["warn"]}]
        result = report.analyse(posts, classes)
        self.assertEqual(result["posts_immediate_before"], 3)
        self.assertEqual(result["posts_immediate_after"], 1)
        self.assertEqual(result["digest_lines_after"], {"retry": 1})
        self.assertEqual(result["items_immediate_after"], {"other-crit": 1})
        with patch.object(report, "pages", return_value=iter([{"conversation_id": "synthetic",
                                                               "author": "operator", "created_ms": 1}])):
            with self.assertRaises(report.ReadRefused):
                list(report.load_posts("synthetic", 0))

    def test_core_client_uses_only_read_header_and_never_redirects(self):
        client = load("platform.timer-stall-watch", "core_read.py")
        synthetic = "a" * 64
        requests = []

        class FakeCore(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                requests.append(self.path)
                if self.headers.get("x-orkestr-capability-token") != synthetic or self.headers.get("Authorization"):
                    self.send_error(403)
                    return
                if self.path.startswith("/api/v2/capability-read/posts"):
                    self.send_response(307)
                    self.send_header("Location", "/must-not-follow")
                    self.end_headers()
                    return
                results = [{"namespace": "fixture"}] if len(requests) == 1 else []
                body = json.dumps({"items": results, "next_after": 4 if results else None}).encode()
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

        with TemporaryDirectory() as work:
            path = Path(work) / "core.sock"
            (Path(work) / "core-read").write_text(synthetic)
            with UnixStreamServer(str(path), FakeCore) as core:
                # The actual custody check refuses temporary directories
                # beneath a world-writable ancestor.
                with self.assertRaisesRegex(client.ReadRefused, "core_read_socket"):
                    client.check_socket_path(path, os.getuid())
                thread = Thread(target=core.serve_forever)
                thread.start()
                try:
                    env = {"CREDENTIALS_DIRECTORY": work, "ORKESTR_CORE_READ_SOCKET": str(path),
                           "ORKESTR_CORE_READ_UID": str(os.getuid())}
                    with patch.dict(os.environ, env), patch.object(client, "check_socket_path"):
                        self.assertEqual(list(client.pages("timers", state="enabled")), [{"namespace": "fixture"}])
                        self.assertIn("after=4", requests[1])
                        with self.assertRaisesRegex(client.ReadRefused, "core_read_status"):
                            list(client.pages("posts"))
                        with patch.dict(os.environ, {"ORKESTR_CORE_READ_UID": str(os.getuid() + 1)}):
                            with self.assertRaisesRegex(client.ReadRefused, "core_read_peer"):
                                list(client.pages("timers"))
                finally:
                    core.shutdown()
                    thread.join()
        self.assertEqual(len(requests), 3)
        self.assertEqual((ROOT / "platform.alert-class-report/bin/core_read.py").read_bytes(),
                         (ROOT / "platform.timer-stall-watch/bin/core_read.py").read_bytes())

    def test_alert_report_reads_worst_case_escaped_pages_and_sparse_cursors(self):
        report = load("platform.alert-class-report", "report")
        client = __import__("core_read")
        paths = []
        text = "\x01" * 16_000
        items = [{"conversation_id": "synthetic", "author": "operator", "created_ms": NOW, "text": text}]
        pages = iter([
            {"items": [], "next_after_ms": NOW, "next_after": 25},
            {"items": items * client.POST_PAGE_LIMIT, "next_after_ms": NOW + 1, "next_after": 16},
            {"items": items, "next_after_ms": None, "next_after": None},
        ])

        class FakeCore(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                paths.append(self.path)
                body = json.dumps(next(pages)).encode("ascii")
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

        with TemporaryDirectory() as work:
            path = Path(work) / "core.sock"
            (Path(work) / "core-read").write_text("a" * 64)
            with UnixStreamServer(str(path), FakeCore) as core:
                thread = Thread(target=core.serve_forever)
                thread.start()
                try:
                    env = {"CREDENTIALS_DIRECTORY": work, "ORKESTR_CORE_READ_SOCKET": str(path),
                           "ORKESTR_CORE_READ_UID": str(os.getuid())}
                    with patch.dict(os.environ, env), patch.object(client, "check_socket_path"):
                        posts = list(report.load_posts("synthetic", NOW))
                finally:
                    core.shutdown()
                    thread.join()
        self.assertEqual(posts, [(NOW, text)] * (client.POST_PAGE_LIMIT + 1))
        self.assertTrue(all(f"limit={client.POST_PAGE_LIMIT}" in path for path in paths))
        self.assertIn("after=25", paths[1])
        self.assertIn(f"after_ms={NOW + 1}", paths[2])

    def test_apps_links_validation_atomic_replace_idempotence_and_custody(self):
        installer = load("orkestr.app-links", "install")
        with TemporaryDirectory() as work:
            root = Path(work)
            data = root / "data"
            data.mkdir()
            source = root / "source.json"
            target = data / "app-links.json"

            def write(url):
                source.write_text(json.dumps({"format": "orkestr-app-links-v1",
                                              "links": [{"id": "tool", "title": "Tool", "url": url}]}))

            write("https://example.test/one")
            self.assertTrue(installer.install(source, data))
            old = target.read_bytes()
            self.assertFalse(installer.install(source, data))
            for invalid in ("http://example.test", "https://127.0.0.1", "https://user@example.test"):
                write(invalid)
                with self.assertRaises(ValueError):
                    installer.install(source, data)
                self.assertEqual(target.read_bytes(), old)
            write("https://example.test/two")
            self.assertTrue(installer.install(source, data))
            self.assertEqual(stat.S_IMODE(target.stat().st_mode), 0o600)
            previous, = data.glob("*.previous-*")
            self.assertEqual(previous.read_bytes(), old)
            self.assertEqual(stat.S_IMODE(previous.stat().st_mode), 0o600)
            target.unlink()
            target.symlink_to(source)
            with self.assertRaises(ValueError):
                installer.install(source, data)

    def test_all_rewrites_have_pinned_public_payload_and_default_deny(self):
        for name in ("orkestr.app-links", "platform.alert-class-report", "platform.timer-stall-watch"):
            cap = ROOT / name
            pins = json.loads((cap / "source-pins.json").read_text())
            self.assertRegex(pins["source_commit"], r"^[0-9a-f]{40}$")
            self.assertRegex(pins["source_tree"], r"^[0-9a-f]{40}$")
            present = {str(path.relative_to(cap)) for path in cap.rglob("*") if path.is_file()}
            covered = {item["path"] for item in pins["files"] if not item.get("retained_in_host")}
            self.assertEqual(present - {"orkestr.yaml", "README.md", "source-pins.json"}
                             - {name for name in present if name.startswith("schemas/")}, covered)
            for item in pins["files"]:
                if item.get("source_sha256"):
                    self.assertRegex(item["source_sha256"], r"^[0-9a-f]{64}$")
                if not item.get("retained_in_host"):
                    self.assertEqual(hashlib.sha256((cap / item["path"]).read_bytes()).hexdigest(),
                                     item["payload_sha256"])
            self.assertIn("lifecycle: proposed", (cap / "orkestr.yaml").read_text())
            self.assertIn("chats: []", (cap / "orkestr.yaml").read_text())
