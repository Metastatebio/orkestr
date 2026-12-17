from contextlib import closing, redirect_stderr, redirect_stdout
import importlib.machinery
import importlib.util
import io
import json
from pathlib import Path
import sqlite3
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch

loader = importlib.machinery.SourceFileLoader(
    "chat_session_health", str(Path(__file__).with_name("orkestr-chat-session-health"))
)
spec = importlib.util.spec_from_loader(loader.name, loader)
health = importlib.util.module_from_spec(spec)
loader.exec_module(health)

CHAT = "ec9b1a4c-chat"
CODEX = "12345678-1234-1234-1234-123456789abc"
CLAUDE = "abcdef12-1234-1234-1234-123456789abc"
SCHEMA = """
CREATE TABLE session_bindings (conversation_id, provider_kind, native_session_id, state);
CREATE TABLE conversation_directory (conversation_id, name);
CREATE TABLE production_runs (id, conversation_id, state, event_id);
CREATE TABLE events (id, occurred_at, sequence);
CREATE TABLE production_cancellations (run_id);
CREATE TABLE production_run_failures (run_id);
CREATE TABLE production_run_lost_failures (run_id);
CREATE TABLE production_failure_classes (run_id);
CREATE TABLE production_run_lapses (run_id, prior_state, evidence_event_id);
CREATE TABLE production_run_abandonments (run_id);
CREATE TABLE production_observations (event_id, kind);
"""


class SessionHealthTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.state = self.root / "state.json"
        self.db = self.root / "fixture.sqlite3"
        self.roots = {"codex": self.root / "codex", "claude": self.root / "claude"}
        self.commands = []
        self.failure = False
        with closing(sqlite3.connect(self.db)) as db, db:
            db.executescript(SCHEMA)
            db.execute("INSERT INTO conversation_directory VALUES (?,?)", (CHAT, "LinkedIn"))
            db.execute("INSERT INTO session_bindings VALUES (?,?,?,?)", (CHAT, "codex", CODEX, "ready"))
        self.session = self.roots["codex"] / "2026/12/05" / f"rollout-2026-12-05T00-00-00-{CODEX}.jsonl"

    def write_session(self, path, size):
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("wb") as file:
            file.truncate(size)

    def set_run(self, number, state, *evidence):
        run = f"run-{number}"
        event = f"event-{number}"
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("INSERT INTO events VALUES (?,?,?)", (event, f"2026-12-05T00:00:{number:02}Z", number))
            db.execute("INSERT INTO production_runs VALUES (?,?,?,?)", (run, CHAT, state, event))
            for table in evidence:
                if table == "production_run_lapses":
                    db.execute("INSERT INTO production_run_lapses VALUES (?,?,?)", (run, "running", event))
                elif table == "provider_failed":
                    db.execute("UPDATE production_run_lapses SET prior_state='failed' WHERE run_id=?", (run,))
                    db.execute("INSERT INTO production_observations VALUES (?,?)", (event, "failed"))
                else:
                    db.execute(f"INSERT INTO {table} VALUES (?)", (run,))

    def notify(self, args, **kwargs):
        self.commands.append(args)
        if self.failure:
            raise subprocess.CalledProcessError(1, args)
        return subprocess.CompletedProcess(args, 0, stdout="digest queued")

    def snapshot(self):
        state = health.load_state(self.state)
        chats = health.read_core(self.db)
        state["paths"] = health.find_sessions(chats, state["paths"], self.roots)
        return chats, state

    def check(self, expected_streak=None):
        chats, state = self.snapshot()
        if expected_streak is not None:
            self.assertEqual(chats[CHAT]["streak"], expected_streak)
        with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            return health.check(chats, state, self.state, threshold=500, run=self.notify)

    def assert_alert(self, condition):
        args = self.commands[-1]
        self.assertIn(f"chat-session-health:ec9b1a4c:{condition}", args)
        self.assertEqual(args[args.index("--title") + 1].split(":")[0], "LinkedIn")
        self.assertEqual(args[args.index("--severity") + 1], "info")
        self.assertEqual(args[args.index("--route") + 1], "digest")

    def test_size_alert_once_then_closes_at_threshold_and_refires(self):
        self.write_session(self.session, 501)
        self.check()
        first = self.commands[-1]
        self.assert_alert("size")
        self.assertEqual(stat.S_IMODE(self.state.stat().st_mode), 0o600)
        self.assertEqual(health.load_state(self.state)["paths"][f"codex:{CODEX}"], str(self.session))
        self.check()
        self.assertEqual(len(self.commands), 1)
        self.write_session(self.session, 500)
        self.check()
        self.assertEqual(health.load_state(self.state)["episodes"], {})
        self.write_session(self.session, 501)
        self.check()
        self.assert_alert("size")
        self.assertEqual(len(self.commands), 2)
        self.assertNotEqual(first, self.commands[-1])

    def test_active_bindings_include_claude_and_ignore_retired_codex_after_handoff(self):
        self.write_session(self.session, 501)
        self.check()
        claude_file = self.roots["claude"] / "nested/project" / f"{CLAUDE}.jsonl"
        self.write_session(claude_file, 100)
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("UPDATE session_bindings SET state='retired'")
            db.execute("INSERT INTO session_bindings VALUES (?,?,?,?)", (CHAT, "claude", CLAUDE, "ready"))
        self.check()
        self.assertEqual(health.load_state(self.state)["episodes"], {})
        self.assertEqual(health.load_state(self.state)["paths"], {f"claude:{CLAUDE}": str(claude_file)})
        self.write_session(claude_file, 600)
        self.check()
        self.assert_alert("size")
        self.assertEqual(len(self.commands), 2)

    def test_fail_streak_uses_event_time_and_success_resets(self):
        self.set_run(2, "cancelled", "production_run_lapses", "provider_failed")
        self.set_run(1, "failed")
        self.set_run(3, "cancelled", "production_cancellations", "production_run_failures")
        self.check(expected_streak=2)
        self.assertEqual(self.commands, [])
        self.set_run(4, "cancelled", "production_failure_classes")
        self.set_run(5, "running")
        self.set_run(6, "cancelled", "production_run_lapses")  # Ambiguous shutdown/lost process
        self.set_run(7, "cancelled", "production_run_abandonments")
        self.set_run(0, "succeeded")  # An older event inserted after the failures
        self.check(expected_streak=3)
        self.assert_alert("failstreak")
        self.check(expected_streak=3)
        self.assertEqual(len(self.commands), 1)
        self.set_run(8, "succeeded")
        self.check(expected_streak=0)
        self.assertEqual(health.load_state(self.state)["episodes"], {})
        self.set_run(9, "cancelled", "production_run_lost_failures")
        self.check(expected_streak=1)
        self.assertEqual(len(self.commands), 1)

    def test_success_and_recurrence_between_polls(self):
        for number in range(1, 4):
            self.set_run(number, "failed")
        self.check(expected_streak=3)
        self.set_run(4, "succeeded")
        for number in range(5, 8):
            self.set_run(number, "failed")
        self.check(expected_streak=3)
        self.assertEqual(len(self.commands), 2)

    def test_notify_failure_leaves_episode_pending(self):
        self.write_session(self.session, 501)
        self.failure = True
        self.assertEqual(self.check(), 1)
        key = f"{CHAT}:size"
        self.assertFalse(health.load_state(self.state)["episodes"][key]["notified"])
        self.failure = False
        self.assertEqual(self.check(), 0)
        self.assertTrue(health.load_state(self.state)["episodes"][key]["notified"])
        self.check()
        self.assertEqual(len(self.commands), 2)
        self.assertEqual(*self.commands)

    def test_report_stdout_only_and_name_fallback(self):
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("DELETE FROM conversation_directory")
        chats = health.read_core(self.db)
        output = io.StringIO()
        with patch.object(health, "core_snapshot", return_value=chats), patch.object(health, "SESSION_ROOTS", self.roots), \
                patch.object(health, "STATE_FILE", self.state), redirect_stdout(output):
            self.assertEqual(health.main(["report", "--json"]), 0)
        self.assertEqual(json.loads(output.getvalue()), [
            {"name": "ec9b1a4c", "largest_session_bytes": None, "failed_run_streak": 0}
        ])
        self.assertFalse(self.state.exists())


if __name__ == "__main__":
    unittest.main()
