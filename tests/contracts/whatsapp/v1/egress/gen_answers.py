"""Freeze the pinned adapter's accepted-answer decisions for Core's parity tests.

Drives the real `Worker.discover_web`, `drive_web` (with `drive_web_one` and
`web_answer`), `thread_ask_relay.discover`, `discover_timers` and the final
export path of `Worker.observe` (acceptance adoption, `timer_final`,
`render_final`, reply-file markers, Needs you, `Ledger.complete`) against a
stub Core client that answers from a script, with an injected clock. Each
step records the script, what `Ledger.listing()` hands V1 afterwards, the
watches dropped and the acceptance requested. Core replays the same scripts
through its observer and must decide the same.

The in-run and recovery side paths of `observe` (questions, progress,
heartbeats, deadline continuation, terminal-run recovery, orphan refusal)
belong to other slices and are stubbed; a terminal run is recorded as handed
over (`deep_<phase>`). `--check` fails on any byte difference. Run with
`PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import contextlib
import copy
import io
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
import types
from unittest.mock import patch
from urllib.parse import parse_qsl, urlsplit

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path, help="installed release root holding v2/compat/v1_runtime")
parser.add_argument("--check", action="store_true")
parser.add_argument("--tmp-dir", type=Path, default=None, help="parent directory for the temporary ledgers")
args = parser.parse_args()
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import worker as worker_module  # noqa: E402
from v2.compat.v1_runtime import reply_files, thread_ask_relay  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402
from v2.compat.v1_runtime.rust_client import ClientError, RustClient  # noqa: E402

FIXTURE = Path(__file__).with_name("answers.json")
CONV = "c0a0c0a0-0000-4000-8000-000000000001"
OWNER = "0a0a0a0a-0000-4000-8000-000000000001"
SCOPE = {"public_thread_id": "thread-fixture", "chat_id": "120363000000000001@g.us",
         "account_id": "account-fixture", "remote_thread_id": "11111111-2222-4333-8444-555555555555"}
GOALS = "Goal 1: Ship the fixture · Open: 2 tasks"
NEEDS_YOU = {"text": "—\n*Needs you here (1)*\n1 · Approve the synthetic plan", "items": [{"n": 1}],
             "work": "—\n*This thread*\n\U0001f535 Working · Synthetic task"}
MARKER = ("[orkestr-attachment manifest=0b0b0b0b-0000-4000-8000-000000000001 "
          "reference=0b0b0b0b-0000-4000-8000-000000000002 name=\"plan.pdf\"]")
DEEP_TERMINAL = worker_module.DEEP_TERMINAL_PHASES


def uid(prefix, n):
    return "%s-0000-4000-8000-%012d" % (prefix, n)


def canonical(method, route, body=None):
    parts = urlsplit(route)
    key = "%s %s" % (method, parts.path)
    query = sorted(parse_qsl(parts.query, keep_blank_values=True))
    if query:
        key += "?" + "&".join("%s=%s" % pair for pair in query)
    if body is not None:
        key += " " + json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return key


class Stub:
    """Core as the worker reads it, answering from the current step's script."""

    def __init__(self):
        self.conversation, self.owner = CONV, OWNER
        self.features = {"whatsapp_needs_you_v1"}
        self.script, self.journal, self.log = {}, [], []

    def _entry(self, key):
        entry = self.script.get(key)
        if entry is None and " " in key[key.index(" ") + 1:]:
            entry = self.script.get(key[:key.index(" ", key.index(" ") + 1)] + " *")
        if isinstance(entry, list):
            entry = entry.pop(0) if len(entry) > 1 else entry[0]
        return entry

    def request(self, method, route, body=None, allowed=(200,)):
        key = canonical(method, route, body)
        self.log.append(key)
        entry = self._entry(key)
        if entry is None:
            raise ClientError("transport_failed")
        status = entry.get("status", 200)
        if status not in allowed:
            raise ClientError("unexpected_status", status)
        return status, copy.deepcopy(entry.get("body"))

    def read_events(self, after, maximum=100, timeout_s=None):
        return [copy.deepcopy(e) for e in self.journal if e["sequence"] > after][:maximum]

    matching_run_ids = RustClient.matching_run_ids


class Clock:
    def __init__(self):
        self.now = 1_800_000_000.0

    def time(self):
        return self.now

    def monotonic(self):
        return self.now


class GoalCache:
    def line(self, rewrite):
        return rewrite(GOALS)


def event(sequence, message, kind="message_accepted", run=None, source=None, schema=8):
    """A journal envelope: the message's own acceptance, or a run observation."""
    value = {"sequence": sequence, "owner_id": OWNER, "aggregate_id": CONV, "schema_version": schema,
             "event_id": uid("e0e0e0e0", sequence)}
    if kind == "message_accepted":
        value["payload_ref_or_safe_payload"] = {"kind": "message_accepted", "message_id": message}
    else:
        value.update(source_message_id=source[0], source_event_id=source[1])
        value["payload_ref_or_safe_payload"] = {"kind": "provider_observed", "run_id": run}
    return value


def status(run, phase, payload=None, failure=None, revision=3, completion=None):
    value = {"run_id": run, "phase": phase, "revision": revision,
             "models": {"provider": "codex", "actual_model": "gpt-6.1-sol", "actual_reasoning_effort": "high"}}
    if payload:
        value["progress"] = {"payload_id": payload}
    if failure:
        value["failure"] = {"class": failure}
    if completion:
        value["acceptance_candidate"] = {"run_id": run, "completion_event_id": completion}
    return value


def accepted(run, payload, after, n=1, removed=False):
    return {"status": 200, "body": {"results": [{
        "run_id": run, "payload_id": payload, "payload_removed": removed, "acceptance_sequence": after + 5,
        "acceptance_event_id": uid("acce0000", n), "completion_event_id": uid("c0de0000", n)}],
        "next_after_sequence": None}}


def payload(run, payload_id, text):
    return {"status": 200, "body": {"run_id": run, "payload_id": payload_id, "text": text}}


def render(text, out=None):
    if out is None:
        out = {"outcome": "deliver", "text": text, "settings_revision": 1}
    return ("POST /settings/render " + json.dumps({"text": text}, sort_keys=True, separators=(",", ":"),
                                                  ensure_ascii=False), {"status": 200, "body": out})


def snapshot_row(sequence, message, text, origin="web", actor="owner", **extra):
    return dict({"sequence": sequence, "message_id": message, "text": text, "origin": origin,
                 "actor_kind": actor}, **extra)


def snapshot(after, rows, limit=50):
    return ("GET ?after=%d&limit=%d" % (after, limit),
            {"status": 200, "body": {"messages": rows, "last_sequence": max([after] + [r["sequence"] for r in rows]),
                                     "next_cursor": None}})


FOOTER = ("POST /ledger/whatsapp-footer *", {"status": 200, "body": {"footer": NEEDS_YOU}})
NO_FOOTER = ("POST /ledger/whatsapp-footer *", {"status": 200, "body": {"footer": None}})


class Case:
    def __init__(self, directory, name, attachments=False, scrub_paths=True, routine=False, switched=10, progress_updates=False):
        self.name = name
        self.policy = {"attachments": attachments, "scrub_paths": scrub_paths, "routine": routine,
                       "goals_line": GOALS if routine else None, "switched_sequence": switched}
        path = Path(directory) / ("ledger-%s.sqlite3" % re.sub("[^a-z0-9]", "-", name))
        self.ledger = Ledger(path, SCOPE)
        self.ledger.scrub_paths = scrub_paths
        self.ledger.goal_footer = routine
        self.ledger.goal_footer_cache = GoalCache() if routine else None
        self.client = Stub()
        self.worker = worker_module.Worker(self.client, self.ledger)
        self.worker.attachments = attachments
        self.worker.progress_updates = progress_updates
        if progress_updates:
            self.policy["progress_updates"] = True
        self.ledger.set_web_cursor(switched)
        self.ledger.set_timer_cursor(switched)
        with self.ledger.connect() as db:
            db.execute("INSERT INTO ledger_meta VALUES (?,?)", (thread_ask_relay.CURSOR_KEY, str(switched)))
        self.inputs = []  # remote IDs observed through the final path
        self.whatsapp = []  # rows the Core view lists as WhatsApp inputs
        self.seen = set()
        self.steps = []

    def person(self, message, event_id, sequence, text, observed_ms):
        data, _ = self.ledger.enqueue({"publicMessageId": "wa-" + message, "text": text,
                                       "publicThreadId": SCOPE["public_thread_id"], "chatId": SCOPE["chat_id"],
                                       "accountId": SCOPE["account_id"]},
                                      author={"role": "owner", "id": "owner-1", "label": "Owner"})
        data.update(intake={"status": "accepted", "message_id": message, "event_id": event_id, "sequence": sequence},
                    cursor=sequence - 1, window={"window_id": uid("f0f0f0f0", 1)}, execution_mode="single",
                    phase="running")
        self.ledger.save(data)
        self.inputs.append(data["remote_id"])
        self.whatsapp.append({"message_id": message, "event_id": event_id, "sequence": sequence,
                              "observed_at_ms": observed_ms, "provider_message_id": "wamid-" + message[:8],
                              "author_role": "owner", "author_label": "Owner", "participant_id": "owner-1",
                              "expects_media": False})

    def step(self, now, script, journal, ops):
        clock.now = now
        self.client.script = copy.deepcopy(dict(script))
        self.client.script["GET /whatsapp-inputs?after_sequence=%d&limit=50" % self.policy["switched_sequence"]] = {
            "status": 200, "body": {"inputs": self.whatsapp}}
        self.client.script["GET /whatsapp-inputs?after_sequence=%d&limit=500" % self.policy["switched_sequence"]] = {
            "status": 200, "body": {"inputs": self.whatsapp}}
        if self.whatsapp:
            last = self.whatsapp[-1]["sequence"]
            self.client.script["GET /whatsapp-inputs?after_sequence=%d&limit=50" % last] = {
                "status": 200, "body": {"inputs": []}}
        recorded = copy.deepcopy(self.client.script)
        self.client.journal = journal
        self.client.log = []
        decisions.clear()
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            for op in ops:
                try:
                    if op == "inputs":
                        self.observe_all(lambda d: d.get("origin") is None)
                    elif op == "timers":
                        self.worker.discover_timers()
                    elif op == "web":
                        self.worker.discover_web()
                    elif op == "thread_ask":
                        thread_ask_relay.discover(self.worker)
                    elif op == "drive_web":
                        self.worker.drive_web()
                    elif op == "drive_timers":
                        self.observe_all(lambda d: d.get("origin") == "timer")
                except Exception as error:  # Discovery failures are retried next pass.
                    decisions.append({"op": op, "error": type(error).__name__})
        for line in stderr.getvalue().splitlines():
            match = re.search(r"web_answer_dropped conversation=\S+ message=(\S+) reason=(\S+)", line)
            if match:
                decisions.append({"subject": match[1], "reason": match[2]})
        accepts = []
        for key in self.client.log:
            if key.startswith("POST /accept "):
                body = json.loads(key[len("POST /accept "):])
                accepts.append({k: body[k] for k in ("run_id", "completion_event_id", "expected_revision")})
        exports = self.exports()
        self.steps.append({"now_ms": int(now * 1000), "ops": ops, "script": dict(recorded, __journal__=journal),
                           "exports": exports, "decisions": sorted(decisions, key=lambda d: json.dumps(d, sort_keys=True)),
                           "accepts": accepts})

    def observe_all(self, wanted):
        with self.ledger.connect() as db:
            rows = [json.loads(raw) for (raw,) in db.execute("SELECT data FROM inputs ORDER BY rowid").fetchall()]
        for data in rows:
            if not wanted(data) or data.get("phase") == "completed" or "intake" not in data:
                continue
            if data.get("origin") == "timer" and "window" not in data:
                data.update(window={"dispatched_by": "server_timer_queue"}, execution_mode="single", phase="running")
                self.ledger.save(data)
            try:
                self.worker.observe(data)
            except worker_module.Refused as error:
                decisions.append({"subject": data["intake"]["message_id"], "reason": str(error)})
                data["phase"] = "completed"
                self.ledger.save(data)
            except ClientError:
                pass  # Transient: the same frozen request is retried next pass.

    def exports(self):
        rows = self.ledger.listing(500)["messages"]
        out, parent = [], None
        for row in rows:
            if row["role"] == "user":
                timer = row.get("origin") == "timer"
                # A person's input has a random ledger row ID and its own text
                # as the parent; Core keys the answer by the Core message.
                parent = {"remote_id": row["id"] if timer else None, "label": row["text"] if timer else None,
                          "timer_source_id": row.get("timerSourceId"), "post_author": row.get("postAuthor"),
                          "timer": timer}
                message = ((self.ledger.input(row["id"]) or {}).get("intake") or {}).get("message_id")
                continue
            if row["id"] in self.seen:
                continue
            self.seen.add(row["id"])
            if row.get("noReply") is True:
                # V1 acknowledges an exact NO_REPLY without sending anything.
                decisions.append({"subject": message, "reason": "no_reply"})
                continue
            out.append({"parent": parent, "id": row["id"], "text": row["text"], "kind": row.get("kind"),
                        "source": row.get("source"),
                        "attachments": [a["id"] for a in row.get("attachments") or []],
                        "identity": {k: row.get(k) for k in ("provider", "model", "observedReasoningEffort",
                                                              "layer", "identitySource") if row.get(k)}})
        return out

    def value(self):
        return {"name": self.name, "policy": self.policy, "steps": self.steps}


decisions = []
clock = Clock()


def deep_terminal(self, data, statuses, ids, caught_up=True):
    """The slice boundary: a terminal run without acceptance is handed to recovery."""
    if "deep" in (data.get("accepted") or {}) or "deep_accept_request" in data:
        return False
    deep = statuses.get("deep")
    if isinstance(deep, dict) and deep.get("run_id") in ids and deep.get("phase") in DEEP_TERMINAL:
        decisions.append({"subject": data["intake"]["message_id"], "reason": "deep_" + deep["phase"]})
        data["phase"] = "completed"
        self.ledger.save(data)
        return True
    return False


def none(*_args, **_kwargs):
    return None


PATCHES = [
    patch.object(time, "time", clock.time),
    patch.object(time, "monotonic", clock.monotonic),
    patch.object(worker_module.deep_group, "fold", none),
    patch.object(worker_module.Worker, "capture_questions", none),
    patch.object(worker_module, "record_transport_activity",
                 lambda data, statuses, ids: data.setdefault("transport_activity", {})),
    patch.object(worker_module.model_recovery, "handle", lambda *a, **k: False),
    patch.object(worker_module.Worker, "capture_progress", none),
    patch.object(worker_module.deep_updates, "capture", none),
    patch.object(worker_module.deep_updates, "note_runs", none),
    patch.object(worker_module, "observe_activity", none),
    patch.object(worker_module.Worker, "continue_after_deadline", lambda *a, **k: False),
    patch.object(worker_module.Worker, "deep_terminal", deep_terminal),
    patch.object(worker_module.Worker, "refuse_orphaned", lambda *a, **k: False),
    patch.object(worker_module.Worker, "timer_without_deep",
                 lambda self, data, statuses, caught_up: not isinstance(statuses.get("deep"), dict)),
    patch.object(reply_files, "read_export", lambda *a, **k: b"x"),
]

T0 = 1_800_000_000.0


def web_cases(directory):
    cases = []
    run, pid = uid("a1a1a1a1", 1), uid("b1b1b1b1", 1)
    for routine in (False, True):
        for scrub_paths in (False, True):
            c = Case(directory, "web answer routine=%s scrub=%s" % (routine, scrub_paths), routine=routine,
                     scrub_paths=scrub_paths)
            m = uid("7a0e0c1a", 1)
            rows = [snapshot_row(11, m, "Please check /home/orkestr/deploy.log now."),
                    snapshot_row(12, uid("7a0e0c1a", 2), "timer row", origin="timer"),
                    snapshot_row(13, uid("7a0e0c1a", 3), "agent row", actor="agent")]
            journal = [event(11, m)]
            c.step(T0, dict([snapshot(10, rows), snapshot(13, [])]), journal, ["web", "drive_web"])
            journal = journal + [event(14, None, "run", run, (m, uid("e0e0e0e0", 11)))]
            c.step(T0 + 5, dict([snapshot(13, []), ("GET /execution?run_id=" + run,
                                                    {"status": 200, "body": status(run, "running")})]),
                   journal, ["web", "drive_web"])
            answer = "Deploy is fine. See /var/log/deploy.txt\n" + MARKER
            c.step(T0 + 30, dict([snapshot(13, []), ("GET /execution?run_id=" + run,
                                                     {"status": 200, "body": status(run, "completed")}),
                                  ("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                                  ("GET /payloads/" + pid, payload(run, pid, answer)), render(answer), FOOTER]),
                   journal, ["web", "drive_web"])
            cases.append(c.value())

    def single(name, answer_status, extra, text="Ship it.", note=False, journal_extra=None, wait=30, window=None,
               attachments=False):
        c = Case(directory, name, attachments=attachments)
        m = uid("7b0e0c1a", len(cases) + 1)
        body = ("[Operator note (not typed by the owner)] " if note else "") + text
        journal = [event(11, m)] + ([event(14, None, "run", run, (m, uid("e0e0e0e0", 11)))]
                                    if answer_status else [])
        script = dict([snapshot(10, [snapshot_row(11, m, body)]), snapshot(11, [])])
        if answer_status:
            script["GET /execution?run_id=" + run] = {"status": 200, "body": answer_status}
        if window is not None:
            script["GET /window"] = window
        script.update(extra)
        c.step(T0, dict([snapshot(10, [snapshot_row(11, m, body)])]), [event(11, m)], ["web", "drive_web"])
        c.step(T0 + wait, script, journal, ["web", "drive_web"])
        cases.append(c.value())

    completed = status(run, "completed")
    single("silent answer drops", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "NO_REPLY")),
                 render("NO_REPLY", {"outcome": "suppressed", "reason": "no_reply", "settings_revision": 1})]))
    single("operator note silent answer", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "NO_REPLY")),
                 render("NO_REPLY", {"outcome": "suppressed", "reason": "no_reply", "settings_revision": 1})]),
           note=True)
    single("render route missing", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "Plain answer.")),
                 ("POST /settings/render *", {"status": 404}), NO_FOOTER]))
    single("render shape refused", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "Odd.")),
                 render("Odd.", {"outcome": "deliver", "text": "  ", "settings_revision": 1})]))
    single("not accepted", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50",
                  {"status": 200, "body": {"results": [], "next_after_sequence": None}})]))
    single("payload removed", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11, removed=True))]))
    single("history cursor refused", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50",
                  {"status": 200, "body": {"results": [], "next_after_sequence": 11}})]))
    single("deep failed", status(run, "failed", failure="provider"), {})
    single("policy refusal answer", status(run, "failed", failure="policy"), {})
    single("still running", status(run, "running"), {})
    single("no run yet within grace", None, {}, wait=60)
    single("no run window open", None, {}, wait=200,
           window={"status": 200, "body": {"state": "active", "window_id": "w"}})
    single("no run window closed", None, {}, wait=200,
           window={"status": 200, "body": {"state": "closed", "window_id": "w"}})
    single("no run no window", None, {}, wait=200, window={"status": 204})
    single("answer timeout", status(run, "running"), {}, wait=5 * 3600 + 1)
    single("files leave the text when the chat takes them", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "Report attached.\n" + MARKER)),
                 render("Report attached.\n" + MARKER), NO_FOOTER,
                 ("GET /agent-attachments/0b0b0b0b-0000-4000-8000-000000000001", {"status": 200, "body": {
                     "conversation_id": CONV, "manifest_id": "0b0b0b0b-0000-4000-8000-000000000001",
                     "references": [{"reference_id": "0b0b0b0b-0000-4000-8000-000000000002",
                                     "state": "available", "filename": "plan.pdf",
                                     "media_type": "application/pdf", "byte_length": 10,
                                     "sha256": "a" * 64}]}})]), attachments=True)
    single("files named when the chat takes none", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "Report attached.\n" + MARKER)),
                 render("Report attached.\n" + MARKER), NO_FOOTER]))

    # The journal event at the message's sequence is not the message itself.
    c = Case(directory, "web event mismatch")
    m = uid("7c0e0c1a", 1)
    c.step(T0, dict([snapshot(10, [snapshot_row(11, m, "Hello")])]), [event(11, uid("7c0e0c1a", 9))],
           ["web", "drive_web"])
    cases.append(c.value())

    # A WhatsApp message Core admitted is never mirrored; a correction is a task update.
    c = Case(directory, "own message and correction")
    own, fix = uid("7d0e0c1a", 1), uid("7d0e0c1a", 2)
    c.person(own, uid("e0e0e0e0", 11), 11, "From WhatsApp", int(T0 * 1000))
    rows = [snapshot_row(11, own, "From WhatsApp", origin="api"),
            snapshot_row(12, fix, "Corrected text", origin="revision",
                         revisions={"notice_for": {"agent_notified": True}})]
    journal = [event(11, own), event(12, fix), event(13, None, "run", run, (fix, uid("e0e0e0e0", 12)))]
    script = dict([snapshot(10, rows), snapshot(12, []),
                   ("GET /execution?run_id=" + run, {"status": 200, "body": completed}),
                   ("GET /accepted-results?after_sequence=12&limit=50", accepted(run, pid, 12)),
                   ("GET /payloads/" + pid, payload(run, pid, "Noted the correction.")),
                   render("Noted the correction."), NO_FOOTER])
    c.step(T0, script, journal, ["web", "drive_web"])
    cases.append(c.value())

    # A malformed snapshot stops the scan without moving the cursor.
    c = Case(directory, "snapshot shape refused")
    c.step(T0, dict([snapshot(10, [{"sequence": 11, "message_id": 5, "text": "x"}])]), [], ["web"])
    cases.append(c.value())

    c = Case(directory, "running web progress", progress_updates=True)
    m, ev = uid("7c0e0c1a", 97), uid("e0e0e0e0", 11)
    first, second = uid("b4b4b4b4", 97), uid("b4b4b4b4", 98)
    c.step(T0, dict([snapshot(10, [snapshot_row(11, m, "Check the fixtures")])]),
           [event(11, m)], ["web", "drive_web"])
    journal = [event(11, m), event(12, None, "run", run, (m, ev))]
    for elapsed, progress_id, text in [
        (59, first, "First pass is complete."),
        (60, first, "First pass is complete."),
        (64, first, "First pass is complete."),
        (65, first, "First pass is complete."),
        (66, first, "First pass is complete."),
        (124, second, "Checking the remaining rows:"),
        (125, second, "Checking the remaining rows:"),
        (144, second, "Checking the remaining rows:"),
        (145, second, "Checking the remaining rows:"),
    ]:
        script = {"GET /execution?run_id=" + run: {"status": 200, "body": status(run, "running", progress_id)},
                  "GET /payloads/" + progress_id: payload(run, progress_id, text)}
        c.step(T0 + elapsed, script, journal, ["drive_web"])
    cases.append(c.value())
    return cases


def thread_ask_cases(directory):
    cases = []
    run, pid = uid("a2a2a2a2", 1), uid("b2b2b2b2", 1)
    c = Case(directory, "thread ask answer", routine=True)
    m = uid("8a0e0c1a", 1)
    rows = [{"message_id": m, "event_id": uid("e0e0e0e0", 11), "ask_id": uid("8a0e0c1a", 3), "sequence": 11,
             "target_name": "  Research \t desk ", "state": "answered"},
            {"message_id": "bad", "event_id": uid("e0e0e0e0", 12), "ask_id": uid("8a0e0c1a", 4), "sequence": 12,
             "target_name": "Other", "state": "answered"}]
    journal = [event(11, m), event(13, None, "run", run, (m, uid("e0e0e0e0", 11)))]
    script = dict([("GET /thread-ask-inputs?after_sequence=10&limit=20",
                    {"status": 200, "body": {"inputs": rows, "last_sequence": 12}}),
                   ("GET /thread-ask-inputs?after_sequence=11&limit=20",
                    {"status": 200, "body": {"inputs": [], "last_sequence": 12}}),
                   ("GET /execution?run_id=" + run, {"status": 200, "body": status(run, "completed")}),
                   ("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                   ("GET /payloads/" + pid, payload(run, pid, "The research desk says yes.")),
                   render("The research desk says yes."), FOOTER])
    c.step(T0, script, journal, ["thread_ask", "drive_web"])
    cases.append(c.value())
    c = Case(directory, "thread ask route missing")
    c.step(T0, {"GET /thread-ask-inputs?after_sequence=10&limit=20": {"status": 404}}, [], ["thread_ask"])
    cases.append(c.value())
    return cases


def timer_row(sequence, message, claim, label, source="0c0c0c0c-0000-4000-8000-000000000001", held=False):
    return {"sequence": sequence, "message_id": message, "event_id": uid("e0e0e0e0", sequence),
            "namespace": uid("9c9c9c9c", 1), "claim_id": claim, "generation": 1, "due_ms": 1,
            "request_key": "timer:" + message, "label": label, "source_timer_id": source, "held": held,
            "window": "dispatched"}


def ledger_row(sequence, message, label):
    return {"origin": "ledger", "sequence": sequence, "message_id": message, "event_id": uid("e0e0e0e0", sequence),
            "continuation_id": uid("9d9d9d9d", sequence), "task_ref": "task-1",
            "request_key": "ledger-system:" + message, "label": label}


def timer_cases(directory):
    cases = []
    run, pid = uid("a3a3a3a3", 1), uid("b3b3b3b3", 1)

    def timer(name, row, outcome, answer="Daily check done.", routine=False, rendered=None):
        c = Case(directory, name, routine=routine)
        m = row["message_id"]
        journal = [event(row["sequence"], m), event(row["sequence"] + 1, None, "run", run,
                                                    (m, row["event_id"]))]
        listing = ("GET /timer-inputs?after_sequence=10&include=ledger&limit=50",
                   {"status": 200, "body": {"inputs": [row]}})
        c.step(T0, dict([listing, ("GET /execution?run_id=" + run,
                                   {"status": 200, "body": status(run, "running")})]),
               journal, ["inputs", "timers", "drive_timers"])
        script = dict([("GET /timer-inputs?after_sequence=%d&include=ledger&limit=50" % row["sequence"],
                        {"status": 200, "body": {"inputs": []}}),
                       ("GET /execution?run_id=" + run, {"status": 200, "body": status(run, "completed")}),
                       ("GET /accepted-results?after_sequence=%d&limit=50" % row["sequence"],
                        accepted(run, pid, row["sequence"])),
                       ("GET /payloads/" + pid, payload(run, pid, answer)), render(answer, rendered), NO_FOOTER])
        if outcome is not None:
            script["POST /timer-outcomes " + json.dumps({"claim_id": row.get("claim_id"), "text": answer},
                                                        sort_keys=True, separators=(",", ":"),
                                                        ensure_ascii=False)] = outcome
        c.step(T0 + 40, script, journal, ["inputs", "timers", "drive_timers"])
        cases.append(c.value())

    claim = uid("9e9e9e9e", 1)
    timer("timer delivers", timer_row(11, uid("9a0e0c1a", 1), claim, "Daily check"),
          {"status": 200, "body": {"outcome": "changed", "deliver": True, "summary": "", "replay": False}},
          routine=True)
    timer("timer silent outcome", timer_row(11, uid("9a0e0c1a", 2), claim, "Daily check"),
          {"status": 200, "body": {"outcome": "unchanged", "deliver": False, "summary": "", "replay": False}})
    timer("timer outcome route missing", timer_row(11, uid("9a0e0c1a", 3), claim, "x" * 600), {"status": 404})
    timer("timer outcome shape refused", timer_row(11, uid("9a0e0c1a", 4), claim, "Check"),
          {"status": 200, "body": {"deliver": "yes"}})
    timer("ledger continuation", ledger_row(11, uid("9b0e0c1a", 1), None), None,
          answer="Continued the task. See /srv/out.txt")
    timer("timer no reply", timer_row(11, uid("9a0e0c1a", 5), claim, "Quiet"),
          {"status": 200, "body": {"outcome": "changed", "deliver": True, "summary": "", "replay": False}},
          answer="NO_REPLY", rendered={"outcome": "suppressed", "reason": "no_reply", "settings_revision": 1})

    c = Case(directory, "timer listing shape refused")
    c.step(T0, {"GET /timer-inputs?after_sequence=10&include=ledger&limit=50":
                {"status": 200, "body": {"inputs": [dict(timer_row(11, uid("9a0e0c1a", 9), claim, "a"),
                                                         request_key="other:1")]}}},
           [], ["timers"])
    cases.append(c.value())
    return cases


def input_cases(directory):
    cases = []
    run, pid = uid("a4a4a4a4", 1), uid("b4b4b4b4", 1)

    def person(name, deep, extra, text="Answer with care.", attachments=False, routine=False, steps=1):
        c = Case(directory, name, attachments=attachments, routine=routine)
        m = uid("6a0e0c1a", len(cases) + 1)
        ev = uid("e0e0e0e0", 11)
        c.person(m, ev, 11, "Question from WhatsApp", int(T0 * 1000))
        journal = [event(11, m), event(12, None, "run", run, (m, ev))]
        script = {"GET /execution?run_id=" + run: {"status": 200, "body": deep}}
        script.update(extra)
        for n in range(steps):
            c.step(T0 + 10 + n, script, journal, ["inputs"])
        cases.append(c.value())

    completed = status(run, "completed")
    base = lambda text: dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),  # noqa: E731
                              ("GET /payloads/" + pid, payload(run, pid, text)), render(text), FOOTER])
    person("reply final", completed, base("Here is the answer about /home/orkestr/notes.md."), routine=True)
    person("reply final silent", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50", accepted(run, pid, 11)),
                 ("GET /payloads/" + pid, payload(run, pid, "NO_REPLY")),
                 render("NO_REPLY", {"outcome": "suppressed", "reason": "no_reply", "settings_revision": 1})]))
    person("reply files sent", completed, dict(base("The plan.\n\n\n" + MARKER + "\n"), **{
        "GET /agent-attachments/0b0b0b0b-0000-4000-8000-000000000001": {"status": 200, "body": {
            "conversation_id": CONV, "manifest_id": "0b0b0b0b-0000-4000-8000-000000000001",
            "references": [{"reference_id": "0b0b0b0b-0000-4000-8000-000000000002", "state": "available",
                            "filename": "plan.pdf", "media_type": "application/pdf", "byte_length": 10,
                            "sha256": "a" * 64}]}}}), attachments=True)
    person("reply files refused by the chat", completed, base("The plan.\n" + MARKER))
    person("reply not accepted", completed,
           dict([("GET /accepted-results?after_sequence=11&limit=50",
                  {"status": 200, "body": {"results": [], "next_after_sequence": None}})]))
    person("reply deep interrupted", status(run, "interrupted"), {})
    person("reply awaiting acceptance", status(run, "awaiting_acceptance", payload=pid, completion=uid("c0de0000", 7)),
           dict([("GET /payloads/" + pid, payload(run, pid, "Proposal.")),
                 ("POST /accept *", {"status": 503})]))
    missing = MARKER.replace("0b0b0b0b", "0c0c0c0c")
    person("reply file unavailable", completed, dict(base("The plan.\n" + missing), **{
        "GET /agent-attachments/0c0c0c0c-0000-4000-8000-000000000001": {"status": 404}
    }), attachments=True)
    return cases


def generate():
    base = args.tmp_dir or Path(tempfile.gettempdir())
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as directory, contextlib.ExitStack() as stack:
        os.chmod(directory, 0o700)
        for item in PATCHES:
            stack.enter_context(item)
        value = {"conversation": CONV, "goals_line": GOALS, "cases": (
            web_cases(directory) + thread_ask_cases(directory) + timer_cases(directory) + input_cases(directory))}
    return json.dumps(value, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


text = generate()
if args.check:
    if FIXTURE.read_text(encoding="utf-8") != text:
        sys.exit("answers.json differs from the pinned adapter")
    print("answers.json matches the pinned adapter")
else:
    FIXTURE.write_text(text, encoding="utf-8")
    print("wrote", FIXTURE)
