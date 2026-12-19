"""Synthetic Core wire fixtures and optional differential checks against pinned Host source."""
import ast
from contextlib import redirect_stdout
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from io import BytesIO, StringIO
import itertools
import json
import os
from pathlib import Path
import re
from socketserver import UnixStreamServer
import stat
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[1]
HOST = os.environ.get("ORKESTR_PARITY_HOST_CHECKOUT")
CHAT = "00000000-0000-4000-8000-000000000001"
OTHER = "00000000-0000-4000-8000-000000000002"
NOW = 1_800_000_000_000
CHAT_HEALTH = "ops/chat-session-health/orkestr-chat-session-health"
DEADLINE = "ops/deadline-continuation/usr/local/sbin/orkestr-v2-deadline-continue"
DELIVERY = "ops/delivery-slo/coordinator_receipts.py"
WINDOW = "ops/window-queue-watch/usr/local/libexec/orkestr-v2-window-queue-watch.d/src/window_queue_watch.py"
OWNER = "ops/owner-alerts-20261110/usr/local/bin/orkestr-notify"
FACTS = "ops/orkestr-facts/usr/local/sbin/orkestr-facts"
ENTRIES = {
    "platform.chat-session-health": "watch", "platform.chat-fresh-session": "watch",
    "platform.deadline-continuation": "watch", "platform.delivery-slo": "watch",
    "platform.latency-report": "watch", "platform.window-queue-watch": "watch",
    "platform.owner-notify": "preview-class", "orkestr.chat-file": "check-file",
    "orkestr.coordinator-tools": "inspect", "orkestr.local-files": "plan",
    "orkestr.model-switch": "inspect", "orkestr.facts": "chat-label",
}


def load(package, entry=None):
    entry = entry or ENTRIES[package]
    path = ROOT / package / "bin" / entry
    loader = SourceFileLoader(package.replace(".", "_") + "_" + entry, str(path))
    module = module_from_spec(spec_from_loader(loader.name, loader))
    # Clear the sibling-module alias because all readers are independent packages.
    original = sys.modules.pop("core_read", None)
    old_path = sys.path[:]
    try:
        loader.exec_module(module)
        return module
    finally:
        sys.modules.pop("core_read", None)
        if original is not None:
            sys.modules["core_read"] = original
        sys.path[:] = old_path


def projected(fixtures):
    def pages(route, **filters):
        rows = fixtures[route]
        if "state" in filters and route in ("bindings", "window-queue"):
            rows = [row for row in rows if row["state"] == filters["state"]]
        if "author" in filters:
            rows = [row for row in rows if row["author"] == filters["author"]]
        if "since_ms" in filters and route in ("posts", "deadline-cuts"):
            field = "created_ms" if route == "posts" else "cut_at_ms"
            rows = [row for row in rows if row[field] >= filters["since_ms"]]
        return iter(rows)
    return pages


def host_defs(path, names, **scope):
    def match(node, name):
        return ((isinstance(node, (ast.FunctionDef, ast.ClassDef)) and node.name == name)
                or (isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name)
                    and node.targets[0].id == name))

    source = ast.parse((Path(HOST) / path).read_bytes(), filename=path)
    selected = [node for node in source.body if any(match(node, name) for name in names)]
    if "Fresh.quiet" in names:
        fresh = next(node for node in source.body if match(node, "Fresh"))
        selected.append(next(node for node in fresh.body if match(node, "quiet")))
    exec(compile(ast.Module(body=selected, type_ignores=[]), path, "exec"), scope)
    return scope


class Rewrites(unittest.TestCase):
    def test_gateway_observation_schemas_are_supported(self):
        provider = str(ROOT.parent / "provider-broker")
        with patch.object(sys, "path", [provider, *sys.path]):
            from codex_service.capability_gateway import check_schema, validate_arguments

        examples = {
            "orkestr.app-links/install": {},
            "orkestr.chat-file/check-file": {"file": "report.pdf"},
            "orkestr.coordinator-tools/inspect": {"mode": "execution", "selectors": [CHAT], "run_id": OTHER},
            "orkestr.coordinator-tools/read-result": {"conversation": CHAT, "payload": OTHER},
            "orkestr.facts/chat-label": {"conversation": CHAT},
            "orkestr.local-files/plan": {"conversation": CHAT, "dry_run": True},
            "orkestr.model-switch/inspect": {"conversation": CHAT},
            "platform.alert-class-report/report": {"since_days": 1},
            "platform.owner-notify/deliver-batch": {"event_id": "fixture:batch", "text": "Batch text"},
            "platform.owner-notify/deliver-immediate": {"event_id": "fixture:open", "title": "Notice", "severity": "info"},
            "platform.owner-notify/preview-class": {"key": "fixture", "title": "Alert", "severity": "warn"},
        }
        for operation, arguments in examples.items():
            with self.subTest(operation=operation):
                package, name = operation.split("/")
                schema = json.loads((ROOT / package / "schemas" / f"{name}.json").read_bytes())
                check_schema(schema)
                validate_arguments(schema, arguments)

    def test_owner_notify_requests_a_typed_core_effect(self):
        tool = ROOT / "platform.owner-notify/bin/deliver-immediate"
        notice = {"event_id": "fixture:open", "title": "Sample queue", "severity": "warn"}
        run = subprocess.run([sys.executable, "-I", "-S", "-B", str(tool)],
                             input=json.dumps(notice), text=True, capture_output=True, check=True)
        self.assertEqual(json.loads(run.stdout), {"operator_alerts": [notice]})

    def test_owner_ingress_preserves_authorized_monitor_routes(self):
        ingress = load("platform.owner-notify", "notice-ingress")
        episode = load("platform.chat-session-health", "session_notice.py")
        scheduled = load("platform.latency-report", "report_notice.py")
        digest_args = ["orkestr-notify", "--key", "chat-session-health:fixture:size", "--severity", "info",
                       "--route", "digest", "--title", "Fixture", "--summary", "Size", "--impact", "Lag",
                       "--action", "Review", "--evidence", "/fixture/session.jsonl"]
        report_args = ["orkestr-notify", "--key", "latency-report-daily", "--severity", "info",
                       "--title", "Daily latency", "--summary", "Summary", "--body", "# Report\n" + "x" * 9000,
                       "--report", "--route", "immediate", "--evidence", "/fixture/latency.md"]
        for kind, packet, prefix, route in (
            ("digest-episode", episode.owner_notice(digest_args), "chat-session-health:", "digest"),
            ("scheduled-report", scheduled.report_notice(report_args), "latency-report-daily", "immediate"),
        ):
            producer = {"unit": "fixture.service", "notice_kind": kind, "severities": ["info"],
                        "key_prefixes": [prefix]}
            wire = json.dumps(packet).encode()
            fields = ingress.notice(wire, producer)
            self.assertEqual(fields.route, route)
            self.assertEqual(fields.evidence, packet["evidence"])
            self.assertEqual(fields.body, packet["body"])
            with self.assertRaises(ValueError):
                ingress.notice(wire, dict(producer, notice_kind="notice"))

    def test_owner_notify_keeps_batch_bytes_and_refuses_oversize_output(self):
        tool = ROOT / "platform.owner-notify/bin/deliver-batch"
        batch = {"event_id": "fixture:batch", "text": "🔔 2 alerts\n\n#C-0001 First\n\n#C-0002 Second"}
        command = [sys.executable, "-I", "-S", "-B", str(tool)]
        result = subprocess.run(command, input=json.dumps(batch).encode(), capture_output=True, check=True)
        self.assertEqual(json.loads(result.stdout), {"operator_alerts": [batch]})
        too_large = {**batch, "text": "🔔" * 1500}
        result = subprocess.run(command, input=json.dumps(too_large).encode(), capture_output=True)
        self.assertEqual((result.returncode, result.stdout), (1, b""))

    def test_broker_scripts_use_attested_stdin_and_mounts(self):
        cases = (
            ("orkestr.chat-file", "check-file", {"file": "report.pdf"}, "check_file", ("/areas/workspace", "report.pdf")),
            ("orkestr.coordinator-tools", "inspect", {"mode": "timer", "selectors": [OTHER]}, "inspect", ()),
            ("orkestr.coordinator-tools", "read-result", {"conversation": CHAT, "payload": OTHER}, "read_result", ()),
            ("orkestr.facts", "chat-label", {"conversation": CHAT}, "label", ()),
            ("orkestr.model-switch", "inspect", {"conversation": CHAT}, "inspect", ()),
            ("orkestr.app-links", "install", {}, "install",
             (Path("/areas/app-links-source/app-links.json"), Path("/areas/app-links"))),
        )
        for package, operation, arguments, function, positional in cases:
            with self.subTest(package=package, operation=operation):
                tool = load(package, operation)
                with patch.dict(os.environ, {"ORKESTR_CAPABILITY_INVOCATION": OTHER}, clear=True), \
                        patch.object(sys, "stdin", BytesIO(json.dumps(arguments).encode())), \
                        patch.object(tool, function, return_value={"status": "fixture"}) as execute, \
                        redirect_stdout(StringIO()):
                    self.assertEqual(tool.main(), 0)
                execute.assert_called_once_with(*positional, **({} if positional else arguments))

    def test_grant_plan_rejects_foreign_chat_and_conflicting_actions_before_effects(self):
        tool = load("orkestr.local-files")
        env = {"ORKESTR_CAPABILITY_INVOCATION": OTHER, "ORKESTR_CAPABILITY_CONVERSATION": CHAT,
               "CREDENTIALS_DIRECTORY": "/fixture/private"}
        with patch.dict(os.environ, env, clear=True), patch.object(tool, "observe") as observe:
            for arguments in ({"conversation": OTHER, "dry_run": True},
                              {"conversation": CHAT, "dry_run": True, "rotate": True, "revoke": True}):
                with self.subTest(arguments=arguments), patch.object(sys, "stdin", BytesIO(json.dumps(arguments).encode())), \
                        patch.object(sys, "stderr", StringIO()):
                    self.assertEqual(tool.main(), 1)
            observe.assert_not_called()

    def test_chat_health_report_shape_and_truncation(self):
        tool = load("platform.chat-session-health")
        fixtures = {
            "conversations": [{"conversation_id": CHAT, "name": "  A   chat "},
                              {"conversation_id": OTHER, "name": "Retired chat"}],
            "bindings": [{"conversation_id": CHAT, "state": "ready"}, {"conversation_id": OTHER, "state": "retired"}],
            "session-health-streaks": [{"conversation_id": CHAT, "streak_truncated": True, "failure_streak": 3,
                            "last_success_run_id": "success", "latest_failure": {"event_id": "failure"}}],
        }
        with patch.object(tool, "pages", projected(fixtures)):
            result = tool.observe()
        self.assertEqual(result, {"rows": [{"name": "A chat", "largest_session_bytes": None, "failed_run_streak": 3}],
                                  "session_sizes_available": False, "truncated_streaks": 1,
                                  "failure_evidence": [{"conversation_id": CHAT, "last_success_run_id": "success",
                                                        "latest_failure": {"event_id": "failure"},
                                                        "streak_truncated": True}]})
        if HOST:
            legacy = host_defs(CHAT_HEALTH, {"report"}, json=json)
            output = StringIO()
            with redirect_stdout(output):
                legacy["report"]({CHAT: {"name": "A chat", "largest": None, "streak": 3}}, True)
            self.assertEqual(result["rows"], json.loads(output.getvalue()))

    def test_chat_health_reads_only_derived_bound_session_metadata(self):
        tool = load("platform.chat-session-health")
        fixtures = {
            "conversations": [{"conversation_id": CHAT, "name": "Fixture chat"}],
            "bindings": [
                {"conversation_id": CHAT, "state": "ready", "provider_kind": "codex", "native_session_id": CHAT},
                {"conversation_id": CHAT, "state": "ready", "provider_kind": "claude", "native_session_id": OTHER},
                {"conversation_id": CHAT, "state": "retired", "provider_kind": "claude", "native_session_id": "retired"},
            ],
            "session-health-streaks": [{"conversation_id": CHAT, "streak_truncated": False, "failure_streak": 0,
                            "last_success_run_id": None, "latest_failure": None}],
        }
        with TemporaryDirectory() as work, patch.object(tool, "pages", projected(fixtures)):
            root = Path(work)
            codex = root / "codex/2026/12/18"
            codex.mkdir(parents=True)
            (codex / f"rollout-fixture-{CHAT}.jsonl").write_bytes(b"abc")
            claude = root / "claude/fixture-project"
            claude.mkdir(parents=True)
            (claude / f"{OTHER}.jsonl").write_bytes(b"abcde")
            (claude / "retired.jsonl").write_bytes(b"x" * 10)
            publisher = load("platform.chat-session-health", "session-metadata")
            metadata = root / "sessions.json"
            publisher.publish(metadata, root / "codex", root / "claude")
            self.assertNotIn(b"abcde", metadata.read_bytes())
            result = tool.observe(metadata)
            self.assertTrue(result["session_sizes_available"])
            self.assertEqual(result["rows"][0]["largest_session_bytes"], 5)
            if HOST:
                oracle = host_defs(CHAT_HEALTH, {"find_sessions", "session_id_from_path", "stat_size", "walk_error"},
                                   os=os, Path=Path, stat=stat, re=re)
                legacy = {CHAT: {"bindings": [("codex", CHAT), ("claude", OTHER)]}}
                oracle["find_sessions"](legacy, {}, {provider: root / provider for provider in tool.PROVIDERS})
                self.assertEqual(result["rows"][0]["largest_session_bytes"], legacy[CHAT]["largest"][0])
            (claude / f"{OTHER}.jsonl").unlink()
            (claude / f"{OTHER}.jsonl").symlink_to(claude / "retired.jsonl")
            publisher.publish(metadata, root / "codex", root / "claude")
            result = tool.observe(metadata)
            self.assertFalse(result["session_sizes_available"])
            self.assertEqual(result["rows"][0]["largest_session_bytes"], 3)

    def test_chat_health_uses_stable_episode_after_router_refusal(self):
        tool = load("platform.chat-session-health")
        fixtures = {
            "conversations": [{"conversation_id": CHAT, "name": "Fixture chat"}],
            "bindings": [{"conversation_id": CHAT, "state": "ready"}],
            "session-health-streaks": [{"conversation_id": CHAT, "streak_truncated": False,
                                       "failure_streak": 3, "last_success_run_id": None,
                                       "latest_failure": {"event_id": OTHER,
                                                          "occurred_at": "2026-12-18T21:00:00Z"}}],
        }
        with TemporaryDirectory() as work, patch.object(tool, "pages", projected(fixtures)):
            root = Path(work)
            metadata = root / "sessions.json"
            metadata.write_text('{"version":1,"sessions":[]}')
            state_path = root / "state.json"
            outcomes = []

            def refuse(args, **_):
                outcomes.append(args.copy())
                raise OSError("fixture refusal")

            def accept(args, **_):
                outcomes.append(args.copy())

            self.assertEqual(tool.reconcile(state_path, metadata, refuse), 1)
            episode_id = CHAT + ":failstreak"
            self.assertFalse(tool.load_state(state_path)["episodes"][episode_id]["notified"])
            self.assertEqual(tool.reconcile(state_path, metadata, accept), 0)
            self.assertTrue(tool.load_state(state_path)["episodes"][episode_id]["notified"])
            self.assertEqual(tool.reconcile(state_path, metadata, accept), 0)
            self.assertEqual(len(outcomes), 2)
            self.assertEqual(outcomes[0], outcomes[1])

    def test_fresh_quiet_precedence_and_exact_bounds(self):
        tool = load("platform.chat-fresh-session")
        base = {"binding_state": "ready", "window": None, "inbox_pending": 0, "last_input_ms": NOW - 1_200_000,
                "timers": [{"next_due_ms": None, "namespace": "synthetic"}]}
        cases = [
            ({}, (True, "")),
            ({"window": {"state": "active"}, "binding_state": "busy"}, (False, "deep session busy")),
            ({"window": {"state": "active"}}, (False, "window active")),
            ({"inbox_pending": 2, "last_input_ms": NOW}, (False, "2 queued input(s)")),
            ({"last_input_ms": NOW - 1_199_999}, (False, "input accepted within 20 min")),
            ({"timers": [{"next_due_ms": NOW + 1_200_000, "namespace": "synthetic"}]},
             (False, "timer syntheti due within 20 min")),
        ]
        if HOST:
            from datetime import timedelta
            quiet = host_defs(CHAT_HEALTH, {"Fresh.quiet"}, timedelta=timedelta, parse_iso=datetime.fromisoformat)["quiet"]
            actor = SimpleNamespace(config={"quiet_minutes": 20}, now=lambda: datetime.fromtimestamp(NOW / 1000, timezone.utc))
        for overrides, expected in cases:
            with self.subTest(expected=expected):
                chat = base | overrides
                result = tool.quiet(chat, NOW, 20)
                self.assertEqual(result, expected)
                if HOST:
                    chat["last_input_at"] = datetime.fromtimestamp(chat["last_input_ms"] / 1000, timezone.utc).isoformat()
                    self.assertEqual(result, quiet(actor, chat))

    def test_fresh_core_snapshot_prefers_ready_deep_binding(self):
        tool = load("platform.chat-fresh-session")
        binding = {"conversation_id": CHAT, "role": "deep", "provider_kind": "codex",
                   "state": "ready", "native_session_id": "synthetic"}
        fixtures = {
            "conversations": [{"conversation_id": CHAT, "settings": {"provider": "codex"}}],
            "bindings": [binding, {**binding, "state": "busy"}, {**binding, "role": "worker", "state": "busy"}],
            "windows": [],
            "activity": [{"conversation_id": CHAT, "pending_inbox": 0, "fresh_session_input": {
                "last_accepted_at_ms": None, "history_truncated": False}}],
            "run-health": [{"conversation_id": CHAT, "runs_since": 1, "history_truncated": False}],
            "timers": [{"conversation_id": OTHER, "next_due_ms": NOW, "namespace": "different-chat"}],
        }
        with patch.object(tool, "pages", projected(fixtures)):
            self.assertEqual(tool.observe(NOW)["rows"], [
                {"conversation_id": CHAT, "quiet": True, "quiet_reason": "",
                 "runs_recent": 1, "history_truncated": False}])
            fixtures["activity"][0]["fresh_session_input"]["history_truncated"] = True
            self.assertEqual(tool.observe(NOW)["rows"][0]["quiet_reason"], "recent input history is incomplete")

    def test_deadline_cut_lookback_and_window_targets(self):
        tool = load("platform.deadline-continuation")
        cut = {"run_id": "synthetic-run", "conversation_id": CHAT, "cut_at_ms": NOW,
               "input_accepted_at_ms": NOW - 1000,
               "undelivered_results": [{"request_key": "automatic-host-result-fixture"}],
               "result_evidence": {"truncated": True, "items": [{"disposition": "held_by_cut"}]}}
        active = {"conversation_id": CHAT, "window_id": "synthetic-window", "generation": 2, "state": "active"}
        fixtures = {"deadline-cuts": [cut, {**cut, "cut_at_ms": NOW - tool.LOOKBACK_MS - 1}], "windows": [active]}
        with patch.object(tool, "pages", projected(fixtures)):
            observed, = tool.observe(NOW)["cuts"]
        self.assertEqual(observed["client_message_id"], "deadline-continuation-synthetic-run")
        self.assertEqual(observed["projected_undelivered_results"], 1)
        self.assertEqual(observed["result_dispositions"], {"held_by_cut": 1})
        self.assertTrue(observed["result_evidence_truncated"])
        self.assertEqual(observed["window_target"], {"expected_generation": 2, "window_id": "synthetic-window",
                                                      "predecessor_window_id": None})
        if HOST:
            oracle = host_defs(DEADLINE, {"window_request"})["window_request"]
            for window in (None, active, {**active, "state": "closed"}):
                planned = tool.window_target(window)
                legacy = oracle({"run": "synthetic-run", "message_id": "message", "event_id": "event",
                                 "client_message_id": observed["client_message_id"]}, window)
                self.assertEqual(planned, {key: legacy[key] for key in planned})
        self.assertIsNone(tool.window_target({**active, "state": "opening"}))

    def test_delivery_slo_preserves_anchors_and_never_reports_slo(self):
        tool = load("platform.delivery-slo")
        post = {"conversation_id": CHAT, "post_id": "synthetic-post", "author": "coordinator",
                "created_ms": NOW, "delivered_ms": None, "after_sequence": 7,
                "inbox_parent": {"status": "sequence_anchor", "message_id": "prior-fixture-input"}}
        fixtures = {"activity": [{"conversation_id": CHAT, "pending_inbox": 2}],
                    "window-queue": [{"conversation_id": CHAT, "state": "queued"},
                                     {"conversation_id": CHAT, "state": "withdrawn"}],
                    "posts": [post, {**post, "author": "operator", "post_id": "alert"}]}
        with patch.object(tool, "pages", projected(fixtures)):
            value = tool.observe(NOW)
        self.assertFalse(value["delivery_slo_available"])
        row, = value["rows"]
        item, = row["posts"]
        self.assertEqual((row["pending_inbox"], row["queued_windows"], item["after_sequence"]), (2, 1, 7))
        self.assertIsNone(item["delivered_ms"])
        self.assertEqual(item["inbox_parent"], post["inbox_parent"])
        if HOST:
            oracle = host_defs(DELIVERY, {"coordinator_posts"}, re=re)["coordinator_posts"]

            def execute(query, parameters):
                if query.startswith("SELECT id,after_sequence"):
                    return [{"id": post["post_id"], "after_sequence": post["after_sequence"], "request_key": "fixture"}]
                self.assertEqual(parameters, (CHAT, item["after_sequence"]))
                return SimpleNamespace(fetchone=lambda: {"message_id": "prior-fixture-input"})

            self.assertEqual(oracle(SimpleNamespace(execute=execute), CHAT),
                             {"prior-fixture-input": {item["post_id"]}})

    def test_latency_coordinator_time_fallback_and_sort(self):
        tool = load("platform.latency-report")
        one = {"conversation_id": CHAT, "author": "coordinator", "created_ms": NOW, "delivered_ms": NOW + 2_000}
        rows = [one, {**one, "created_ms": NOW + 1_000, "delivered_ms": None}]
        expected = [NOW / 1000 + 1, NOW / 1000 + 2]
        self.assertEqual(tool.answer_times(rows), {CHAT: expected})
        with self.assertRaises(tool.ReadRefused):
            tool.answer_times([{**one, "author": "operator"}])
        if HOST:
            oracle = host_defs(DELIVERY, {"coordinator_post_times"})["coordinator_post_times"]
            self.assertEqual(expected, oracle(SimpleNamespace(execute=lambda *_: rows), CHAT))
        post = {**one, "post_id": "post", "inbox_parent": {"status": "sequence_anchor", "message_id": "inbox"}}
        explicit = {**post, "post_id": "explicit", "inbox_parent": {"status": "explicit_unverified"}}
        with patch.object(tool, "pages", projected({"conversations": [], "posts": [post, explicit]})):
            self.assertEqual(tool.observe(NOW)["rows"][0]["coordinator_sequence_anchors"], [
                {"post_id": "post", "message_id": "inbox", "answer_ms": NOW + 2_000}])

    def test_queue_preserves_warning_and_ignores_queued(self):
        tool = load("platform.window-queue-watch")
        rows = [{"position": 1, "conversation_id": CHAT, "event_id": "one",
                 "input_kind": "host_result", "state": "withdrawn", "withdrawal": "input_unavailable",
                 "source_run": {"run_id": "source", "terminal_kind": "accepted"},
                 "stale_handback": {"verdict": "warning", "reason": "internal_evidence_unverified"}}]
        fixtures = {"window-queue": [*rows, {**rows[0], "state": "queued", "event_id": "two"}]}
        with patch.object(tool, "pages", projected(fixtures)):
            item, = tool.observe()["withdrawals"]
        self.assertEqual(item, {"kind": "withdrawn", "conversation": CHAT, "event": "one", "cause": "input_unavailable",
                                "input_kind": "host_result", "handback_verdict": "warning",
                                "handback_reason": "internal_evidence_unverified", "source_run": rows[0]["source_run"]})
        with patch.object(tool, "request", return_value={**rows[0], "event_id": CHAT}) as call:
            exact, = tool.observe(CHAT)["withdrawals"]
            self.assertEqual(exact["event"], CHAT)
            call.assert_called_once_with(f"window-queue/{CHAT}")
        if HOST:
            oracle = host_defs(WINDOW, {"input_kind", "HUMAN_AUTHORS"})["input_kind"]
            self.assertEqual(item["input_kind"], oracle("automatic-host-result-fixture", "v1_agent"))
        with self.assertRaises(tool.ReadRefused):
            tool.classify({**rows[0], "stale_handback": {"verdict": "unrecognized"}})

    def test_alert_class_preview_respects_overrides_and_urgency(self):
        tool = load("platform.owner-notify")
        classes = [{"name": "retry", "title": "Retry for input", "key": "^queue:"}]
        alert = {"severity": "warn", "title": "Retry for input", "key": "queue:fixture"}
        if HOST:
            oracle = host_defs(OWNER, {"match_class"}, re=re, load_classes=lambda: classes)["match_class"]
        for overrides, name, route in [
            ({}, "retry", "digest"), ({"key": "unmatched"}, None, None),
            ({"severity": "crit"}, None, None), ({"title": "Retry for input?"}, None, None),
            ({"report": True}, None, "immediate"), ({"route": "immediate"}, None, "immediate"),
            ({"no_class": True}, None, None),
        ]:
            with self.subTest(overrides=overrides):
                notice = alert | overrides
                result = tool.preview_class(notice, classes)
                self.assertEqual(result, {"alert_class": name, "route_override": route})
                if HOST:
                    self.assertEqual(result["alert_class"], (oracle(SimpleNamespace(**notice)) or {}).get("name"))

    def test_chat_file_local_checks_and_symlink_refusal(self):
        tool = load("orkestr.chat-file")
        with TemporaryDirectory() as work:
            folder = Path(work)
            artifact = folder / "fixture.pdf"
            data = b"synthetic file\n"
            artifact.write_bytes(data)
            result = tool.check_file(folder, artifact.name)
            self.assertEqual(result, {"ok": True, "status": "file_check_ok", "filename": artifact.name,
                                      "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(), "sent": False})
            with self.assertRaises(tool.FileRefused):
                tool.check_file(folder, "../fixture.pdf")
            with self.assertRaises(tool.FileRefused):
                tool.check_file(folder, "credentials/example.txt")
            link = folder / "link.pdf"
            link.symlink_to(artifact)
            with self.assertRaises(OSError):
                tool.check_file(folder, link.name)
            if HOST:
                oracle = host_defs("ops/chat-file/send-file", {"check_file", "SECRET", "MIME", "NAME", "MAX_BYTES"},
                                   os=os, re=re, ROOTS=[work], THREAD_ROOTS={}, ARGS={})["check_file"]
                full_path, name, _ = oracle(str(artifact))
                self.assertEqual((name, hashlib.sha256(Path(full_path).read_bytes()).hexdigest()),
                                 (result["filename"], result["sha256"]))

    def test_coordinator_timer_and_window_views(self):
        tool = load("orkestr.coordinator-tools")
        timer = {"namespace": "fixture", "controller_armed": False, "generation": 2, "next_due_ms": NOW}
        window = {"conversation_id": CHAT, "window_id": "window", "generation": 3, "state": "closed"}
        with patch.object(tool, "pages", projected({"timers": [timer], "windows": [window]})):
            self.assertEqual(tool.inspect("windows", [CHAT, OTHER])["rows"], [window, None])
            observed, = tool.inspect("enabled-timers", ["fixture"])["rows"]
        expected = {"state": "enabled", "controller_armed": False, "generation": 2, "next_due_ms": NOW}
        self.assertEqual(observed, expected)
        if HOST:
            path = Path(HOST) / "ops/coordinator-tools/v2_owner_ops.mjs"
            pick = next(line for line in path.read_text().splitlines() if line.startswith("const pick = "))
            script = pick + "\nconst d = " + json.dumps({**expected, "revision": 4, "controller_hold": None}) + ";\n"
            script += 'console.log(JSON.stringify(pick(d, ["state","controller_armed","controller_hold","revision","generation","next_due_ms"])));'
            legacy = json.loads(subprocess.check_output(["node", "--eval", script], text=True))
            self.assertEqual(observed, {key: legacy[key] for key in observed})
        with patch.object(tool, "request", return_value={"items": [], "next_after": None}) as call:
            tool.inspect("held-inputs", [CHAT], after=5, limit=4)
            call.assert_called_once_with(f"conversations/{CHAT}/held-inputs", query={"after": 5, "limit": 4})
        with self.assertRaises(ValueError):
            tool.inspect("accepted-results", [CHAT, OTHER])
        with self.assertRaises(ValueError):
            tool.inspect("accepted-results", [CHAT], limit=51)
        with patch.object(tool, "request", return_value={"items": []}) as call:
            tool.inspect("accepted-results", [CHAT], resume="opaque-fixture", limit=4)
            call.assert_called_once_with(f"conversations/{CHAT}/accepted-results",
                                         query={"resume": "opaque-fixture", "limit": 4})
        with self.assertRaises(ValueError):
            tool.inspect("accepted-results", [CHAT], after=5, resume="opaque-fixture")
        with self.assertRaises(ValueError):
            tool.inspect("held-inputs", [CHAT], resume="opaque-fixture")
        body = load("orkestr.coordinator-tools", "read-result")
        with patch.object(body, "request", return_value={"conversation_id": CHAT, "payload_id": OTHER, "text": "fixture"}):
            self.assertEqual(body.read_result(CHAT, OTHER)["text"], "fixture")
            with self.assertRaises(body.ReadRefused):
                body.read_result(OTHER, CHAT)
        incomplete = {"conversation_id": CHAT, "payload_id": OTHER, "incomplete": True}
        with patch.object(body, "request", return_value=incomplete):
            self.assertEqual(body.read_result(CHAT, OTHER), incomplete)

    def test_grant_dry_run_state_and_decision_matrix(self):
        tool = load("orkestr.local-files")
        if HOST:
            oracle = host_defs("ops/local-files/local_files_grant.py", {"plan"})["plan"]
        for issued, current, action in itertools.product((False, True), (False, True), ("keep", "rotate", "revoke")):
            flags = {"rotate": action == "rotate", "revoke": action == "revoke"}
            with self.subTest(issued=issued, current=current, action=action):
                result = tool.plan(issued, current, **flags)
                expected = ("revoke" if issued else "unchanged") if flags["revoke"] else (
                    "issue" if not issued else "rotate" if flags["rotate"] or not current else "unchanged")
                self.assertEqual(result, expected)
                if HOST:
                    self.assertEqual(result, oracle(issued, current, **flags))
        with TemporaryDirectory() as work:
            path = Path(work, "fixture-grant")
            grant = b"f" * 64
            path.write_bytes(grant)
            path.chmod(0o600)
            digest = hashlib.sha256(b"orkestr-v2-local-files-grant:" + grant).hexdigest()
            with patch.object(tool, "request", return_value={"matches": True, "issued": True, "generation": 8}) as request:
                current = tool.observe(CHAT, "local-files", path)
                request.assert_called_once_with(f"conversations/{CHAT}/grant-check",
                                                grant_check={"kind": "local-files", "file_sha256": digest})
            self.assertEqual(current, {"conversation_id": CHAT, "kind": "local-files", "action": "unchanged",
                                       "file": "current", "generation": 8, "dry_run": True})
            path.chmod(0o644)
            with patch.object(tool, "request", return_value={"matches": False, "issued": True, "generation": 8}):
                self.assertEqual(tool.observe(CHAT, "local-files", path)["file"], "invalid")
            path.unlink()
            with patch.object(tool, "request", return_value={"matches": False, "issued": False, "generation": 0}):
                self.assertEqual(tool.observe(CHAT, "local-files", path)["action"], "issue")

    def test_model_settings_and_chat_label(self):
        model = load("orkestr.model-switch")
        facts = load("orkestr.facts")
        settings = {"provider": "claude", "model": "fixture-model", "reasoning_effort": "high", "revision": 4,
                    "updated_at_ms": 9}
        directory = {"conversation_id": CHAT, "name": "  Sample  chat  ", "settings": settings}
        handoff = {"conversation_id": CHAT, "window": None, "continuity_ready": False}
        with patch.object(model, "request", side_effect=[directory, handoff]), patch.object(model, "pages", projected({
            f"conversations/{CHAT}/provider-policy": ["fixture-rule"]})):
            observed = model.inspect(CHAT)
        expected = {"provider": "claude", "model": "fixture-model", "effort": "high", "revision": 4}
        self.assertEqual({key: observed[key] for key in expected}, expected)
        self.assertEqual(observed["provider_policy_rule_ids"], ["fixture-rule"])
        self.assertEqual(observed["handoff"], handoff)
        if HOST:
            def execute(query):
                if "conversation_directory" in query:
                    return [(CHAT, directory["name"])]
                if "conversation_fast_settings" in query:
                    return []
                return [(CHAT, settings["provider"], settings["model"], settings["reasoning_effort"], settings["revision"], 9)]

            oracle = host_defs("ops/model-switch/orkestr-model-switch", {"inventory"},
                               load_bindings=lambda _: {}, core=lambda _: SimpleNamespace(execute=execute, close=lambda: None))
            row, = oracle["inventory"](None)
            self.assertEqual({key: observed[key] for key in expected}, {key: row[key] for key in expected})

        names = [("  Sample  chat  ", "Sample chat"), ("", "chat " + CHAT[:8]),
                 ("Sample `note` /var/tmp/fixture", "Sample 'note' [path]"),
                 ("Sample https://example.test/fixture", "Sample [link]")]
        if HOST:
            definitions = {"chat_name", "clean", "_LINK", "_LONG", "_PATH", "find_secrets",
                           "SECRET_RES", "CARD_RE", "CARD_CONTEXT", "luhn_ok"}
        for label, expected_label in names:
            with patch.object(facts, "request", return_value={**directory, "name": label}):
                self.assertEqual(facts.label(CHAT), expected_label)
            if HOST:
                store = SimpleNamespace(execute=lambda *_: SimpleNamespace(fetchone=lambda: (label,)),
                                        close=lambda: None)
                oracle = host_defs(FACTS, definitions, re=re, sqlite3=SimpleNamespace(connect=lambda *_a, **_kw: store))
                self.assertEqual(oracle["chat_name"](SimpleNamespace(core_db="synthetic"), CHAT), expected_label)
        with patch.object(facts, "request", return_value={**directory, "conversation_id": OTHER}):
            with self.assertRaises(facts.ReadRefused):
                facts.label(CHAT)

    def test_all_twelve_packages_have_pinned_entries_and_valid_probes(self):
        clients = set()
        for package, operation in ENTRIES.items():
            cap = ROOT / package
            pins = json.loads((cap / "source-pins.json").read_text())
            self.assertEqual((pins["id"], pins["task"], pins["disposition"]), (package, "W1-11e", "proposed"))
            self.assertIn("lifecycle: proposed", (cap / "orkestr.yaml").read_text())
            self.assertIn("chats: []", (cap / "orkestr.yaml").read_text())
            self.assertTrue((cap / "bin" / operation).stat().st_mode & stat.S_IXUSR)
            for source in pins.get("runtime_sources", []):
                path = ROOT.parent / source["source_path"]
                self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), source["sha256"])
            for item in pins["files"]:
                if item["path"]:
                    path = cap / item["path"]
                    self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), item["payload_sha256"])
                    if path.name == "core_read.py":
                        clients.add(path.read_bytes())
                if HOST and item.get("source_path"):
                    spec = item["source_commit"] + ":" + item["source_path"]
                    content = subprocess.check_output(["git", "-C", HOST, "show", spec])
                    self.assertEqual(hashlib.sha256(content).hexdigest(), item["source_sha256"])
                    tree = subprocess.check_output(
                        ["git", "-C", HOST, "rev-parse", pins["source_commit"] + "^{tree}"], text=True).strip()
                    self.assertEqual(tree, pins["source_tree"])
            subprocess.run([sys.executable, "-I", "-S", "-B", str(cap / "bin/health")], check=True)
        self.assertEqual(len(clients), 1)

    def test_delivery_monitors_share_the_same_receipt_join(self):
        delivery = ROOT / "platform.delivery-slo/bin"
        latency = ROOT / "platform.latency-report/bin"
        for name in ("delivery_input.py", "delivery_receipts.py"):
            self.assertEqual((delivery / name).read_bytes(), (latency / name).read_bytes())


class SocketClient(unittest.TestCase):
    def test_scope_method_peer_and_cursor(self):
        client = load("orkestr.local-files", "core_read.py")
        token = "b" * 64
        calls = []

        class FakeCore(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def respond(self, value, status=200):
                self.send_response(status)
                self.end_headers()
                self.wfile.write(json.dumps(value).encode())

            def attest_request(self):
                if (self.headers.get("x-orkestr-capability-token") != token
                        or any(name in self.headers for name in ("Origin", "Cookie", "Authorization"))):
                    self.respond({}, 403)
                    return False
                return True

            def do_POST(self):
                if not self.attest_request():
                    return
                calls.append((self.command, urlsplit(self.path).path))
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if body != {"kind": "local-files", "file_sha256": "0" * 64}:
                    self.respond({}, 400)
                    return
                self.respond({"matches": False, "issued": False, "generation": 0})

            def do_GET(self):
                if not self.attest_request():
                    return
                parsed = urlsplit(self.path)
                query = parse_qs(parsed.query)
                calls.append((self.command, parsed.path))
                if parsed.path.endswith("provider-policy"):
                    if query.get("after") == ["8"]:
                        self.respond({"rule_ids": ["second"], "next_after": None})
                    else:
                        self.respond({"rule_ids": ["first"], "next_after": 8})
                else:
                    self.send_response(307)
                    self.send_header("Location", "/elsewhere")
                    self.end_headers()

        with TemporaryDirectory() as temp:
            path = Path(temp, "core.sock")
            Path(temp, "core-read").write_text(token)
            env = {"CREDENTIALS_DIRECTORY": temp, "ORKESTR_CORE_READ_SOCKET": str(path),
                   "ORKESTR_CORE_READ_UID": str(os.getuid())}
            with UnixStreamServer(str(path), FakeCore) as socket:
                thread = Thread(target=socket.serve_forever)
                thread.start()
                try:
                    with patch.dict(os.environ, env), patch.object(client, "check_socket_path"):
                        route = f"conversations/{CHAT}"
                        self.assertEqual(client.request(route + "/grant-check",
                                                        grant_check={"kind": "local-files", "file_sha256": "0" * 64}),
                                         {"matches": False, "issued": False, "generation": 0})
                        self.assertEqual(list(client.pages(route + "/provider-policy", item_key="rule_ids")),
                                         ["first", "second"])
                        with self.assertRaisesRegex(client.ReadRefused, "core_read_status"):
                            client.request(route)
                        with self.assertRaisesRegex(client.ReadRefused, "core_read_route"):
                            client.request("conversations/../records")
                        with self.assertRaisesRegex(client.ReadRefused, "core_read_route"):
                            client.request("timers", grant_check={})
                        with patch.dict(os.environ, {"ORKESTR_CORE_READ_UID": str(os.getuid() + 1)}):
                            with self.assertRaisesRegex(client.ReadRefused, "core_read_peer"):
                                client.request(route)
                finally:
                    socket.shutdown()
                    thread.join()
        self.assertEqual([method for method, _ in calls], ["POST", "GET", "GET", "GET"])
        self.assertTrue(all(path.startswith("/api/v2/capability-read/") for _, path in calls))


if __name__ == "__main__":
    unittest.main()
