"""Isolated fixtures for the W1-11 proposed rewrites."""
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
import json
import os
from pathlib import Path
import stat
from tempfile import TemporaryDirectory
from threading import Thread
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
NOW = 1_800_000_000_000


def load(package, entry):
    source = ROOT / package / "bin" / entry
    loader = SourceFileLoader(entry.replace(".", "_"), str(source))
    spec = spec_from_loader(loader.name, loader)
    module = module_from_spec(spec)
    loader.exec_module(module)
    return module


class Rewrites(unittest.TestCase):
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

        with TemporaryDirectory() as work, HTTPServer(("127.0.0.1", 0), FakeCore) as core:
            (Path(work) / "core-read").write_text(synthetic)
            thread = Thread(target=core.serve_forever)
            thread.start()
            try:
                with patch.dict(os.environ, {"CREDENTIALS_DIRECTORY": work,
                                             "ORKESTR_CORE_READ_ORIGIN": f"http://127.0.0.1:{core.server_port}"}):
                    self.assertEqual(list(client.pages("timers", state="enabled")), [{"namespace": "fixture"}])
                    self.assertIn("after=4", requests[1])
                    with self.assertRaises(client.ReadRefused):
                        list(client.pages("posts"))
            finally:
                core.shutdown()
                thread.join()
        self.assertEqual(len(requests), 3)
        self.assertEqual((ROOT / "platform.alert-class-report/bin/core_read.py").read_bytes(),
                         (ROOT / "platform.timer-stall-watch/bin/core_read.py").read_bytes())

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
