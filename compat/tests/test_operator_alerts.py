"""Synthetic producer and notify handoff checks, with no protected configuration."""
from contextlib import contextmanager, redirect_stderr
from hashlib import sha256
import http.client
import inspect
from http.server import BaseHTTPRequestHandler, HTTPServer
from io import StringIO
import json
import os
from pathlib import Path
import runpy
import socket
import sys
import tempfile
from threading import Thread
from types import SimpleNamespace
import unittest
from unittest.mock import patch

V2 = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(V2))
from compat import operator_alerts_client as client
from compat import operator_alerts_import as importer
from compat import operator_alerts_notify as notify

AT = 1_767_225_600.125
PROD_RULES = [
    {"match": {"environment": "development", "severity": "critical"}, "action": False, "route": "digest"},
    {"match": {"environment": "production", "severity": "warning"}, "action": True, "route": "immediate"},
]


def item(**overrides):
    return {"key": "example:prod:capacity", "severity": "warn", "title": "Capacity",
            "at": AT, **overrides}


def authority(server):
    host, port = server.getsockname()
    session = SimpleNamespace(host=host, port=port, peer_descriptor_path="synthetic",
                              owner="synthetic", source="synthetic", authority=f"{host}:{port}")

    def connect(host, port, *, timeout, **_):
        # The real pinned-peer handshake is covered by test_service_peer.
        return http.client.HTTPConnection(host, port, timeout=timeout)

    return connect, session, "synthetic-token"


class OperatorAlerts(unittest.TestCase):
    def test_notify_policy_and_untrusted_fields(self):
        default = item(summary="One\nTwo", link="https://example.invalid", case_id="C-1")
        row = notify.event(default, PROD_RULES, "example")
        self.assertEqual((row["source"], row["name"]), ("example:prod", "capacity"))
        self.assertEqual(row["what"], "One Two")
        self.assertEqual(row["case_id"], "#C-1")
        self.assertTrue(row["action_item"])
        self.assertEqual(row["event_id"], notify.event(default, PROD_RULES, "example")["event_id"])
        self.assertNotEqual(row["event_id"], notify.event(item(at=AT + 0.0001), PROD_RULES, "example")["event_id"])
        for overrides, expected in [
            ({"key": "example:dev:capacity", "severity": "crit"}, False),
            ({"key": "example:dev:capacity", "route": "immediate", "alert_action": "ACTION ITEM: yes - check"}, True),
            ({"alert_action": "ACTION ITEM: no (flapping)"}, False),
            ({"key": "usage-daily", "title": "Increase the limit?"}, True),
            ({"key": "usage-daily", "title": "Usage summary"}, False),
            ({"key": "usage-daily", "alert_action_item": True}, True),
            ({"key": "usage-daily", "severity": "crit"}, True),
            ({"severity": "info", "alert_action_item": True}, False),
            ({"severity": "ok", "title": "Resolved?"}, False),
            ({"alert_class": "daily", "title": "Decision?"}, False),
            ({"route": "digest", "severity": "crit"}, False),
        ]:
            with self.subTest(overrides=overrides):
                result = notify.event(item(**overrides), PROD_RULES, "example")
                self.assertIs(result["action_item"], expected)
        for link in ("http://example.invalid", "https://good:bad@example.invalid", "https:///bad", "javascript:void(0)"):
            self.assertIsNone(notify.event(item(link=link), [])["link"])
        capped = notify.event(item(title="é" * 300, key="q" * 200 + ":foo"), [])
        self.assertEqual(len(capped["title"].encode()), 256)
        self.assertLessEqual(len(capped["source"].encode()), 128)

    @contextmanager
    def spool(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "spool"
            path.mkdir()
            with patch.object(notify, "SPOOL", path):
                yield path

    def drain(self, push=None):
        """Run the sender once; its log."""
        namespace = runpy.run_path(str(V2 / "tools/orkestr-alerts-drain"))
        drain = namespace["drain"]
        with patch.dict(drain.__globals__, {"push": push} if push else {}), redirect_stderr(StringIO()) as log:
            drain()
        return log.getvalue()

    def core(self, answers):
        """A Core that answers in turn with (status, body); None: a correct receipt."""
        received = []

        class Core(BaseHTTPRequestHandler):
            def do_POST(self):
                events = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                status, body = answers.pop(0) or (200, json.dumps({"accepted": len(events), "duplicates": 0}))
                received.append([row["severity"] for row in events])
                self.send_response(status)
                self.end_headers()
                self.wfile.write(body.encode())

            def log_message(self, *_):
                pass

        server = HTTPServer(("127.0.0.1", 0), Core)
        worker = Thread(target=server.serve_forever)
        worker.start()

        def stop():
            server.shutdown()
            worker.join()
            server.server_close()

        self.addCleanup(stop)
        started = patch.object(client, "_authority", return_value=authority(server.socket))
        started.start()
        self.addCleanup(started.stop)
        return received

    def test_only_a_matching_receipt_removes_a_hand_off(self):
        good = '{"accepted":1,"duplicates":0}'
        waits = [(200, ""), (204, ""), (200, "{}"), (200, '{"accepted":0,"duplicates":0}'), (200, '{"accepted":true,"duplicates":0}'),
                 (401, "{}"), (403, "{}"), (404, "{}"), (429, "{}"), (503, "{}"), (302, "")]
        received = self.core(waits + [(200, good)])
        with self.spool() as spool:
            notify.put([item(severity="crit")])
            for _ in range(len(waits)):
                self.assertIn("keep waiting", self.drain())
                self.assertEqual(len(list(spool.iterdir())), 1)
            self.assertEqual(self.drain(), "")
            self.assertEqual(list(spool.iterdir()), [])
        self.assertEqual(received, [["crit"]] * (len(waits) + 1))

    def test_a_dead_core_is_asked_once_a_pass_and_nothing_expires(self):
        with self.spool() as spool, socket.socket() as dead:
            dead.bind(("127.0.0.1", 0))
            for name in ("a", "b"):
                notify.put([item(key=f"example:{name}")])
            for path in spool.iterdir():
                os.utime(path, (1, 1))
            with patch.object(client, "_authority", return_value=authority(dead)) as asked:
                self.assertEqual(self.drain(), "orkestr-alerts-drain: Core request failed. 2 hand-off(s) keep waiting\n")
            self.assertEqual(asked.call_count, 1)
            self.assertEqual(len(list(spool.iterdir())), 2)

    def test_refused_or_unreadable_content_is_kept_aside_and_does_not_block_others(self):
        with self.spool() as spool:
            (spool / "broken.json").write_text("invalid")
            os.utime(spool / "broken.json", (1, 1))
            notify.put([item(key="example:refused")])
            notify.put([item(key="example:good")])
            sent = []

            def push(events):
                sent.append(events[0]["name"])
                return client.PushFailure("Core returned HTTP 422", False) if events[0]["name"] == "refused" else None

            log = self.drain(push)
            self.assertEqual(log.count("ALERT"), 2)
            self.assertEqual(sorted(sent), ["good", "refused"])
            self.assertEqual(sorted(p.suffix for p in spool.iterdir()), [".rejected", ".rejected"])

    def test_a_crit_arrives_before_its_recovery_and_a_running_send_loses_nothing(self):
        severities = lambda *values: [{"severity": v} for v in values]
        for given, kept in {
            ("warn", "ok"): ("ok",), ("warn", "ok", "warn"): ("ok", "warn"), ("crit", "ok"): ("crit", "ok"),
            ("crit", "warn", "ok", "warn", "warn"): ("crit", "ok", "warn"), ("ok", "crit", "crit"): ("crit",),
            ("crit", "ok", "crit"): ("crit",), ("crit", "warn"): ("crit", "warn"),
        }.items():
            self.assertEqual(notify.compress(severities(*given)), severities(*kept), given)
        with self.spool() as spool:
            sent = []
            later = [item(at=AT + 3, severity="ok")]

            def push(events):
                sent.append([row["severity"] for row in events])
                if later:
                    notify.put([later.pop()])

            notify.put([item(at=AT, severity="crit")])
            notify.put([item(at=AT + 1), item(at=AT + 2)])
            self.drain(push)
            self.assertEqual(len(list(spool.iterdir())), 1)
            self.drain(push)
            self.assertEqual(sent, [["crit", "warn"], ["ok"]])
            self.assertEqual(list(spool.iterdir()), [])
            self.assertEqual([p.name for p in spool.parent.iterdir() if p != spool], ["spool.lock"])

    def test_the_spool_has_one_fixed_limit_with_room_for_crits(self):
        with self.spool() as spool, patch.multiple(notify, SPOOL_MAX=3, CRIT_RESERVE=1):
            for n in range(3):
                notify.put([item(key=f"example:{n}")])
            with self.assertRaises(notify.SpoolFull):
                notify.put([item(key="example:4")])
            notify.put([item(key="example:0", at=AT + 1)])
            notify.put([item(key="example:5", severity="crit")])
            with self.assertRaises(notify.SpoolFull):
                notify.put([item(key="example:6", severity="crit")])
            self.assertEqual(len(list(spool.iterdir())), 4)

    def test_the_real_configuration_and_runtime_build_a_pinned_connection(self):
        with tempfile.TemporaryDirectory() as temp:
            base = Path(temp)
            pins = {}
            for name in client.service_client.RUNTIME_FILES:
                data = (V2 / "compat/v1_runtime" / name).read_bytes()
                (base / name).write_bytes(data)
                pins[name] = sha256(data).hexdigest()
            credential, config = base / "credential.json", base / "client.json"
            credential.write_text(json.dumps({"service_token": "a" * 64}))
            value = {
                "runtime_directory": str(base), "runtime_files": pins, "credentials_path": str(credential),
                "origin": "https://core.example.test", "loopback_url": "http://127.0.0.1:9",
                "expected_owner": "10000000-0000-4000-8000-000000000001", "expected_source": "c" * 40,
                "peer_descriptor_path": "/run/synthetic/service-peer.json",
            }
            config.write_text(json.dumps(value))
            credential.chmod(0o600)
            config.chmod(0o600)
            with patch.multiple(client, CONFIG=str(config), CREDENTIAL=str(credential)), \
                    patch.object(client, "os", SimpleNamespace(geteuid=lambda: 0)), \
                    patch.object(client.service_client, "protected", side_effect=lambda path, mode=None: Path(path)):
                connect, session, token = client._authority()
                self.assertEqual((session.host, session.port, session.authority, token),
                                 ("127.0.0.1", 9, "core.example.test", "a" * 64))
                # The same call as a real delivery, against an endpoint that is not there.
                failure = client.push([notify.event(item())])
                self.assertTrue(failure.retryable)
                bound = inspect.signature(connect).bind(
                    session.host, session.port, descriptor_path=session.peer_descriptor_path, owner=session.owner,
                    source=session.source, timeout=client.TIMEOUT, deadline=1.0)
                self.assertTrue(bound)
                config.write_text(json.dumps({**value, "cache_path": "/run/x"}))
                with self.assertRaisesRegex(Exception, "service_config_shape_refused"):
                    client._authority()

    def test_import_reads_active_episode_and_preserves_a_stable_event_id(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            key = "example:prod:capacity"
            rows = {key: {"active": True, "severity": "warn", "title": "Capacity", "updated_at": AT},
                    "clear": {"active": False, "severity": "warn"},
                    "notice": {"active": True, "severity": "info"}}
            (path / "state.json").write_text(json.dumps(rows))
            (path / "log.jsonl").write_text("\n".join(json.dumps({
                "key": key, "event": "queued", "severity": severity, "at": at,
                "title": "Capacity", "route": "immediate",
            }) for severity, at in [
                ("warn", "2025-12-30T12:00:00+00:00"), ("ok", "2025-12-30T15:00:00+00:00"),
                ("warn", "2025-12-31T12:00:00+00:00"), ("warn", "2026-01-01T00:00:00+00:00"),
            ]))
            with patch.object(notify, "read_rules", return_value=PROD_RULES):
                first, = importer.read_events(path, rules_source="example")
                again, = importer.read_events(path, rules_source="example")
            self.assertEqual(first, again)
            self.assertEqual(first["first_seen"], 1_767_182_400_000)
            self.assertEqual(first["occurred_at"], 1_767_225_600_125)
            self.assertEqual(first["event_id"], notify.event(item(), PROD_RULES, "example")["event_id"])
            self.assertTrue(first["action_item"])
