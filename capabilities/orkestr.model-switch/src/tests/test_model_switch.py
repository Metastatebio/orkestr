import contextlib
from email.message import Message
import fcntl
import importlib.machinery
import importlib.util
import io
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest
from unittest.mock import patch, sentinel
from urllib.error import HTTPError
from urllib.parse import urlsplit


SCRIPT = Path(__file__).resolve().parents[1] / "orkestr-model-switch"
SPEC = importlib.util.spec_from_loader("model_switch", importlib.machinery.SourceFileLoader("model_switch", str(SCRIPT)))
switch = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(switch)

CHAT = "00000000-0000-4000-8000-000000000001"
OTHER = "00000000-0000-4000-8000-000000000002"
RULE = "test-domain-exclusion"
NOW = 1_800_000_000


class OwnerSessionTests(unittest.TestCase):
    session_path = "/api/v2/browser/session"
    settings_path = "/api/v2/conversations/%s/settings" % CHAT

    def setUp(self):
        work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.out, self.err = io.StringIO(), io.StringIO()
        self.env = switch.Env(records=work / "records", out=self.out)
        self.calls = []
        self.login_status = self.settings_status = 200
        self.logout_status = 204
        self.enterContext(contextlib.redirect_stderr(self.err))
        self.enterContext(patch.object(switch, "_owner_session", switch.OwnerSession()))
        self.read_login = self.enterContext(patch.object(switch.Path, "read_text", return_value="{}"))
        self.enterContext(patch("urllib.request.urlopen", side_effect=self.urlopen))

    def urlopen(self, request, *, timeout):
        method, path = request.get_method(), urlsplit(request.full_url).path
        self.calls.append((method, path))
        headers = Message()
        if (method, path) == ("POST", self.session_path):
            status = self.login_status
            headers["Set-Cookie"] = str(sentinel.session)
            data = {"csrf_token": str(sentinel.csrf)}
        elif (method, path) == ("GET", self.settings_path):
            self.assertEqual(request.get_header("Cookie"), str(sentinel.session))
            status, data = self.settings_status, {}
        elif (method, path) == ("DELETE", self.session_path):
            self.assertEqual(request.get_header("Cookie"), str(sentinel.session))
            self.assertEqual(request.get_header("X-orkestr-csrf"), str(sentinel.csrf))
            self.assertEqual(request.get_header("Host"), urlsplit(request.get_header("Origin")).netloc)
            self.assertIsNone(request.data)
            status, data = self.logout_status, None
        else:
            self.fail("unexpected API request %s %s" % (method, path))
        # A non-JSON logout error body must not affect status reporting.
        payload = json.dumps(data).encode() if data is not None else b""
        if method == "DELETE" and status >= 400:
            payload = b"unavailable"
        response = io.BytesIO(payload)
        if status >= 400:
            raise HTTPError(request.full_url, status, "", headers, response)
        response.status, response.headers = status, headers
        return response

    def run_status(self, handler):
        with patch.object(switch, "status", side_effect=handler):
            return switch.main(["--status"], env=self.env)

    def read_settings(self, env, _):
        env.api("GET", self.settings_path)
        env.say("done")
        return 0

    def assert_session_calls(self, reads=1):
        self.assertEqual(self.calls, [("POST", self.session_path)] +
                         [("GET", self.settings_path)] * reads + [("DELETE", self.session_path)])

    def test_one_login_and_logout_across_environments(self):
        def read_twice(env, args):
            env.api("GET", self.settings_path)
            return self.read_settings(switch.Env(out=env.out), args)

        self.assertEqual(self.run_status(read_twice), 0)
        self.assert_session_calls(reads=2)
        self.assertEqual(self.err.getvalue(), "")

    def test_logout_on_refused(self):
        self.settings_status = 403
        self.assertEqual(self.run_status(self.read_settings), 2)
        self.assert_session_calls()

    def test_logout_on_api_error(self):
        self.settings_status = 500
        self.assertEqual(self.run_status(self.read_settings), 4)
        self.assert_session_calls()

    def test_logout_on_unexpected_exception_or_interrupt(self):
        for error in (RuntimeError, KeyboardInterrupt):
            with self.subTest(error=error):
                self.calls.clear()
                with patch.object(switch, "_owner_session", switch.OwnerSession()):
                    def interrupt(env, _):
                        env.api("GET", self.settings_path)
                        raise error()

                    with self.assertRaises(error):
                        self.run_status(interrupt)
                self.assert_session_calls()

    def test_logout_failure_preserves_exit_code_and_stdout(self):
        self.logout_status = 503
        self.assertEqual(self.run_status(self.read_settings), 0)
        self.assert_session_calls()
        self.assertEqual(self.out.getvalue(), "done\n")
        self.assertEqual(self.err.getvalue(), "owner logout failed (503)\n")

    def test_failed_login_is_not_retried(self):
        self.login_status = 401

        def read_twice(env, _):
            for other_env in (env, switch.Env()):
                with self.assertRaises(switch.Refused):
                    other_env.api("GET", self.settings_path)
            return 0

        self.assertEqual(self.run_status(read_twice), 0)
        self.assertEqual(self.calls, [("POST", self.session_path)])

    def test_command_without_api_calls_does_not_log_in(self):
        self.assertEqual(switch.main(["--cancel-pending", "all", "--dry-run"], env=self.env), 0)
        self.assertEqual(self.calls, [])
        self.read_login.assert_not_called()


class ModelSwitchPolicyTests(unittest.TestCase):
    def setUp(self):
        work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.out = io.StringIO()
        self.err = io.StringIO()
        self.enterContext(contextlib.redirect_stderr(self.err))
        (work / "deploy.lock").touch()
        (work / "bindings").mkdir()
        for cid in (CHAT, OTHER):
            (work / "bindings" / (cid + ".json")).write_text(json.dumps({"conversation_id": cid, "enabled": True}))
        self.env = switch.Env(api=self.api, core_db=work / "core.sqlite3", bindings=work / "bindings",
                              records=work / "records", coordination=work / "coordination.md",
                              codex_config=work / "codex.toml", core_beta_config=work / "beta.json",
                              deploy_lock=work / "deploy.lock", out=self.out, now=lambda: NOW)
        self.env.arm = lambda: None
        self.calls = []
        self.window_state = "active"
        self.read_error = None
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.executescript("""
                CREATE TABLE conversations (id TEXT PRIMARY KEY, owner_id TEXT);
                CREATE TABLE conversation_directory (conversation_id TEXT, name TEXT);
                CREATE TABLE conversation_settings (conversation_id TEXT PRIMARY KEY, provider TEXT, model TEXT,
                    reasoning_effort TEXT, revision INTEGER, updated_at_ms INTEGER);
                CREATE TABLE conversation_fast_settings (conversation_id TEXT, model TEXT,
                    reasoning_effort TEXT, revision INTEGER, updated_at_ms INTEGER);
                CREATE TABLE conversation_provider_policy_matches (owner_id TEXT, conversation_id TEXT,
                    rule_id TEXT, policy_sha256 TEXT, source_commit TEXT, source_message_id TEXT, created_at_ms INTEGER);
                CREATE TABLE execution_windows (conversation_id TEXT);
                CREATE TABLE session_bindings (conversation_id TEXT, native_session_id TEXT);
                CREATE TABLE production_runs (id TEXT, conversation_id TEXT, role TEXT, state TEXT);
                CREATE TABLE production_run_models (run_id TEXT, model TEXT, source TEXT, observed_at_ms INTEGER);
            """)
            for cid, name in ((CHAT, "Matched chat"), (OTHER, "Other chat")):
                db.execute("INSERT INTO conversations VALUES (?, 'owner')", (cid,))
                db.execute("INSERT INTO conversation_directory VALUES (?, ?)", (cid, name))
                db.execute("INSERT INTO conversation_settings VALUES (?, 'codex', NULL, NULL, 1, 0)", (cid,))
        self.write_policy()

    def write_policy(self, excluded="claude", preferred="codex", conversations=(), threshold=1):
        self.env.core_beta_config.write_text(json.dumps({"provider_routing": {"rules": [dict(
            id=RULE, excluded=excluded, preferred=preferred, conversations=list(conversations),
            terms=[dict(text="maple", weight=1)], threshold=threshold)]}}))

    def record_match(self, cid=CHAT, rule=RULE):
        # Old evidence from a previous policy revision still binds its rule ID in Core.
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.execute("INSERT INTO conversation_provider_policy_matches VALUES ('owner', ?, ?, ?, 'unknown', 'input', 0)",
                       (cid, rule, "0" * 64))

    def set_provider(self, cid, provider):
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.execute("UPDATE conversation_settings SET provider=? WHERE conversation_id=?", (provider, cid))

    def api(self, method, path, body):
        self.calls.append((method, path))
        _, _, _, _, cid, resource = path.split("/")
        if self.read_error and method == "GET" and resource == self.read_error[0]:
            raise self.read_error[1]
        if resource == "window" and method == "GET":
            return dict(window_id="window", generation=1, state=self.window_state)
        if resource == "provider-handoffs" and method == "POST":
            return self.handoff(cid, body)
        if resource != "settings" or method not in ("GET", "PUT"):
            self.fail("unexpected API request %s %s" % (method, path))
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            if method == "PUT":
                db.execute("UPDATE conversation_settings SET provider=?, model=?, reasoning_effort=?, revision=revision+1 "
                           "WHERE conversation_id=?", (body["provider"], body["model"], body["reasoning_effort"], cid))
            values = db.execute("SELECT provider, model, reasoning_effort, revision FROM conversation_settings WHERE conversation_id=?",
                                (cid,)).fetchone()
        return dict(zip(("provider", "model", "reasoning_effort", "revision"), values), **dict.fromkeys(switch.KEEP, False))

    def handoff(self, cid, body):
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.execute("UPDATE conversation_settings SET provider=?, model=?, reasoning_effort=?, revision=revision+1 "
                       "WHERE conversation_id=?", (body["target_provider"], body["model"], body["reasoning_effort"], cid))
        return dict(to_provider=body["target_provider"], handoff_id="handoff")

    def add_history(self):
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.execute("INSERT INTO execution_windows VALUES (?)", (CHAT,))

    def run_switch(self, *args, cid=CHAT, provider="claude"):
        return switch.main(["--provider", provider, "--scope", cid, "--to", "default", *args], env=self.env)

    def queue_switch(self):
        before = dict(provider="codex", model=None, effort=None)
        after = dict(provider="claude", model=None, effort=None)
        switch.queue_pending(self.env, CHAT, "Matched chat", before, after)

    def test_refuses_matching_chat_before_any_api_call(self):
        self.record_match()
        self.assertEqual(self.run_switch("--yes"), 2)
        self.assertIn(RULE, self.err.getvalue())
        self.assertIn("Keep Codex", self.err.getvalue())
        self.assertEqual(self.calls, [])

    def test_allows_codex_target_for_claude_exclusion(self):
        self.record_match()
        self.set_provider(CHAT, "claude")
        self.assertEqual(self.run_switch("--yes", provider="codex"), 0)
        self.assertIn(("PUT", "/api/v2/conversations/%s/settings" % CHAT), self.calls)

    def test_refuses_codex_target_when_excluded(self):
        self.write_policy(excluded="codex", preferred="claude")
        self.record_match()
        self.set_provider(CHAT, "claude")
        self.assertEqual(self.run_switch("--yes", provider="codex"), 2)
        self.assertIn("Keep Claude", self.err.getvalue())
        self.assertEqual(self.calls, [])

    def test_refuses_revert_to_an_excluded_provider(self):
        self.set_provider(CHAT, "claude")
        self.assertEqual(self.run_switch("--yes", provider="codex"), 0)
        record = switch.records(self.env)[0]["record"]
        self.calls.clear()
        self.record_match()
        self.assertEqual(switch.main(["--revert", record, "--yes"], env=self.env), 2)
        self.assertIn(RULE, self.err.getvalue())
        self.assertEqual(self.calls, [])

    def test_override_requires_yes_and_warns_of_deadlock(self):
        self.record_match()
        with self.assertRaises(SystemExit) as exc:
            self.run_switch("--allow-policy-conflict")
        self.assertEqual(exc.exception.code, 2)
        self.assertEqual(self.calls, [])
        self.assertEqual(self.run_switch("--allow-policy-conflict", "--yes"), 0)
        self.assertIn("deadlock", self.out.getvalue())
        self.assertIn(RULE, self.out.getvalue())
        self.assertIn(("PUT", "/api/v2/conversations/%s/settings" % CHAT), self.calls)

    def test_allows_chat_without_matching_active_rules(self):
        self.record_match()
        self.record_match(OTHER, "retired-rule")
        self.assertEqual(self.run_switch("--yes", cid=OTHER), 0)
        self.assertIn(("PUT", "/api/v2/conversations/%s/settings" % OTHER), self.calls)

    def test_blocks_explicit_policy_scope_without_a_remembered_match(self):
        self.write_policy(conversations=("urn:uuid:" + CHAT.upper(),))
        self.assertEqual(self.run_switch("--yes", "--dry-run"), 2)
        self.assertIn(RULE, self.err.getvalue())
        self.assertEqual(self.calls, [])

    def test_pending_switch_is_read_only_in_status_and_blocked_on_retry(self):
        self.queue_switch()
        self.record_match()
        path, entry = switch.pending_list(self.env)[0]
        del entry["policy_approval"]  # Queue record from before the guard.
        path.write_text(json.dumps(entry))
        self.assertEqual(switch.main(["--status", "--json"], env=self.env), 0)
        status = json.loads(self.out.getvalue())
        pending = status["chats"][0]["pending_provider_switch"]
        self.assertTrue(pending["policy_conflict"])
        self.assertIn(RULE, pending["policy_detail"])
        self.assertEqual(pending, status["pending_provider_switches"][0])
        self.assertIsNone(status["chats"][1]["pending_provider_switch"])
        self.assertEqual(json.loads(path.read_text()), entry)
        self.assertEqual(self.calls, [])
        # The queued switch reaches a new work window after the policy match was recorded.
        with patch.object(switch, "handoff_readiness", return_value=("ready", {})):
            self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertFalse(path.exists())
        self.assertTrue(all(method == "GET" for method, _ in self.calls))
        self.assertIn(RULE, self.out.getvalue())

    def test_match_during_summary_prevents_handoff_post(self):
        self.add_history()
        self.window_state = "closed"

        def summarize(*_):
            self.record_match()
            return "synthetic history"

        with patch.object(switch, "handoff_summary", side_effect=summarize):
            self.assertEqual(self.run_switch("--yes"), 1)
        self.assertIn(RULE, self.out.getvalue())
        self.assertTrue(all(method == "GET" for method, _ in self.calls))

    def test_no_override_is_queued_for_a_conflict_the_operator_has_not_seen(self):
        self.add_history()
        # A queued switch is recorded as skipped for now by the existing CLI.
        self.assertEqual(self.run_switch("--yes", "--allow-policy-conflict"), 1)
        self.assertIsNone(switch.pending_list(self.env)[0][1]["policy_approval"])
        self.record_match()
        self.window_state = "closed"
        self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertTrue(all(method == "GET" for method, _ in self.calls))
        self.assertIn(RULE, self.out.getvalue())

    def test_queued_override_can_apply_the_approved_conflict(self):
        self.add_history()
        self.record_match()
        self.assertEqual(self.run_switch("--yes", "--allow-policy-conflict"), 1)
        self.assertEqual(switch.pending_list(self.env)[0][1]["policy_approval"]["rules"], [RULE])
        self.assertIn("deadlock", self.out.getvalue())
        self.window_state = "closed"
        with patch.object(switch, "handoff_summary", return_value="synthetic history"):
            self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertIn(("POST", "/api/v2/conversations/%s/provider-handoffs" % CHAT), self.calls)
        self.assertEqual(switch.pending_list(self.env), [])

    def test_queued_switch_keeps_the_summary_file(self):
        self.add_history()
        posted = []
        handoff = self.handoff
        self.handoff = lambda cid, body: posted.append(body) or handoff(cid, body)
        summary = Path(self.env.records.parent / "summary.md")
        summary.write_text("  operator handover\nline two\n")
        self.assertEqual(self.run_switch("--yes", "--summary-file", str(summary)), 1)  # window open: queued
        entry = switch.pending_list(self.env)[0][1]
        self.assertEqual(entry["summary"], "operator handover\nline two")
        self.out.seek(0)
        self.out.truncate()
        self.assertEqual(switch.main(["--status", "--json"], env=self.env), 0)
        self.assertEqual(json.loads(self.out.getvalue())["pending_provider_switches"][0]["summary_file_bytes"], 26)
        self.assertNotIn("operator handover", self.out.getvalue())
        self.assertEqual(self.run_switch("--yes"), 1)  # re-queued without the option: the stored text stays
        self.assertEqual(switch.pending_list(self.env)[0][1]["summary"], "operator handover\nline two")
        summary.unlink()  # the timer applies later, without the option and possibly without the file
        self.window_state = "closed"
        self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertEqual([b["history_summary"] for b in posted], ["operator handover\nline two"])
        self.assertEqual(switch.pending_list(self.env), [])

    def test_queued_switch_without_summary_file_uses_the_generated_summary(self):
        self.add_history()
        posted = []
        handoff = self.handoff
        self.handoff = lambda cid, body: posted.append(body) or handoff(cid, body)
        self.assertEqual(self.run_switch("--yes"), 1)
        self.assertNotIn("summary", switch.pending_list(self.env)[0][1])
        self.window_state = "closed"
        self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertEqual(len(posted), 1)
        self.assertIn("Provider handoff (codex -> claude)", posted[0]["history_summary"])

    def test_invalid_summary_file_is_refused_before_queueing(self):
        self.add_history()
        summary = Path(self.env.records.parent / "summary.md")
        summary.write_text("x" * (16 * 1024 + 1))
        self.assertEqual(self.run_switch("--yes", "--summary-file", str(summary)), 2)
        self.assertEqual(switch.pending_list(self.env), [])

    def test_invalid_summary_file_changes_no_chat_in_a_mixed_plan(self):
        # OTHER has history and an open window (would queue); CHAT has none (would be switched by PUT).
        with contextlib.closing(sqlite3.connect(self.env.core_db)) as db, db:
            db.execute("INSERT INTO execution_windows VALUES (?)", (OTHER,))
        summary = Path(self.env.records.parent / "summary.md")
        summary.write_text("x" * (16 * 1024 + 1))
        argv = ["--provider", "claude", "--scope", "codex", "--to", "default", "--yes", "--summary-file", str(summary)]
        self.assertEqual(switch.main(argv, env=self.env), 2)
        self.assertEqual([c for c in self.calls if c[0] != "GET"], [])
        self.assertEqual(switch.pending_list(self.env), [])
        self.assertEqual(switch.records(self.env), [])

    def test_changed_policy_requires_new_override(self):
        self.add_history()
        self.record_match()
        self.assertEqual(self.run_switch("--yes", "--allow-policy-conflict"), 1)
        self.write_policy(threshold=2)
        self.window_state = "closed"
        self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertTrue(all(method == "GET" for method, _ in self.calls))
        self.assertIn(RULE, self.out.getvalue())

    def test_pending_recovers_after_transient_reads_fail(self):
        self.queue_switch()
        self.window_state = "closed"
        path, _ = switch.pending_list(self.env)[0]
        for error in (("settings", OSError()), ("window", switch.ApiError(503, "unavailable")), ("window", OSError())):
            with self.subTest(error=type(error[1]), resource=error[0]), patch.object(self.env, "arm") as arm:
                self.read_error = error
                self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
                self.assertTrue(path.exists())
                arm.assert_called_once()
        self.read_error = None
        self.env.core_beta_config.unlink()
        with patch.object(self.env, "arm") as arm:
            self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
            self.assertTrue(path.exists())
            arm.assert_called_once()
        self.write_policy()
        with patch.object(switch, "handoff_summary", return_value="synthetic history"):
            self.assertEqual(switch.main(["--apply-pending"], env=self.env), 0)
        self.assertFalse(path.exists())
        self.assertIn(("POST", "/api/v2/conversations/%s/provider-handoffs" % CHAT), self.calls)

    def test_timer_only_counts_units_awaiting_a_future_trigger(self):
        self.env.arm = None
        for state, calls in (("waiting", 1), ("running", 2)):
            with self.subTest(state=state), patch("subprocess.run") as run:
                run.return_value = subprocess.CompletedProcess([], 0, stdout="switch.timer loaded active " + state, stderr="")
                switch.arm_pending(self.env)
                self.assertEqual(run.call_count, calls)
                if state == "running":
                    self.assertEqual(run.call_args.args[0][0], "systemd-run")

    def test_deploy_lock_prevents_provider_change(self):
        with self.env.deploy_lock.open() as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertEqual(self.run_switch("--yes"), 1)
        self.assertTrue(all(method == "GET" for method, _ in self.calls))
        self.assertIn("Retry after deployment", self.out.getvalue())

    def test_invalid_routing_policy_fails_closed(self):
        self.env.core_beta_config.write_text('{"provider_routing":{"rules":[]}}')
        self.assertEqual(self.run_switch("--yes"), 2)
        self.assertIn("could not verify Core provider policy", self.err.getvalue())
        self.assertEqual(self.calls, [])

    def test_unavailable_policy_is_visible_and_blocks_switch(self):
        self.env.core_beta_config.unlink()
        self.assertEqual(self.run_switch("--yes"), 2)
        self.assertIn("could not verify Core provider policy", self.err.getvalue())
        self.assertEqual(self.calls, [])
        self.queue_switch()
        self.assertEqual(switch.main(["--status", "--json"], env=self.env), 0)
        self.assertIsNone(json.loads(self.out.getvalue())["pending_provider_switches"][0]["policy_conflict"])


if __name__ == "__main__":
    unittest.main()
