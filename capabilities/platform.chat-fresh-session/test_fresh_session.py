from contextlib import closing
from datetime import datetime, timedelta, timezone
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import stat
import subprocess
import tempfile
import unittest

loader = importlib.machinery.SourceFileLoader(
    "chat_session_health_fresh", str(Path(__file__).with_name("orkestr-chat-session-health"))
)
spec = importlib.util.spec_from_loader(loader.name, loader)
health = importlib.util.module_from_spec(spec)
loader.exec_module(health)

SCHEMA = """
CREATE TABLE session_bindings (id, conversation_id, role, provider_kind, native_session_id, state);
CREATE TABLE conversation_settings (conversation_id, provider, model, reasoning_effort, revision);
CREATE TABLE conversation_directory (conversation_id, name);
CREATE TABLE execution_windows (id, conversation_id, generation, state);
CREATE TABLE reasoning_inbox (message_id, state);
CREATE TABLE messages (id, conversation_id, request_key, text, sequence);
CREATE TABLE events (id, message_id, kind, occurred_at, sequence);
CREATE TABLE production_runs (id, conversation_id, event_id, message_id, state);
CREATE TABLE dormant_timers (namespace, conversation_id, state, next_due_ms);
"""
CONV = "11111111-2222-3333-4444-555555555555"
CONV2 = "66666666-2222-3333-4444-555555555555"
OLD = "01a15e2f-123a-7fc3-91f1-bfb46e1f7ca9"
NEW = "01a15e2f-123a-7fc3-91f1-bfb46e1f7ca0"
TIMER = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
NOW = datetime(2026, 12, 8, 9, 0, tzinfo=timezone.utc)  # 10:00 Berlin
MB = health.MB


def iso(moment):
    return health.iso_utc(moment)


class FakeApi:
    """Stands in for OwnerApi over the fixture DB: stateful enough for the whole episode."""

    def __init__(self, test):
        self.test = test
        self.calls = []

    def __enter__(self):
        self.test.logins += 1
        return self

    def __exit__(self, *exc):
        self.test.logouts += 1

    def call(self, method, path, body=None):
        self.calls.append((method, path, body))
        test = self.test
        parts = path.strip("/").split("/")
        if parts[:3] == ["api", "v2", "timers"]:
            return self.timer(method, parts, body)
        conversation, tail = parts[3], parts[4:]
        if tail == ["messages"] and method == "POST":
            if test.post_status != 201 and not test.post_stored:
                return test.post_status, {"code": "refused"}
            test.add_message(conversation, body["client_message_id"], body["text"])
            return test.post_status, {}
        if tail == ["window"] and method == "GET":
            row = test.db_one("SELECT id, generation, state FROM execution_windows WHERE conversation_id=? ORDER BY generation DESC", (conversation,))
            return (200, {"window_id": row[0], "generation": row[1], "state": row[2]}) if row else (404, {"code": "none"})
        if tail == ["window"] and method == "POST":
            test.db_run("INSERT INTO execution_windows VALUES (?,?,?,?)", (f"w{len(self.calls)}", conversation, 99, "active"))
            return test.admit_status, {}
        if tail == ["settings"]:
            return 200, {"revision": 7, "provider": "codex", "model": "gpt-x", "reasoning_effort": "high",
                         "provider_generation": 3 + len(test.committed)}
        if tail == ["provider-handoffs"] and method == "POST":
            test.handoff_bodies.append(body)
            if test.handoff_status not in (200, 0) and not test.handoff_commit:
                return test.handoff_status, {"code": "provider_handoff_conflict"}
            # like Core: the old binding is retired and no new one exists until the next run
            test.db_run("UPDATE session_bindings SET state='retired' WHERE conversation_id=? AND native_session_id=?", (conversation, OLD))
            test.committed.add(body["request_key"])
            return test.handoff_status, ({"handoff_id": "h1", "to_provider": "codex"} if test.handoff_status == 200 else {"code": "unreachable"})
        if parts[4:5] == ["provider-handoffs"] and method == "GET":
            return (200, {"handoff_id": "h1", "to_provider": "codex"}) if parts[5] in test.committed and not test.no_receipt else (404, {"code": "none"})
        raise AssertionError(f"unexpected call {method} {path}")

    def timer(self, method, parts, body):
        test = self.test
        timers = test.timers
        namespace = parts[3]
        timer = timers[namespace]
        if len(parts) == 4:
            return 200, dict(timer)
        if parts[4] == "control":
            if test.disable_status != 200:
                return test.disable_status, {}
            timer["state"] = "disabled"
            timer["revision"] += 1
            return 200, {}
        if parts[4] == "enable":
            if test.enable_status != 200:
                return test.enable_status, {}
            timer.update(state="enabled", controller_armed=True, revision=timer["revision"] + 1)
            return 200, {}
        raise AssertionError(parts)


class FreshTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.db = self.root / "core.sqlite3"
        self.state_dir, self.log_dir = self.root / "state", self.root / "log"
        self.kill = self.root / "disabled"
        self.hold = self.root / "hold"
        self.workspace = self.root / "workspace"
        self.workspace.mkdir()
        self.roots = {"codex": self.root / "codex", "claude": self.root / "claude"}
        self.now = NOW
        self.logins = self.logouts = 0
        self.post_status = 201
        self.post_stored = False
        self.no_receipt = False
        self.handoff_commit = False
        self.committed = set()
        self.disable_status = self.enable_status = 200
        self.gitleaks_seen = []
        self.admit_status = 201
        self.handoff_status = 200
        self.handoff_bodies = []
        self.notified = []
        self.lines = []
        self.api = None
        self.pilot_ok, self.train_on = True, False
        self.gitleaks_result = True
        self.timers = {}
        self.config = {**health.DEFAULT_CONFIG, "mode": "enabled", "opt_out": []}
        with closing(sqlite3.connect(self.db)) as db, db:
            db.executescript(SCHEMA)
        self.add_chat(CONV, "Radar / Sales!", size=200 * MB)

    # ---- fixture helpers
    def db_run(self, sql, args=()):
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute(sql, args)

    def db_one(self, sql, args=()):
        with closing(sqlite3.connect(self.db)) as db:
            return db.execute(sql, args).fetchone()

    def add_chat(self, conversation, name, *, size, provider="codex", native=OLD, role="deep", state="ready", runs=1, window="closed"):
        self.db_run("INSERT INTO session_bindings VALUES (?,?,?,?,?,?)", (f"b-{native[-4:]}{conversation[:2]}", conversation, role, provider, native, state))
        if not self.db_one("SELECT 1 FROM conversation_settings WHERE conversation_id=?", (conversation,)):
            self.db_run("INSERT INTO conversation_settings VALUES (?,?,?,?,?)", (conversation, "codex", "gpt-x", "high", 7))
            self.db_run("INSERT INTO conversation_directory VALUES (?,?)", (conversation, name))
            if window:
                self.db_run("INSERT INTO execution_windows VALUES (?,?,?,?)", (f"w-{conversation[:4]}", conversation, 3, window))
        for number in range(runs):
            self.db_run("INSERT INTO events VALUES (?,?,?,?,?)", (f"re-{conversation[:4]}{number}", None, "provider_observed", iso(self.now - timedelta(hours=5 + number)), 1000 + number))
            self.db_run("INSERT INTO production_runs VALUES (?,?,?,?,?)", (f"r-{conversation[:4]}{number}", conversation, f"re-{conversation[:4]}{number}", None, "succeeded"))
        if size and provider in self.roots and state != "retired":
            self.write_session(provider, native, size, cwd=self.workspace)

    def write_session(self, provider, native, size, cwd=None, lines=()):
        directory = self.roots[provider] / ("2026/12/01" if provider == "codex" else "proj")
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / (f"rollout-2026-12-01T00-00-00-{native}.jsonl" if provider == "codex" else f"{native}.jsonl")
        head = [{"type": "session_meta", "payload": {"cwd": str(cwd or self.workspace)}}] if provider == "codex" else [{"type": "summary", "cwd": str(cwd or self.workspace)}]
        with path.open("w") as file:
            for entry in head + list(lines):
                file.write(json.dumps(entry) + "\n")
        if path.stat().st_size < size:
            with path.open("ab") as file:
                file.truncate(size)
        return path

    def add_message(self, conversation, key, text, *, at=None, inbox="queued"):
        number = self.db_one("SELECT count(*) FROM messages")[0] + 1
        self.db_run("INSERT INTO messages VALUES (?,?,?,?,?)", (f"m{number}", conversation, key, text, number))
        self.db_run("INSERT INTO events VALUES (?,?,?,?,?)", (f"e{number}", f"m{number}", "message_accepted", iso(at or self.now), number))
        if inbox:
            self.db_run("INSERT INTO reasoning_inbox VALUES (?,?)", (f"m{number}", inbox))
        return f"m{number}"

    def snapshot(self, request):
        return health.read_core_act(self.db, request)

    def fresh(self, **overrides):
        self.api = FakeApi(self)
        options = dict(
            state_dir=self.state_dir, log_dir=self.log_dir, kill_switch=self.kill, hold_file=self.hold,
            now=lambda: self.now, snapshot=self.snapshot, api=lambda: self.api, roots=self.roots,
            pilot=lambda: self.pilot_ok, train=lambda: self.train_on, gitleaks=lambda data: self.gitleaks_seen.append(data) or self.gitleaks_result,
            sleep=lambda seconds: None, rules_dir=self.root / "rules", out=self.lines.append,
            run=lambda args, **kwargs: self.notified.append(args) or subprocess.CompletedProcess(args, 0, "", ""),
        )
        options.update(overrides)
        return health.Fresh(self.config, **options)

    def cycle(self, dry=False, minutes=0, **overrides):
        self.now += timedelta(minutes=minutes)
        self.lines.clear()
        actor = self.fresh(**overrides)
        actor.act(dry)
        return actor

    def state(self):
        return json.loads((self.state_dir / "fresh-state.json").read_text())

    def episode(self):
        return self.state()["episodes"][-1]

    def seen(self, event):
        return [line for line in self.lines if f'"event": "{event}"' in line]

    def alerts(self):
        return [args[args.index("--key") + 1] for args in self.notified]

    def write_handover(self, text, minutes_after_ask=2):
        episode = self.episode()
        path = Path(episode["handover_path"])
        path.write_text(text)
        moment = datetime.fromtimestamp(episode["ask_at"], timezone.utc) + timedelta(minutes=minutes_after_ask)
        os.utime(path, (moment.timestamp(), moment.timestamp()))
        return path

    # ---- config and pure helpers
    def test_shipped_config_is_valid_dry_run_with_opt_outs(self):
        config = health.load_config(Path(__file__).with_name("chat-fresh-session.json"))
        self.assertEqual((config["mode"], config["size_mb"], config["min_active_days"]), ("dry-run", 150, 3))
        self.assertEqual(config["opt_out"], [])  # the private opt-out list stays in Host

    def test_config_rejects_unknown_keys_and_bad_values(self):
        path = self.root / "cfg.json"
        for bad in ({"nope": 1}, {"mode": "on"}, {"size_mb": -1}, {"notes_hours": ["8", "22"]}, {"opt_out": [{"conversation": "zz"}]}):
            path.write_text(json.dumps(bad))
            with self.assertRaises(ValueError):
                health.load_config(path)

    def test_slug_and_collision(self):
        self.assertEqual(health.chat_slug("otcanClaw-LinkedIn!!"), "otcanclaw-linkedin")
        self.assertEqual(health.chat_slug("A" * 60), "a" * 40)
        self.assertEqual(health.chat_slug("$$$"), "chat")
        a = health.handover_name("Same Name", CONV)
        b = health.handover_name("Same Name", CONV2)
        self.assertNotEqual(a, b)
        self.assertEqual(a, "HANDOVER-NOTES-same-name-11111111.md")

    def test_tokens_per_turn_codex_and_claude(self):
        def total(value):
            return {"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": value}}}}
        started = {"type": "event_msg", "payload": {"type": "task_started"}}
        lines = [started, total(100), total(100), started, total(1100), started, total(1400), started, total(3400), started, total(3500)]
        path = self.write_session("codex", OLD, 0, lines=lines)
        # complete turns: 1000, 300, 2000 (the last start is open, no task_complete) -> median 1000
        self.assertEqual(health.tokens_per_turn("codex", path), 1000)
        lines += [{"type": "event_msg", "payload": {"type": "task_complete"}}]
        path = self.write_session("codex", OLD, 0, lines=lines)
        self.assertEqual(health.tokens_per_turn("codex", path), 650)  # 1000, 300, 2000, 100 -> median of 4

        def user(content):
            return {"type": "user", "message": {"role": "user", "content": content}}

        def assistant(identifier, a, b, c):
            return {"type": "assistant", "message": {"id": identifier, "usage": {"input_tokens": a, "cache_read_input_tokens": b, "cache_creation_input_tokens": c}}}
        claude = [user("hello"), assistant("m1", 1, 100, 10), assistant("m1", 1, 100, 10), user([{"type": "tool_result"}]),
                  assistant("m2", 2, 200, 0), user("again"), assistant("m3", 5, 0, 5), user("third")]
        path = self.write_session("claude", CLAUDE_ID, 0, lines=claude)
        # turn 1 = m1 once (111) + m2 (202) = 313; turn 2 = 10; the third turn is still open -> median(313, 10) = 161.5
        self.assertEqual(health.tokens_per_turn("claude", path), 161.5)

    def test_tokens_per_turn_reads_a_bounded_tail(self):
        big = self.write_session("codex", OLD, 0)
        with big.open("ab") as file:
            file.write(b"x" * (health.TAIL_BYTES + 10) + b"\n")
            file.write((json.dumps({"type": "event_msg", "payload": {"type": "task_started"}}) + "\n").encode())
        symlink = self.root / "link.jsonl"
        symlink.symlink_to(big)
        with self.assertRaises(OSError):
            health.read_tail(symlink)
        self.assertIsNone(health.tokens_per_turn("codex", big))

    # ---- guards
    def test_kill_switch_touches_nothing(self):
        self.kill.write_text("")
        self.cycle()
        self.assertEqual(len(self.seen("kill_switch")), 1)
        self.assertFalse(self.state_dir.exists())
        self.assertEqual((self.logins, self.notified), (0, []))

    def test_global_guards_pause_everything(self):
        self.hold.write_text("")
        self.cycle()
        self.assertIn("maintenance hold", self.lines[0])
        self.hold.unlink()
        self.pilot_ok = False
        self.cycle()
        self.assertIn("not active", self.lines[0])
        self.pilot_ok, self.train_on = True, True
        self.cycle()
        self.assertIn("release train", self.lines[0])
        self.assertEqual(self.logins, 0)
        self.assertFalse(self.state_dir.exists())

    def test_train_running_matches_the_real_argv_shapes(self):
        proc = self.root / "proc"
        real = {
            "101": ["/usr/bin/python3", "-I", "-S", "-B", "/usr/local/libexec/orkestr-v2-train/runtime_entry.py", "execute", "--auto"],
            "102": ["/usr/bin/env", "-i", "PATH=/usr/bin", "/usr/bin/python3", "-I", "-S", "-B", "/usr/local/libexec/orkestr-v2-release-prep/release_prep.py", "x"],
            "103": ["/bin/sh", "/usr/local/sbin/orkestr-v2-train", "execute"],
        }
        harmless = {"104": ["grep", "orkestr-v2-train"], "105": ["bash", "-c", "x /usr/local/sbin/orkestr-v2-train y"],
                    "106": ["cat", "/usr/local/libexec/orkestr-v2-train/notes.txt"]}
        for pid, argv in {**real, **harmless}.items():
            (proc / pid).mkdir(parents=True)
            (proc / pid / "cmdline").write_bytes(b"\0".join(a.encode() for a in argv))
        for pid in real:
            self.assertTrue(health.train_running(proc, own="1"), pid)
            (proc / pid / "cmdline").write_bytes(b"python3\0unrelated")
        self.assertFalse(health.train_running(proc, own="1"))

    def test_train_lock_held_is_read_from_proc_locks(self):
        lock = self.root / "train.lock"
        lock.write_text("")
        inode = lock.stat().st_ino
        table = self.root / "locks"
        table.write_text(f"1: FLOCK  ADVISORY  WRITE 4242 08:01:{inode} 0 EOF\n")
        self.assertTrue(health.train_locked((lock,), table))
        table.write_text(f"1: POSIX  ADVISORY  WRITE 4242 08:01:{inode} 0 EOF\n2: FLOCK  ADVISORY  WRITE 1 08:01:{inode + 1} 0 EOF\n")
        self.assertFalse(health.train_locked((lock,), table))

    def test_opt_out_prefix_and_until_date(self):
        self.config["opt_out"] = [{"conversation": "11111111", "reason": "release", "until": "2026-12-08"}]
        self.cycle()
        self.assertEqual(self.seen("episode_started"), [])
        self.assertIn("opt_out: release (until 2026-12-08)", self.lines[0])
        self.now = datetime(2026, 12, 9, 9, 0, tzinfo=timezone.utc)  # the day after `until`
        self.cycle()
        self.assertEqual(len(self.seen("episode_started")), 1)
        self.config["opt_out"] = [{"conversation": CONV, "reason": "full id"}]
        self.assertIn("full id", health.opt_out_reason(self.config, CONV, self.now.date()))
        self.assertIsNone(health.opt_out_reason(self.config, CONV2, self.now.date()))

    def test_per_chat_cooldown_daily_cap_and_in_flight(self):
        self.cycle()
        self.assertEqual(self.episode()["state"], "asked")
        self.add_chat(CONV2, "Other", size=300 * MB, native="aaaaaaaa-123a-7fc3-91f1-bfb46e1f7ca9")
        self.cycle(minutes=5)
        self.assertEqual(len(self.seen("episode_started")), 0)
        self.assertTrue(any("max_in_flight" in line for line in self.lines))
        self.config["max_in_flight"] = 5
        self.config["max_per_day"] = 1
        self.cycle(minutes=5)
        self.assertTrue(any("daily cap 1 reached" in line for line in self.lines))
        self.assertTrue(any("still open" in line for line in self.lines))
        self.assertEqual(len(self.state()["episodes"]), 1)

    def test_notes_hours_block_the_ask_but_not_the_handoff_itself(self):
        self.now = datetime(2026, 12, 8, 21, 30, tzinfo=timezone.utc)  # 22:30 Berlin
        self.cycle()
        self.assertTrue(any("outside notes_hours" in line for line in self.lines))
        self.assertEqual((self.logins, self.state()["episodes"]), (0, []))
        self.assertTrue(health.in_notes_hours(self.config, datetime(2026, 12, 8, 7, 0, tzinfo=timezone.utc)))
        self.assertFalse(health.in_notes_hours(self.config, datetime(2026, 12, 8, 6, 59, tzinfo=timezone.utc)))

    def test_quiet_test_blocks_each_reason(self):
        cases = {
            "window active": lambda: self.db_run("UPDATE execution_windows SET state='active'"),
            "queued input": lambda: self.add_message(CONV, "k1", "hello", at=self.now - timedelta(hours=3), inbox="queued"),
            "recent input": lambda: self.add_message(CONV, "k2", "Can wrote", at=self.now - timedelta(minutes=5), inbox="consumed"),
            "timer due": lambda: self.db_run("INSERT INTO dormant_timers VALUES (?,?,?,?)", (TIMER, CONV, "enabled", int(self.now.timestamp() * 1000) + 10 * 60_000)),
        }
        for reason, arrange in cases.items():
            with self.subTest(reason):
                self.setUp()
                arrange()
                self.cycle()
                self.assertEqual(self.seen("episode_started"), [], reason)
                self.assertEqual(len(self.seen("waiting")), 1, reason)
        self.setUp()  # automatic host results, timer messages and operator notes do not count as owner input
        self.add_message(CONV, "automatic-host-1", "Host tool result", at=self.now - timedelta(minutes=1), inbox="consumed")
        self.add_message(CONV, "timer-1", "[Orkestr timer x]", at=self.now - timedelta(minutes=1), inbox="consumed")
        self.add_message(CONV, "lane-note", "[Operator note (not typed by Can), x]", at=self.now - timedelta(minutes=1), inbox="consumed")
        self.cycle()
        self.assertEqual(len(self.seen("episode_started")), 1)

    # ---- candidate selection
    def test_candidates_deep_ready_binding_matching_provider_only(self):
        self.setUp()
        self.db_run("DELETE FROM session_bindings")
        other = "99999999-2222-3333-4444-555555555555"
        self.add_chat(other, "Fast", size=500 * MB, role="fast", native="f1111111-123a-7fc3-91f1-bfb46e1f7ca9")
        self.add_chat("88888888-2222-3333-4444-555555555555", "Retired", size=500 * MB, state="retired", native="f2222222-123a-7fc3-91f1-bfb46e1f7ca9")
        self.add_chat("77777777-2222-3333-4444-555555555555", "Mismatch", size=500 * MB, provider="claude", native="f3333333-123a-7fc3-91f1-bfb46e1f7ca9")
        self.cycle(dry=True)
        self.assertEqual(self.seen("would_act"), [])
        self.assertFalse(any("measure" in line for line in self.lines))

    def test_size_trigger_threshold_is_decimal_mb_and_min_active_days(self):
        self.write_session("codex", OLD, 150 * MB)
        self.cycle(dry=True)
        self.assertEqual(self.seen("would_act"), [])
        self.write_session("codex", OLD, 150 * MB + 1)
        self.cycle(dry=True)
        self.assertEqual(len(self.seen("would_act")), 1)
        self.db_run("DELETE FROM production_runs")
        self.cycle(dry=True)
        self.assertEqual(self.seen("would_act"), [])
        self.assertTrue(any("no production run in the last 3 days" in line for line in self.lines))

    def test_tokens_trigger(self):
        started = {"type": "event_msg", "payload": {"type": "task_started"}}
        done = {"type": "event_msg", "payload": {"type": "task_complete"}}

        def total(value):
            return {"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": value}}}}
        lines = [started, total(5_000_000), done, started, total(9_000_000), done]
        self.write_session("codex", OLD, 1000, lines=lines)  # 4 MB/turn (small file)
        self.config["tokens_per_turn_max"] = 3_000_000
        self.cycle(dry=True)
        self.assertEqual(len(self.seen("would_act")), 1)
        self.assertIn("tokens/turn", self.seen("would_act")[0])
        self.config["tokens_per_turn_max"] = None
        self.cycle(dry=True)
        self.assertEqual(self.seen("would_act"), [])

    # ---- dry run
    def test_dry_run_makes_no_http_calls_and_no_state_writes(self):
        self.config["mode"] = "enabled"
        self.cycle(dry=True)
        self.assertEqual(len(self.seen("would_act")), 1)
        self.assertEqual((self.logins, self.api.calls, self.notified), (0, [], []))
        self.assertEqual(sorted(p.name for p in self.state_dir.iterdir()), ["dry-run-last.json"])
        self.assertFalse(self.log_dir.exists())
        self.config["mode"] = "dry-run"  # the shipped timer runs `act` in mode dry-run: same behaviour
        self.cycle()
        self.assertEqual(len(self.seen("would_act")), 1)
        self.assertEqual((self.logins, self.api.calls), (0, []))
        self.assertEqual(sorted(p.name for p in self.state_dir.iterdir()), ["dry-run-last.json"])

    # ---- the episode
    def test_happy_path_end_to_end(self):
        self.db_run("INSERT INTO dormant_timers VALUES (?,?,?,?)", (TIMER, CONV, "enabled", int(self.now.timestamp() * 1000) + 3 * 3600_000))
        self.timers[TIMER] = {"state": "enabled", "controller_armed": True, "revision": 1, "instruction": "do it", "conversation_id": CONV}
        self.cycle()
        episode = self.episode()
        self.assertEqual(episode["state"], "asked")
        self.assertEqual(episode["handover_path"], str(self.workspace / "HANDOVER-NOTES-radar-sales-11111111.md"))
        self.assertEqual(episode["ask_key"], f"chat-fresh-session-ask-11111111-{episode['episode']}")
        post = next(c for c in self.api.calls if c[1].endswith("/messages"))
        self.assertEqual(post[2]["author"], "owner")
        text = post[2]["text"]
        self.assertTrue(text.startswith("[Operator note (not typed by Can), Orkestr coordinator (automatic fresh-session handoff), 2026-12-08 10:00 Berlin]"))
        self.assertTrue(text.rstrip().endswith(health.OPERATOR_FOOTER))
        self.assertIn(episode["handover_path"], text)
        self.assertIn("HANDOFF-DEFER:", text)
        self.assertEqual(self.logouts, self.logins)
        window_post = next(c for c in self.api.calls if c[0] == "POST" and c[1].endswith("/window"))
        self.assertEqual(window_post[2]["predecessor_window_id"], "w-1111")
        self.assertEqual(stat.S_IMODE((self.state_dir / "fresh-state.json").stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE((self.log_dir / "actions.jsonl").stat().st_mode), 0o600)

        # the chat writes its file and answers; window closes again
        self.db_run("UPDATE execution_windows SET state='closed'")
        self.db_run("UPDATE reasoning_inbox SET state='consumed'")
        handover = "# Handover\n1. goals\n7. open questions\n"
        self.write_handover(handover)
        self.add_message(CONV, "owner-after", "Can: please check the invoice password: hunter2hunter2", at=self.now + timedelta(minutes=5), inbox="consumed")
        self.cycle(minutes=10)
        episode = self.episode()
        self.assertEqual(episode["state"], "verify")
        body = self.handoff_bodies[0]
        self.assertEqual(body["request_key"], f"chat-fresh-session-11111111-{episode['episode']}")
        self.assertEqual((body["target_provider"], body["model"], body["reasoning_effort"], body["expected_settings_revision"]), ("codex", "gpt-x", "high", 7))
        self.assertTrue(body["acknowledge_new_native_session"])
        self.assertIn(handover.rstrip(), body["history_summary"])
        self.assertIn(OLD, body["history_summary"])
        self.assertIn("Since your handover file", body["history_summary"])
        self.assertIn("[redacted]", body["history_summary"])
        self.assertNotIn("hunter2hunter2", body["history_summary"])
        self.assertLessEqual(len(body["history_summary"].encode()), 16000)
        self.assertEqual(episode["timers_before"], [{"namespace": TIMER, "enabled": True, "armed": True}])
        self.assertEqual(episode["file_sha256"], health.hashlib.sha256(handover.encode()).hexdigest())
        first = next(c for c in self.api.calls if c[1].endswith("/messages"))
        self.assertEqual(first[2]["client_message_id"], f"chat-fresh-session-first-11111111-{episode['episode']}")
        self.assertIn(episode["handover_path"], first[2]["text"])
        log = (self.log_dir / "actions.jsonl").read_text()
        self.assertNotIn("Handover", log)
        self.assertNotIn("hunter2", log)
        self.assertIn(episode["summary_sha256"], log)
        self.assertEqual(self.alerts(), [])

        # verify: the first-turn run has not finished yet
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "verify")
        self.run_first_turn()
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "done")
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:done"])
        self.assertEqual(self.notified[0][self.notified[0].index("--severity") + 1], "info")
        self.assertEqual(self.logouts, self.logins)
        # never a second episode inside the cooldown
        self.cycle(minutes=5)
        self.assertEqual(len(self.state()["episodes"]), 1)

    def run_first_turn(self, binding="ready", succeeded=True):
        """What Core does after the handoff: the next run creates the new deep binding and consumes the first-turn note."""
        message = self.db_one("SELECT id FROM messages WHERE request_key LIKE 'chat-fresh-session-first-%'")[0]
        self.db_run("INSERT INTO session_bindings VALUES (?,?,?,?,?,?)", ("b2", CONV, "deep", "codex", NEW, binding))
        self.db_run("UPDATE production_runs SET message_id=? WHERE id='r-11110'", (message,))
        self.db_run("UPDATE reasoning_inbox SET state='consumed'")
        self.db_run("UPDATE execution_windows SET state='closed'")

    def reach_asked(self):
        self.cycle()
        self.db_run("UPDATE execution_windows SET state='closed'")
        self.db_run("UPDATE reasoning_inbox SET state='consumed'")
        self.assertEqual(self.episode()["state"], "asked")

    def test_defer_line_ends_episode_with_info_and_cooldown(self):
        self.reach_asked()
        self.write_handover("HANDOFF-DEFER: PROD release in progress\n")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "deferred")
        self.assertEqual(self.handoff_bodies, [])
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:deferred"])
        self.cycle(minutes=10)
        self.assertEqual(len(self.state()["episodes"]), 1)

    def test_oversize_and_empty_handover_fail_with_warning(self):
        for content, why in (("x" * 13501, "over"), ("   \n", "empty")):
            self.setUp()
            self.reach_asked()
            self.write_handover(content)
            self.cycle(minutes=10)
            self.assertEqual(self.episode()["state"], "failed", why)
            self.assertIn(why, self.episode()["detail"])
            self.assertEqual(self.notified[-1][self.notified[-1].index("--severity") + 1], "warn")
            self.assertEqual(self.handoff_bodies, [])

    def test_timeout_without_file_alerts_once_and_pauses_chat(self):
        self.reach_asked()
        self.cycle(minutes=119)
        self.assertEqual(self.episode()["state"], "asked")
        self.cycle(minutes=2)
        self.assertEqual(self.episode()["state"], "no_handover")
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:no-handover"])
        self.assertEqual(self.notified[0][self.notified[0].index("--severity") + 1], "warn")
        self.cycle(minutes=10)
        self.assertEqual(len(self.state()["episodes"]), 1)

    def test_file_before_the_ask_or_still_being_written_is_not_taken(self):
        self.reach_asked()
        path = self.write_handover("# old\n", minutes_after_ask=-30)
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "asked")
        recent = self.now.timestamp() - 5
        path.write_text("# fresh\n")
        os.utime(path, (recent, recent))
        self.cycle(minutes=0)
        self.assertEqual(self.episode()["state"], "asked")

    def test_symlinked_handover_path_is_refused(self):
        self.reach_asked()
        episode = self.state()
        target = self.root / "elsewhere.md"
        target.write_text("# secret place\n")
        Path(episode["episodes"][-1]["handover_path"]).symlink_to(target)
        moment = datetime.fromtimestamp(episode["episodes"][-1]["ask_at"], timezone.utc) + timedelta(minutes=3)
        os.utime(target, (moment.timestamp(), moment.timestamp()))
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertEqual(self.handoff_bodies, [])

    def test_gitleaks_finding_stops_with_warning_and_no_finding_text(self):
        self.reach_asked()
        self.write_handover("# Handover\npassword in here\n")
        self.gitleaks_result = False
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertEqual(self.handoff_bodies, [])
        self.assertNotIn("password in here", json.dumps(self.notified) + (self.log_dir / "actions.jsonl").read_text())
        self.assertEqual(self.notified[0][self.notified[0].index("--severity") + 1], "warn")

    def test_handoff_waits_for_a_closed_quiet_window_and_never_retries_a_refusal(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.db_run("UPDATE execution_windows SET state='active'")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "handed_off")
        self.assertEqual(self.handoff_bodies, [])
        self.db_run("UPDATE execution_windows SET state='closed'")
        self.handoff_status = 409
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertIn("409 provider_handoff_conflict", self.episode()["detail"])
        self.assertEqual(len(self.handoff_bodies), 1)
        self.handoff_status = 200
        self.cycle(minutes=10)
        self.assertEqual(len(self.handoff_bodies), 1)

    def test_first_turn_note_waits_for_notes_hours(self):
        self.now = datetime(2026, 12, 8, 20, 30, tzinfo=timezone.utc)  # 21:30 Berlin
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.cycle(minutes=40)  # 22:10 Berlin: handoff itself runs, the note waits
        self.assertEqual(self.episode()["state"], "first_turn")
        self.assertEqual(len(self.handoff_bodies), 1)
        self.assertFalse(any(c[1].endswith("/messages") and "first" in c[2]["client_message_id"] for c in self.api.calls))
        self.cycle(minutes=600)  # next morning 08:10 Berlin
        self.assertEqual(self.episode()["state"], "verify")

    def test_stalled_timer_is_rearmed_once(self):
        self.db_run("INSERT INTO dormant_timers VALUES (?,?,?,?)", (TIMER, CONV, "enabled", int(self.now.timestamp() * 1000) + 3 * 3600_000))
        self.timers[TIMER] = {"state": "enabled", "controller_armed": True, "revision": 1, "instruction": "do it", "conversation_id": CONV}
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.cycle(minutes=10)
        episode = self.episode()
        self.assertEqual(episode["state"], "verify")
        self.run_first_turn()
        self.timers[TIMER]["controller_armed"] = False  # the handoff left it stalled
        self.cycle(minutes=5)
        calls = [c for c in self.api.calls if "/timers/" in c[1] and c[0] == "POST"]
        self.assertEqual([c[1].rsplit("/", 1)[1] for c in calls], ["control", "enable"])
        self.assertEqual(calls[0][2]["action"], "disable")
        self.assertEqual(calls[1][2]["text"], "do it")
        self.assertNotEqual(calls[0][2]["request_key"], calls[1][2]["request_key"])
        self.assertEqual(self.timers[TIMER]["controller_armed"], True)
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "done")
        self.assertEqual(len([c for c in self.api.calls if c[1].endswith("/control")]), 0)  # no second re-arm

    def test_verify_fails_after_3_hours_even_without_any_binding(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "verify")
        self.cycle(minutes=95)  # Core has no deep binding yet: this must not crash or stall silently
        self.assertEqual(self.episode()["state"], "verify")
        self.cycle(minutes=100)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertIn("no deep session binding yet", self.episode()["detail"])
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:failed"])

    def test_ask_refused_by_v2_is_a_failed_episode(self):
        self.post_status = 500
        self.cycle()
        self.assertEqual(self.episode()["state"], "failed")
        self.assertEqual(self.logouts, self.logins)

    def test_kill_switch_pauses_an_in_flight_episode(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.kill.write_text("")
        before = self.state()
        self.cycle(minutes=10)
        self.assertEqual(self.state(), before)
        self.assertEqual(self.handoff_bodies, [])
        self.kill.unlink()
        self.cycle(minutes=1)
        self.assertEqual(self.episode()["state"], "verify")

    def test_fresh_status_prints_config_and_actions(self):
        self.reach_asked()
        lines = []
        health.fresh_status(self.root / "none.json", self.state_dir, self.log_dir, self.kill, out=lines.append)
        text = "\n".join(lines)
        self.assertIn("kill switch: off", text)
        self.assertIn("in-flight episodes: 1", text)
        self.assertIn("episode_started", text)

    # ---- review fixes (PR #387 review: B1-B5, S1-S4)
    def test_defer_variants_are_recognised(self):
        for text in ("`HANDOFF-DEFER: PROD release running`\n", "**HANDOFF-DEFER**: x\n" + "long explanation " * 200,
                     "# Handover\n\n> HANDOFF-DEFER: release\n", "- handoff-defer: later\n", "I must say HANDOFF-DEFER now"):
            with self.subTest(text[:30]):
                self.setUp()
                self.reach_asked()
                self.write_handover(text)
                self.cycle(minutes=10)
                self.assertEqual(self.episode()["state"], "deferred")
                self.assertEqual(self.handoff_bodies, [])
        self.assertNotIn("PROD release", json.dumps(self.notified))
        self.setUp()  # a long real handover that merely mentions the marker later is not a defer
        self.reach_asked()
        self.write_handover("# Handover\n" + "notes line\n" * 60 + "When in doubt write HANDOFF-DEFER.\n")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "verify")

    def test_ask_text_says_exact_defer_line_and_carries_ask_extra(self):
        self.config["ask_extra"] = [{"conversation": "11111111", "text": "the PR state X"},
                                    {"conversation": "66666666", "text": "other chat"},
                                    {"conversation": CONV, "text": "expired", "until": "2026-12-07"}]
        self.cycle()
        text = next(c for c in self.api.calls if c[1].endswith("/messages"))[2]["text"]
        self.assertIn("Your handover must also carry: the PR state X", text)
        self.assertNotIn("other chat", text)
        self.assertNotIn("expired", text)
        self.assertIn("write exactly this one line into that file instead of the notes: HANDOFF-DEFER: <reason>", text)
        shipped = health.load_config(Path(__file__).with_name("chat-fresh-session.json"))
        self.assertEqual(shipped["ask_extra"], [])  # private per-chat additions stay in Host
        self.assertIsNone(shipped["tokens_per_turn_max"])

    def test_opt_out_after_the_ask_aborts_and_dry_run_mode_only_pauses(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.config["mode"] = "dry-run"
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "asked")  # paused, nothing written
        self.assertEqual((self.handoff_bodies, self.notified), ([], []))
        self.config["mode"] = "enabled"
        self.config["opt_out"] = [{"conversation": "11111111", "reason": "PROD release"}]
        self.cycle(minutes=1)
        self.assertEqual(self.episode()["state"], "aborted")
        self.assertEqual(self.handoff_bodies, [])
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:aborted"])
        self.assertEqual(self.notified[0][self.notified[0].index("--severity") + 1], "info")

    def test_guard_appearing_mid_cycle_stops_before_the_write(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        calls = {"n": 0}

        def train():
            calls["n"] += 1
            return calls["n"] > 1  # the train shows up after the first check of this cycle
        self.cycle(minutes=10, train=train)
        self.assertEqual(self.handoff_bodies, [])
        self.assertEqual(self.episode()["state"], "handed_off")
        self.assertEqual(len(self.seen("paused")), 1)

    def test_busy_or_missing_binding_never_crashes_the_cycle(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.db_run("UPDATE session_bindings SET state='busy'")
        self.cycle(minutes=10)  # asked -> handed_off, the chat is running another turn
        self.assertEqual(self.episode()["state"], "handed_off")
        self.assertEqual(self.handoff_bodies, [])
        self.db_run("UPDATE session_bindings SET state='retired'")  # no deep binding at all
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "handed_off")
        self.assertEqual(self.seen("step_error"), [])
        self.db_run("UPDATE session_bindings SET state='ready'")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "verify")

    def test_one_failing_chat_does_not_stop_the_others(self):
        self.add_chat(CONV2, "Other", size=300 * MB, native="aaaaaaaa-123a-7fc3-91f1-bfb46e1f7ca9")
        real = health.Fresh.chat_block

        def broken(actor, state, conversation, chat, today):
            if conversation == CONV2:
                raise TypeError("boom")
            return real(actor, state, conversation, chat, today)
        health.Fresh.chat_block = broken
        try:
            self.cycle()
        finally:
            health.Fresh.chat_block = real
        self.assertEqual(self.seen("chat_error"), self.seen("chat_error")[:1])
        self.assertEqual(len(self.seen("chat_error")), 1)
        self.assertEqual(self.episode()["conversation"], CONV)

    def test_waiting_for_a_quiet_window_ends_in_failed_after_6_hours(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.db_run("UPDATE execution_windows SET state='active'")
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "handed_off")
        self.cycle(minutes=300)
        self.assertEqual(self.episode()["state"], "handed_off")
        self.cycle(minutes=65)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertIn("no quiet moment for 6 h", self.episode()["detail"])
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:failed"])
        self.config["max_in_flight"] = 1  # a failed episode no longer occupies the slot
        self.add_chat(CONV2, "Other", size=300 * MB, native="aaaaaaaa-123a-7fc3-91f1-bfb46e1f7ca9")
        self.db_run("UPDATE execution_windows SET state='closed'")
        self.cycle(minutes=1)
        self.assertEqual(self.episode()["conversation"], CONV2)

    def test_window_204_means_no_window_and_open_episode_blocks_its_own_chat(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.db_run("DELETE FROM execution_windows")
        original = FakeApi.call

        def call(api, method, path, body=None):
            if path.endswith("/window") and method == "GET":
                api.calls.append((method, path, body))
                return 204, None
            return original(api, method, path, body)
        FakeApi.call = call
        try:
            self.cycle(minutes=10)
        finally:
            FakeApi.call = original
        self.assertEqual(self.episode()["state"], "verify")

    def test_unclear_handoff_answer_uses_the_receipt_and_retries_at_most_three_times(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.handoff_status, self.handoff_commit = 0, True  # server committed, the answer was lost
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "verify")  # the receipt proved it
        self.assertEqual(len(self.handoff_bodies), 1)
        self.setUp()  # nothing committed: same key retried, then failed with an alert
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.handoff_status = 503
        for number in range(1, 3):
            self.cycle(minutes=10)
            self.assertEqual(self.episode()["state"], "handed_off", number)
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertEqual(len(self.handoff_bodies), 3)
        self.assertEqual(len({b["request_key"] for b in self.handoff_bodies}), 1)
        self.assertEqual(self.alerts(), ["chat-fresh-session:11111111:failed"])

    def stalled_timer_episode(self):
        self.db_run("INSERT INTO dormant_timers VALUES (?,?,?,?)", (TIMER, CONV, "enabled", int(self.now.timestamp() * 1000) + 3 * 3600_000))
        self.timers[TIMER] = {"state": "enabled", "controller_armed": True, "revision": 1, "instruction": "do it", "conversation_id": CONV}
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.cycle(minutes=10)
        self.run_first_turn()
        self.timers[TIMER]["controller_armed"] = False

    def test_failed_enable_after_disable_alerts_and_is_retried_every_cycle(self):
        self.stalled_timer_episode()
        self.enable_status = 500
        self.cycle(minutes=5)
        self.assertIn("chat-fresh-session:11111111:timer-aaaaaaaa", self.alerts())
        self.assertEqual(self.timers[TIMER]["state"], "disabled")
        self.assertEqual(self.episode()["state"], "verify")
        self.enable_status = 200
        self.cycle(minutes=5)
        self.assertEqual(self.timers[TIMER]["state"], "enabled")
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "done")

    def test_refused_disable_does_not_try_to_enable(self):
        self.stalled_timer_episode()
        self.disable_status = 409
        self.cycle(minutes=5)
        self.assertFalse([c for c in self.api.calls if c[1].endswith("/enable")])
        self.assertEqual(self.timers[TIMER]["state"], "enabled")

    def test_first_turn_failure_reports_timer_state(self):
        self.db_run("INSERT INTO dormant_timers VALUES (?,?,?,?)", (TIMER, CONV, "enabled", int(self.now.timestamp() * 1000) + 3 * 3600_000))
        self.timers[TIMER] = {"state": "enabled", "controller_armed": True, "revision": 1, "instruction": "x", "conversation_id": CONV}
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.post_status = 500
        self.timers_after = None
        original = FakeApi.call

        def call(api, method, path, body=None):
            if path.endswith("/provider-handoffs") and method == "POST":
                self.timers[TIMER]["controller_armed"] = False
            return original(api, method, path, body)
        FakeApi.call = call
        try:
            self.cycle(minutes=10)
        finally:
            FakeApi.call = original
        self.assertEqual(self.episode()["state"], "failed")
        self.assertIn("timers not armed: aaaaaaaa", self.episode()["detail"])

    def test_fifo_and_hard_linked_handover_files_are_refused_without_blocking(self):
        self.reach_asked()
        path = Path(self.episode()["handover_path"])
        os.mkfifo(path)
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")
        self.assertIn("not a regular file", self.episode()["detail"])
        self.setUp()
        self.reach_asked()
        path = self.write_handover("# Handover\n")
        os.link(path, self.root / "second-name")
        self.cycle(minutes=10)
        self.assertIn("hard-linked", self.episode()["detail"])

    def test_gitleaks_scans_the_exact_bytes_and_the_final_summary(self):
        self.reach_asked()
        self.write_handover("# Handover\nbytes \u00e4\n")
        self.cycle(minutes=10)
        self.assertEqual(self.gitleaks_seen[0], "# Handover\nbytes \u00e4\n".encode())
        self.assertEqual(self.gitleaks_seen[-1], self.handoff_bodies[0]["history_summary"].encode())

    def test_unclear_ask_post_continues_when_core_has_the_note(self):
        self.post_status, self.post_stored = 408, True
        self.cycle()
        self.assertEqual(self.episode()["state"], "asked")
        self.setUp()
        self.post_status = 500
        self.cycle()
        self.assertEqual(self.episode()["state"], "failed")

    def test_config_limits(self):
        path = self.root / "cfg.json"
        for bad in ({"summary_max_bytes": 20000}, {"notes_hours": ["25:99", "22:00"]}, {"ask_extra": [{"conversation": "34bffc7c"}]}):
            path.write_text(json.dumps(bad))
            with self.assertRaises(ValueError):
                health.load_config(path)

    # ---- re-check of f17bfa8: R1 (crash/409), R2 (DEFER anywhere), R3 (brake between ask and admission)
    def test_defer_line_anywhere_defers_but_prose_does_not(self):
        text = "# Handover notes\nChat: Radar\nDate: 2026-12-08\n\nHANDOFF-DEFER: PROD release running\n" + "Context.\n" * 60
        self.reach_asked()
        self.write_handover(text)
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "deferred")
        self.assertEqual(self.handoff_bodies, [])

    def test_brake_between_ask_post_and_admission_keeps_the_ask_and_never_asks_twice(self):
        original = FakeApi.call

        def call(api, method, path, body=None):
            result = original(api, method, path, body)
            if path.endswith("/messages") and method == "POST":
                self.hold.write_text("")  # a hold appears right after the note was accepted
            return result
        FakeApi.call = call
        try:
            self.cycle()
        finally:
            FakeApi.call = original
        self.assertEqual(self.episode()["state"], "ask_posted")
        self.assertEqual(self.db_one("SELECT count(*) FROM messages WHERE request_key LIKE 'chat-fresh-session-ask-%'")[0], 1)
        self.assertFalse([c for c in self.api.calls if c[1].endswith("/window") and c[0] == "POST"])
        self.cycle(minutes=5)  # hold still there: paused, nothing new
        self.assertEqual(self.episode()["state"], "ask_posted")
        self.hold.unlink()
        self.db_run("UPDATE reasoning_inbox SET state='consumed'")
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "asked")
        self.cycle(minutes=5)
        self.assertEqual(len(self.state()["episodes"]), 1)
        self.assertEqual(self.db_one("SELECT count(*) FROM messages WHERE request_key LIKE 'chat-fresh-session-ask-%'")[0], 1)

    def crash_after_commit(self):
        original = FakeApi.call

        def call(api, method, path, body=None):
            result = original(api, method, path, body)
            if path.endswith("/provider-handoffs") and method == "POST":
                raise RuntimeError("process killed after Core committed")
            return result
        FakeApi.call = call
        try:
            self.cycle(minutes=10)
        finally:
            FakeApi.call = original

    def test_crash_after_a_committed_handoff_continues_via_the_receipt(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.crash_after_commit()
        self.assertEqual(self.episode()["state"], "handed_off")
        self.assertTrue(self.episode()["handoff_posting"])
        self.cycle(minutes=5)
        self.assertEqual(len(self.handoff_bodies), 1)  # no second POST
        self.assertEqual(self.episode()["state"], "verify")
        self.assertTrue(any(c[2] and "first" in str(c[2].get("client_message_id", "")) for c in self.api.calls))

    def test_crash_with_missing_receipt_uses_provider_generation_and_409_is_not_a_failure(self):
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.no_receipt = True
        self.crash_after_commit()
        self.cycle(minutes=5)
        self.assertEqual(self.episode()["state"], "verify")  # provider_generation went up
        self.setUp()
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.no_receipt, self.handoff_commit, self.handoff_status = True, True, 409
        self.cycle(minutes=10)  # the same key answered 409 although Core did commit
        self.assertEqual(self.episode()["state"], "verify")
        self.setUp()  # a genuine 409 (nothing changed) still fails
        self.reach_asked()
        self.write_handover("# Handover\n")
        self.handoff_status = 409
        self.cycle(minutes=10)
        self.assertEqual(self.episode()["state"], "failed")

    def test_config_caps_ask_extra_length(self):
        path = self.root / "cfg.json"
        path.write_text(json.dumps({"ask_extra": [{"conversation": "34bffc7c", "text": "x" * 501}]}))
        with self.assertRaises(ValueError):
            health.load_config(path)


CLAUDE_ID = "abcdef12-1234-1234-1234-123456789abc"

if __name__ == "__main__":
    unittest.main()
