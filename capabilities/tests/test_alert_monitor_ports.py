"""Replay the capability policies against pinned Host sources and recorded output."""
import argparse
from contextlib import redirect_stdout, redirect_stderr
from datetime import datetime, timezone
import hashlib
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from io import StringIO
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from types import ModuleType, SimpleNamespace
import unittest
from unittest.mock import patch
from uuid import UUID

CAPS = Path(__file__).resolve().parents[1]
HOST = os.environ.get("ORKESTR_PARITY_HOST_CHECKOUT")
NOW = 1_800_000_000
DAY = 86400
CHAT = str(UUID(int=1))
EVENT = str(UUID(int=2))
RUN = str(UUID(int=3))
SECOND = str(UUID(int=4))
GROUP = "d" * 64
COMMAND = "/usr/local/bin/orkestr-notify"


def wire(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def local(package, module):
    return CAPS / f"platform.{package}" / "bin" / f"{module}.py"


def load(path):
    loader = SourceFileLoader(path.stem, str(path))
    module = module_from_spec(spec_from_loader(loader.name, loader))
    loader.exec_module(module)
    return module


def load_source(package, module, oracle, **imports):
    candidate = local(package, module)
    with patch.dict(sys.modules, imports):
        if not oracle:
            return load(candidate)
        pins = json.loads((candidate.parents[1] / "source-pins.json").read_text())
        pin = next(row for row in pins["files"] if row["path"] == f"bin/{candidate.name}")
        ref = f'{pin["source_commit"]}:{pin["source_path"]}'
        body = subprocess.check_output(["git", "-C", HOST, "show", ref])
        if hashlib.sha256(body).hexdigest() != pin["source_sha256"]:
            raise AssertionError("Pinned Host oracle hash mismatch")
        namespace = ModuleType(module)
        namespace.__file__ = str(candidate)
        with patch.object(sys, "path", sys.path.copy()):
            exec(compile(body, pin["source_path"], "exec"), namespace.__dict__)
        return namespace


def files(root, pattern):
    return {path.relative_to(root).as_posix(): path.read_text() for path in sorted(root.glob(pattern))}


def notice_sink(effects, file_argument=False):
    def notify(args, **_):
        if file_argument:
            args = [Path(arg).name if index and args[index-1] == "--evidence" else arg
                    for index, arg in enumerate(args)]
        # The executable selection is I/O. Compare the notice argument bytes.
        effects.append(args[1:])
        return subprocess.CompletedProcess(args, 0, stdout="queued")
    return notify


class Clock:
    def __init__(self):
        self.now = NOW

    def time(self):
        return self.now

    def time_ns(self):
        return self.now * 1_000_000_000

    def __getattr__(self, name):
        return getattr(time, name)

    def datetime(self):
        clock = self

        class Frozen(datetime):
            @classmethod
            def now(cls, tz=None):
                return cls.fromtimestamp(clock.now, tz)

        return Frozen


def timer_trace(oracle, root):
    timer = load_source("timer-stall-watch", "timer_policy", oracle)
    state = root / "state.json"
    db = root / "fixture.sqlite3"
    effects = []
    notify = notice_sink(effects)
    shift = 3_600_000
    now = NOW * 1000
    schedule = json.dumps(["interval", shift])
    rows = [(f"fixture-{index}", 1, f"chat-{index}", schedule, 0, True, None, None, "[]", None)
            for index in range(7)]
    pause = (CHAT, "Fixture paused chat", 4102444800000, now, 1)
    if oracle:
        with sqlite3.connect(db) as con:
            con.executescript("""
                CREATE TABLE dormant_timers(owner_id,namespace,generation,conversation_id,schedule_json,next_due_ms,state);
                CREATE TABLE durable_timer_authorities(owner_id,namespace,generation,conversation_id,stop_sequence);
                CREATE TABLE tracker_scan_authorities(owner_id,namespace,generation,conversation_id,stop_sequence);
                CREATE TABLE production_stop_boundaries(owner_id,conversation_id,event_id);
                CREATE TABLE production_cancellations(event_id,request_key,request_revision);
                CREATE TABLE events(id,sequence);
                CREATE TABLE conversation_timer_pauses(owner_id,conversation_id,pause_until_ms,updated_ms);
                CREATE TABLE timer_policies(owner_id,namespace,pause_until_ms,skip_dates_json,skip_timezone);
                CREATE TABLE conversation_directory(conversation_id,row_sequence,name);
            """)
    results = []
    for offset, stalled in [(0, 7), (1, 7), (13, 7), (14, 0), (15, 1), (25, 1)]:
        moment = now + offset * shift
        selected = rows[:stalled]
        if oracle:
            with sqlite3.connect(db) as con:
                con.execute("DELETE FROM dormant_timers")
                con.executemany("INSERT INTO dormant_timers VALUES('fixture',?,?,?,?,?,'enabled')",
                                [(ns, gen, chat, sched, due) for ns, gen, chat, sched, due, *_ in selected]
                                + [("pause", 1, CHAT, schedule, 0)])
                con.execute("DELETE FROM durable_timer_authorities")
                con.executemany("INSERT INTO durable_timer_authorities VALUES('fixture',?,?,?,0)",
                                [(ns, gen, chat) for ns, gen, chat, *_ in selected])
                con.execute("DELETE FROM conversation_timer_pauses")
                con.execute("INSERT INTO conversation_timer_pauses VALUES('fixture',?,?,?)",
                            (pause[0], pause[2], pause[3]))
                con.execute("DELETE FROM conversation_directory")
                con.execute("INSERT INTO conversation_directory VALUES(?,1,?)", (pause[0], pause[1]))
            counts, sent, failed = timer.run(str(db), str(state), False, moment, notify)
        else:
            observed = selected + [("pause", 1, CHAT, schedule, 0, False, pause[2], None, "[]", None)]
            stalled_rows, counts = timer.evaluate(observed, moment)
            counts["long_pauses"] = 1
            sent, failed = timer.reconcile(stalled_rows, [pause], str(state), moment, notify)
        results.append([counts, sent, failed, state.read_text()])
    assert [row[1] for row in results] == [1, 0, 1, 0, 1, 0]
    assert sum("v2-timer-long-pause:" + CHAT in call for call in effects) == 2
    assert sum("v2-timer-stall:many" in call for call in effects) == 2
    return [results, effects]


def session_trace(oracle, root):
    session = load_source("chat-session-health", "session_policy", oracle)
    clock = Clock()
    session.datetime = clock.datetime()
    state = root / "state.json"
    effects = []
    reviews = []
    chat = dict(name="Fixture chat", last_success=RUN, latest_failure=(EVENT, "2027-01-15T07:58:00Z"),
                streak=3, largest=(500_000_001, "/fixture/session.jsonl"))
    notify = notice_sink(effects)
    for changes in ({}, {}, {"last_success": SECOND}, {"streak": 0, "largest": None}, {}):
        clock.now += 60
        with redirect_stdout(StringIO()):
            result = session.check({CHAT: {**chat, **changes}}, session.load_state(state), state,
                                   500_000_000, run=notify)
        reviews.append([result, state.read_text().replace(COMMAND, "orkestr-notify")])
    assert len(effects) == 5
    assert reviews[3][1] == '{"episodes": {}, "paths": {}}\n'
    return [reviews, effects]


def audit_inputs(now):
    row = dict(key=f"{CHAT}:{EVENT}", binding=CHAT, public_id=EVENT, remote_id="fixture-native-input",
               arrived_at=NOW - 1800, author_key="fixture-author", addressed_to_bot=False,
               honor_no_reply=True, same_author_followup=False)
    return [
        row,
        {**row, "key": CHAT + ":slow", "proof": {"verified": True, "delivered_at": now - 60}},
        {**row, "key": CHAT + ":quiet", "no_reply": True, "proof": {"silent_verified": True}},
        {**row, "key": CHAT + ":active", "deep_run_live": True, "last_deep_progress_signal_at": now - 60},
        {**row, "key": CHAT + ":coordinator", "awaiting_coordinator": True},
    ]


def audit(rows, errors=()):
    return {"at": "2027-01-15T08:00:00Z", "since": "2027-01-14T08:00:00Z",
            "records": rows, "totals": {}, "source_errors": list(errors), "source_pending": []}


def slo_trace(oracle, root):
    imports = {"lost_inputs": ModuleType("lost_inputs"),
               "coordinator_receipts": SimpleNamespace(
                   coordinator_handoffs=None, coordinator_post_proof=None, coordinator_post_times=None,
                   coordinator_posts=None, post_receipt=None)}
    imports["lost_inputs"].local_reply_times = imports["lost_inputs"].refusal_of = None
    verdict = load_source("delivery-slo", "delivery_verdict", oracle, **imports)
    slo = load_source("delivery-slo", "slo_policy", oracle,
                      delivery_evidence=SimpleNamespace(collect=None))
    clock = Clock()
    slo.datetime = clock.datetime()
    effects = []
    initial = wire(audit([]))
    (root / "backlog-24h.json").write_bytes(initial)
    config = dict(enabled=True, approval_entry="fixture", audit_since=NOW-DAY,
                  activation_at="fixture", acknowledged_audit_sha256=hashlib.sha256(initial).hexdigest())
    context = root / "config.json"
    context.write_bytes(wire(config))
    def notify(message, wake=True):
        effects.append([wake, message])

    traces = []
    for offset, scenario in [(0, "missing"), (300, "missing"), (4000, "aged"), (5000, "source"),
                             (6000, "restored"), (6000 + 7 * DAY, "clean")]:
        clock.now = NOW + offset
        records = audit_inputs(clock.now)
        if scenario in ("source", "restored", "clean"):
            records[0]["proof"] = {"verified": True, "delivered_at": NOW - 1770}
        if scenario in ("aged", "source", "restored", "clean"):
            # Other fixture inputs leave the audit window once their initial verdict is tested.
            records = records[:1]
        errors = [{"binding": "fixture"}] if scenario == "source" else []
        report = audit([verdict.evaluate(row, clock.now) for row in records], errors)
        if oracle:
            slo.ROOT = root
            slo.time = clock
            slo.notify = notify
            slo.collect = lambda *_: report
            with patch.object(sys, "argv", ["delivery_slo", "--config", str(context)]), \
                    patch.object(slo, "os", SimpleNamespace(**{**vars(os), "geteuid": lambda: 0, "umask": lambda _: 0})), \
                    redirect_stdout(StringIO()):
                slo.main()
        else:
            slo.reconcile_audit(root, config, report, clock.now, notify)
        traces.append(files(root, "*daily-*.json") | files(root, "latest.json") | files(root, "state.json"))
    assert [wake for wake, _ in effects if wake] == [True, True]
    assert json.loads(traces[-1]["latest.json"])["summary"]["seven_clean_days_proven"] is True
    return [traces, effects]


def latency_trace(oracle, root):
    lost = load_source("latency-report", "lost_inputs", oracle)
    report = load_source("latency-report", "latency_policy", oracle, lost_inputs=lost,
                         delivery_evidence=SimpleNamespace())
    rows = [
        dict(binding=CHAT, remote_id="input-a", arrived_at=NOW-600, status="delivered_on_time",
             latency_seconds=84, author_key="fixture", public_id=EVENT, evidence={"delivered_at": NOW-516}),
        dict(binding=CHAT, remote_id="input-b", arrived_at=NOW-1200, status="own_deep_failed",
             author_key="fixture", public_id=SECOND, evidence={},
             refusal={"reason": "window_setup_failed", "notice": "delivered", "notice_at": NOW-1100}),
        dict(binding=CHAT, remote_id="input-c", arrived_at=NOW-200, status="awaiting_verified_final",
             author_key="fixture", public_id=RUN, evidence={}),
    ]
    observed = audit(rows)
    fast, alias, names = {"input-a": NOW-585}, {"input-c": "input-a"}, {CHAT: "Fixture chat"}
    coordinator = {CHAT: [NOW-35]}
    effects = []
    notify = notice_sink(effects, file_argument=True)
    since = NOW-DAY
    if oracle:
        report.OUT_DIR = root
        report.capture_fast_receipts = lambda: (fast, alias)
        report.delivery_evidence.collect = lambda *_: observed
        report.chat_names = lambda *_: names
        report.coordinator_answers = lambda *_: coordinator
        report.pwd = SimpleNamespace(getpwnam=lambda _: SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid()))
        report.os = SimpleNamespace(**{**vars(os), "geteuid": lambda: 0, "chown": lambda *_: None, "umask": lambda _: 0})
        report.subprocess = SimpleNamespace(run=notify)
        config = root / "config.json"
        config.write_text("{}")
        with patch.object(sys, "argv", ["latency_report", "--now", str(NOW), "--config", str(config)]), redirect_stdout(StringIO()):
            report.main()
    else:
        text = report.render_report(observed, fast, alias, names, NOW, since, coordinator)
        report.publish_report(root, NOW, *text, notify)
    assert len(effects) == 1 and "--report" in effects[0]
    return [files(root, "*.md"), effects]


def window_trace(oracle, root):
    store = load_source("window-queue-watch", "settlement_store", oracle)
    imports = {
        "settlement_store": store, "retained_core": SimpleNamespace(snapshot=None),
        "handback_audit": SimpleNamespace(classify=None), "callback_evidence": SimpleNamespace(Evidence=None, decode=None),
        "queue_observation": SimpleNamespace(journal=None, observe=None, LIMIT=128),
    }
    queue = load_source("window-queue-watch", "queue_policy", oracle, **imports)
    clock = Clock()
    effects = []
    notify = notice_sink(effects)
    reviews = []
    state = root / "state.json"
    peer = {"owner_id": CHAT, "release": "fixture"}
    withdrawn = dict(kind="withdrawn", conversation=CHAT, event=EVENT, cause="input_unavailable")
    deferred = dict(kind="deferred", conversation=CHAT, event=SECOND, cause="admission_refused")
    for offset, items, verdict, gap in [(0, [], "pending", False), (60, [withdrawn, deferred], "pending", False),
                                         (120, [withdrawn], "pending", False), (181, [withdrawn], "warning", True),
                                         (240, [withdrawn], "settled", False), (300, [withdrawn], "settled", False)]:
        clock.now = NOW + offset
        decisions = {EVENT: dict(trusted_internal=True, group=GROUP, classification=verdict,
                                 event=EVENT, conversation_label="Fixture chat")}
        kinds = {SECOND: "human"}
        def journal(_runner, state):
            return {"items": list(items), "cursor": f"fixture-{offset}", "stamp": clock.now, "gap": gap}

        if oracle:
            class Read:
                def __enter__(self):
                    return self, peer

                def __exit__(self, *_):
                    pass

                def execute(self, *_):
                    return self

                def fetchall(self):
                    return [(CHAT, EVENT, "input_unavailable")]

            queue.observe = lambda *_: []
            queue.input_kinds = lambda *_: kinds
            queue.stale_handbacks = lambda *_: {}
            queue.read_handbacks = lambda *_: set()
            result = queue.check(state, notify, clock.time, source=Read, auditor=lambda *_args, **_kw: decisions,
                                 journal_reader=journal)
        else:
            def collect(_state, _seen, rows, selected, _path):
                if selected:
                    rows = [*rows, withdrawn]
                unique = {item["kind"] + ":" + item["event"]: item for item in rows}
                pending = [row for row in unique.values() if not store.completed(state, row["event"])]
                return pending, decisions, kinds, {}, set(), peer
            result = queue.check(state, notify, collect, journal, clock=clock.time)
        reviews.append([result, files(root, "**/*.json")])
    assert len(effects) == 4
    assert store.completed(state, EVENT)
    return [reviews, effects]


def router_trace(oracle, root):
    clock = Clock()
    effects = []
    provenance = SimpleNamespace(DB=root / "cases.sqlite3")
    provenance.DIR = root
    provenance.connect = lambda write=True: sqlite3.connect(provenance.DB)
    provenance.now_iso = lambda: datetime.fromtimestamp(clock.now, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    provenance.scrub = lambda text, limit: text[:limit] if text else None
    provenance.gather = lambda *_: {"unit": "fixture.service"}
    provenance.resolve = lambda *_args, **_kw: {"producer": "fixture"}
    provenance.update = lambda *args, **kw: effects.append(["update", args, kw])
    provenance.stanza = lambda value: value
    provenance.add_delivery = lambda *args: effects.append(["receipt", args])
    refs = iter(range(1, 100))
    provenance.new_ref = lambda _: f"p-{next(refs):08x}"

    def record(*args, **kw):
        ref = kw.get("ref") or provenance.new_ref(None)
        effects.append(["record", args, kw, ref])
        return ref

    provenance.record = record
    post = load_source("owner-notify", "post_policy", oracle, provenance_ledger=provenance)
    policy = post if oracle else post.PostPolicy(root, provenance, [], sqlite3.connect)
    router = load_source("owner-notify", "router", oracle)
    router.datetime = clock.datetime()
    router.time = post.time = clock
    names = iter(range(1, 100))
    router.uuid = SimpleNamespace(uuid4=lambda: SimpleNamespace(hex=f"{next(names):08x}"))
    classes = [dict(name="fixture-class", title="Fixture class", mask=[[r"\d+", "N"]],
                    escalate=dict(count=2, window_s=600, cooldown_s=600, title="Escalation", impact="Review needed"))]
    core_outcomes = iter([(False, "fixture unavailable"), (None, "route v1"), (True, "ok v2 fixture-post")])
    whatsapp_outcomes = iter([(False, "fixture refused"), (True, "sent fixture-receipt")])
    outcomes = iter([1])

    def core(text, _conf, items):
        outcome = next(core_outcomes)
        effects.append(["core", text, [item.get("prov_ref") for item in items]])
        return outcome

    def whatsapp(text, _conf):
        effects.append(["whatsapp", text])
        return next(whatsapp_outcomes)

    def email(subject, body, _conf):
        effects.append(["email", subject, body])
        returncode = next(outcomes)
        return returncode == 0, f"email rc={returncode}"

    if oracle:
        router.prov = lambda: provenance
        router.policy = lambda: policy
        router.load_classes = lambda: classes
        router.send_v2 = core
        router.send_whatsapp = whatsapp
        router.LIB, router.STATE, router.SPOOL, router.RETRY, router.LOCK, router.LOG = (
            root, root / "state.json", root / "spool", root / "retry", root / "lock", root / "log.jsonl")
        def mail_runner(argv, **_):
            ok, _detail = email(argv[argv.index("--subject") + 1], argv[argv.index("--body") + 1], {})
            return SimpleNamespace(returncode=0 if ok else 1)
        router.subprocess = SimpleNamespace(run=mail_runner)
    else:
        router = router.Router(root, classes, provenance, policy, provenance.gather(),
                               SimpleNamespace(core=core, whatsapp=whatsapp, email=email))

    conf = {"emailTo": "fixture@example.test"}
    events = [
        ("open", "warn", "Fixture warning", "immediate"),
        ("open", "warn", "Fixture warning", "immediate"),
        ("class-a", "warn", "Fixture class 9", None),
        ("class-b", "warn", "Fixture class 8", None),
        ("drop", "warn", "Fixture transient", "immediate"),
        ("drop", "ok", "Fixture transient", "immediate"),
    ]
    notices = []
    for key, severity, title, route in events:
        clock.now += 60
        args = argparse.Namespace(key=key, severity=severity, title=title, route=route, body="Full fixture",
                                  summary="Fixture summary", link="", email_subject="", impact=None, action=None,
                                  evidence=[], report=False)
        notices.append(router.enqueue(args, conf))
    assert "cooldown" in notices[1]
    assert "digest" in notices[2] and "digest" in notices[3]
    assert router.flush(conf, 0, False) == 1
    assert router.flush(conf, 0, True) == 0
    digest = policy.pending_digest()
    assert digest[0]["count"] == 2
    digest_text = post.render_digest(digest, clock.now)
    effects.append(["digest", digest_text])
    policy.mark_digest_sent(digest, "p-ffffffff")
    assert policy.pending_digest() == []
    clock.now += 60
    args = argparse.Namespace(key="open", severity="crit", title="Escalated warning", route="immediate",
                              body="", summary="Reviewed fixture", link="", email_subject="", evidence=[])
    notices.append(router.enqueue(args, conf))
    assert router.flush(conf, 0, False) == 0
    assert [row[0] for row in effects if row[0] in ("core", "whatsapp", "email")] == [
        "core", "whatsapp", "email", "core", "whatsapp", "core"]
    assert "2 alerts" in next(row[1] for row in effects if row[0] == "core")
    with sqlite3.connect(provenance.DB) as db:
        cases = db.execute("SELECT case_id,title,state,dup_count FROM cases ORDER BY n").fetchall()
        links = db.execute("SELECT * FROM case_refs ORDER BY case_id, ref").fetchall()
    return [notices, effects, files(root, "state.json"), cases, links]


TRACES = {
    "owner-notify": router_trace,
    "delivery-slo": slo_trace,
    "latency-report": latency_trace,
    "chat-session-health": session_trace,
    "window-queue-watch": window_trace,
    "timer-stall-watch": timer_trace,
}

# Canonical digests of the synthetic Host replays. The optional private checkout
# verifies the full bytes and also detects drift in the original pinned inputs.
RECORDED = {
    "owner-notify": "197673324961bb41a4fef35289597fac8f05a81205d33ca1a9e4df04757975d1",
    "delivery-slo": "e9816b4a3b9b3522bbc3f4401a7d95dcd94df007421734608f9490bef4279918",
    "latency-report": "d50b2fbf184c3a7010b4e527eca768d03c8b476feb481d5af26981fecb78ff3d",
    "chat-session-health": "bbfdc2b4bd8ae5056e4359a1fc7a2b0f0a351947244a3698ae214602b6f245ab",
    "window-queue-watch": "d5ba3539b64bc34c63beabfa0a23b610c3d2f682549733044115457f90e74cd2",
    "timer-stall-watch": "dc3c9319e64fc097b29fb365801129e36469623397f315b87c14966919163eb6",
}


class MonitorPorts(unittest.TestCase):
    def test_recorded_legacy_effects_and_state(self):
        for name, replay in TRACES.items():
            with self.subTest(capability=name), TemporaryDirectory() as work, patch.dict(
                os.environ, {"ORKESTR_NOTIFY_EMAIL_DRY_RUN": "0"}
            ), redirect_stderr(StringIO()):
                current = wire(replay(False, Path(work)))
                self.assertEqual(hashlib.sha256(current).hexdigest(), RECORDED[name])

    def test_scheduled_timer_uses_the_host_seeded_episode(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            now_ms = NOW * 1000
            state = root / 'state.json'
            carried = {'fixture-stall:1': now_ms - 1000}
            state.write_text(json.dumps(carried))
            calls = []
            with patch.dict(sys.modules, {'core_read': SimpleNamespace(ReadRefused=ValueError, pages=None),
                                          'owner_notice': SimpleNamespace(submit=notice_sink(calls)),
                                          'timer_policy': load(local('timer-stall-watch', 'timer_policy'))}):
                watch = load(CAPS / 'platform.timer-stall-watch/bin/watch')
            observation = dict(stalled=[dict(namespace='fixture-stall', generation=1, reason='due')],
                               counts={}, long_pauses=[])
            run = watch.run
            with patch.object(watch, 'STATE', root / watch.STATE.name), \
                    patch.object(watch, 'report', return_value=observation), \
                    patch.object(sys, 'argv', ['watch']), redirect_stdout(StringIO()) as output, \
                    patch.object(watch, 'run', side_effect=lambda path: run(path, clock=lambda: now_ms * 1_000_000)):
                self.assertEqual(watch.main(), 0)
            self.assertEqual(json.loads(output.getvalue())['sent'], 0)
            self.assertEqual(calls, [])
            self.assertEqual(json.loads(state.read_bytes()), carried)
            self.assertFalse((root / 'timer-episodes.json').exists())

    @unittest.skipUnless(HOST, "pinned private Host Git checkout required")
    def test_differential_against_pinned_legacy(self):
        for name, replay in TRACES.items():
            with self.subTest(capability=name), TemporaryDirectory() as legacy, TemporaryDirectory() as current, \
                    patch.dict(os.environ, {"ORKESTR_NOTIFY_EMAIL_DRY_RUN": "0"}), redirect_stderr(StringIO()):
                old = wire(replay(True, Path(legacy)))
                new = wire(replay(False, Path(current)))
                self.assertEqual(old, new)
                self.assertEqual(hashlib.sha256(old).hexdigest(), RECORDED[name])


if __name__ == "__main__":
    unittest.main()
