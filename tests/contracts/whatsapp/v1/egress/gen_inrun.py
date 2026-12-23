"""Freeze the pinned adapter's in-run output decisions for Core's parity tests.

Replays synthetic timelines through the real `activity.observe` and
`activity.waiting`, `deep_updates.note_runs` and `deep_updates.capture`,
`Worker.own_statuses`, `Worker.capture_questions`, `Worker.capture_progress`,
`Worker.web_progress`, `input_activity.record` and the ledger's export,
withdrawal and acknowledgement paths. Each timeline runs on a temporary
ledger with a stub Core client and a patched clock, and records every export
written and withdrawn, and every operator alert, per step. Pure text rules
(`deep_updates.body`, `outbound_text.complete_progress`,
`questions.repeats_question`, identities, `str.casefold`) are frozen as
tables. `--check` fails when the committed fixture no longer matches the
adapter. Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import contextlib
from datetime import datetime, timezone
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import time
import types
import uuid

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

from v2.compat.v1_runtime import activity, deep_updates, notices, outbound_text, questions  # noqa: E402
from v2.compat.v1_runtime import model_identity, registry  # noqa: E402
from v2.compat.v1_runtime import worker as worker_module  # noqa: E402
from v2.compat.v1_runtime.input_activity import record as record_transport_activity  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402
from v2.compat.v1_runtime.rust_client import ClientError  # noqa: E402

FIXTURE = Path(__file__).with_name("inrun.json")
SCOPE = {"public_thread_id": "thread-fixture", "chat_id": "120363000000000002@g.us",
         "account_id": "account-fixture", "remote_thread_id": "22222222-3333-4444-8555-666666666666"}
T0 = 1_800_000_000.0
FIXTURE_NS = uuid.UUID("8d3b6f0e-1c2a-4e59-b7d4-0a9e6c3f2b18")
IDENTITY_FIELDS = ("provider", "model", "layer", "runId", "identitySource", "observedReasoningEffort",
                   "sourceInputId")

# The pinned modules read the wall clock through `time.time`; every step
# runs at the timeline's own time. `uuid.uuid4` names progress exports.
CLOCK = [T0]
time.time = lambda: CLOCK[0]
UUID4 = [0]


def _uuid4():
    UUID4[0] += 1
    return uuid.UUID("00000000-0000-4000-8000-%012d" % UUID4[0])


uuid.uuid4 = _uuid4


def run_id(n):
    return "5a000000-0000-4000-8000-%012d" % n


def payload_id(n):
    return "5b000000-0000-4000-8000-%012d" % n


def iso(at):
    return datetime.fromtimestamp(at, timezone.utc).isoformat().replace("+00:00", "Z")


MODELS = {"provider": "codex", "actual_model": "gpt-6.1-sol", "resolved_model": "gpt-6.1",
          "actual_reasoning_effort": "high"}
MODELS_RESOLVED = {"provider": "claude", "resolved_model": "opus-5.5", "actual_reasoning_effort": "turbo"}
QP = questions.QUESTION_PREFIX


# Pure tables ---------------------------------------------------------------

def casefold_table():
    return [[cp, chr(cp).casefold()] for cp in range(0x110000)
            if chr(cp).casefold() != chr(cp).lower()]


BODY_TEXTS = [
    "Looking at the logs.", "  update: Halfway done.  ", "UPDATE:", "Update:   ", "NO_REPLY", " NO_REPLY\n",
    "", "   ", "Updated the parser.", "Straße update: Grüße", "UPDATE: Straße",
    "word " * 130, ("x" * 590) + " tail end of a sentence that runs past the limit", "y" * 700,
    ("a" * 470) + " " + ("b" * 200), ("a" * 479) + " " + ("b" * 200), ("a" * 481) + "\n" + ("b" * 200),
    "Ünïcödé " * 90, "line one\n\nline two  \n", "\U0001f9e0 " * 400,
]
COMPLETE_TEXTS = [
    "Done.", "Done", "Done.\n", "Working on it\n\n", "\n\n", "**Done.**", "(see above.)", "\"Yes.\"", "Plan:",
    "- **", "", "   ", "Why?", "Wow!", "Wait…", "终了。", "本当！", "何？", "End.”", "End.’ ", "Done.*_`)]}",
    "Almost there,", "x.\n\n", None, "»Ok.»",
]
REPEAT_CASES = [
    (["which branch should i use?"], "Which branch should I use?"),
    (["which branch should i use?"], "Quick question: which branch should I use?"),
    (["which branch should i use?"], "Before I go on, a longer lead-in: which branch should I use?"),
    (["which branch should i use?"], QP + "Which branch should I use?"),
    (["straße wählen?"], "STRASSE wählen?"),
    ([" - :.question:. "], "question"),
    ([], "anything"),
    ([""], "anything"),
    (["a"], "a" * 18),
]
EVENT_TIMES = [
    "2027-01-15T08:00:01Z", "2027-01-15T08:00:01.5Z", "2027-01-15T08:00:01.123456789Z",
    "2027-01-15T10:00:01+02:00", "2027-01-15T06:30:00-01:30", "2027-01-15T08:00:01Z\n", "2027-13-15T08:00:01Z",
    "2027-01-15 08:00:01Z", "2027-01-15T08:00:01", "", None, 5, "2027-02-29T00:00:00Z", "2028-02-29T23:59:59.25Z",
    "1969-12-31T23:59:59Z", "2027-01-15T24:00:00Z",
]
IDENTITY_STATUSES = [
    {"run_id": run_id(1), "models": MODELS},
    {"run_id": run_id(1), "models": MODELS_RESOLVED},
    {"run_id": run_id(1), "models": {}},
    {"run_id": run_id(1)},
    {"run_id": run_id(1), "models": {"provider": "bad provider", "actual_model": "x" * 65}},
    {"run_id": run_id(1), "models": {"provider": "codex", "actual_model": "gpt", "refused_model": "safe"},
     "failure": {"class": "policy"}},
    {"run_id": run_id(1), "models": {"provider": "codex", "resolved_model": "r"}, "failure": {"class": "policy"}},
    {"run_id": "5A000000-0000-4000-8000-000000000001", "models": MODELS},
    {"run_id": "00000000-0000-0000-0000-000000000000", "models": MODELS},
    {"run_id": "not-a-uuid", "models": MODELS},
    {"run_id": None, "models": MODELS},
    {"models": MODELS},
]
POLICY_CONFIGS = [
    {}, {"participants": []}, {"participants": [{"id": "m"}]}, {"deep_updates": True, "participants": [{"id": "m"}]},
    {"deep_updates": False}, {"deep_updates": "yes"}, {"owner_only_verified": True},
    {"owner_only_verified": True, "participants": [{"id": "m"}]}, {"owner_only_verified": "true"},
]
ROUTE_DATA = [
    {"author": {"role": "owner"}}, {"author": {"role": "member"}}, {"author": {"role": "v1_owner", "group_mirror": True}},
    {"author": {"role": "v1_agent", "group_mirror": False}}, {"author": {"role": "v1_external", "group_mirror": 1}},
    {"author": {"role": "none"}}, {}, {"origin": "timer", "timer": {"label": "x"}}, {"origin": "timer"},
    {"origin": "timer", "timer": {}}, {"origin": "web", "author": {"role": "owner"}},
]


def pure_tables():
    return {
        "casefold": casefold_table(),
        "body": [{"text": t, "line": deep_updates.body(t)} for t in BODY_TEXTS],
        "digest": [{"line": t, "digest": deep_updates.digest(t)}
                   for t in ["Update: Halfway", "update:   HALFWAY", "Update: Straße", "Update: STRASSE", "x"]],
        "complete": [{"text": t, "complete": outbound_text.complete_progress(t)} for t in COMPLETE_TEXTS],
        "repeats": [{"questions": q, "text": t, "repeats": questions.repeats_question({"question_texts": q}, t)}
                    for q, t in REPEAT_CASES],
        "normal": [{"text": t, "normal": questions._normal(t)} for t in
                   ["A  B\tc", QP + "Which?", "ẞig ǅ ﬃ", "x" + QP + "y"]],
        "event_time": [{"value": v, "at": deep_updates.event_time(v)} for v in EVENT_TIMES],
        "heartbeat_gap": [activity.heartbeat_gap(n) for n in range(8)],
        "identity": [{"status": s, "run_identity": model_identity.run_identity(s),
                      "observed": model_identity.observed_identity(None, run_id=s.get("run_id"), status=s)}
                     for s in IDENTITY_STATUSES],
        "policy": [{"config": c, "deep_updates": deep_updates.enabled(c), "scrub_paths": registry.scrubs_paths(c)}
                   for c in POLICY_CONFIGS],
        "route": [{"data": d, "route": deep_updates.route(d)} for d in ROUTE_DATA],
        "constants": {
            "activity": [activity.INTERVAL_S, activity.MISSING_RUN_INTERVAL_S, activity.SECOND_HEALTHY_AFTER_S,
                         activity.POLL_GAP_S, list(activity.HEARTBEAT_GAPS_S), activity.HEARTBEAT_LATER_S,
                         activity.HEARTBEAT_MAX, activity.HEARTBEAT_CHAT_SPACING_S, activity.LAG_ALERT_S,
                         activity.CHAT_FINAL_ROWS, activity.WAITING_CHECK_S, activity.WAITING_ROWS],
            "deep_updates": [deep_updates.FIRST_AFTER_S, deep_updates.INTERVAL_S, deep_updates.MAX_CHARS,
                             deep_updates.WORD_SLACK_CHARS, deep_updates.PREFIX, deep_updates.AFTER_STATUS_S,
                             deep_updates.DIGEST_LIMIT, deep_updates.RUN_LIMIT, str(deep_updates.NAMESPACE),
                             deep_updates.COPY_SOURCE_ID, deep_updates.COPY_LABEL],
            "progress": [worker_module.PROGRESS_INTERVAL_S, worker_module.PROGRESS_MAX_CHARS,
                         worker_module.PROGRESS_LIMIT, outbound_text.PROGRESS_HOLD_S, outbound_text.PROGRESS_SETTLE_S],
            "questions": [QP, questions.QUESTION_LABEL, questions.QUESTION_SCAN_LIMIT, questions.QUESTION_TEXT_LIMIT,
                          questions.QUESTION_TEXT_CHARS, questions.REPEAT_SLACK_CHARS],
        },
    }


# Timeline replay ------------------------------------------------------------

class Stub:
    """Scripted Core: run statuses, payloads, journal events, snapshot head."""

    conversation = "conversation-fixture"
    owner = "owner-fixture"

    def __init__(self):
        self.runs, self.payloads, self.events, self.head = {}, {}, [], None
        self.busy = None

    def request(self, method, route, body=None, allowed=(200,)):
        assert method == "GET", route
        if route.startswith("/payloads/"):
            value = self.payloads.get(route[len("/payloads/"):])
            if value is None:
                raise ClientError("not_found", 404)
            return 200, dict(value)
        if route.startswith("/execution?run_id="):
            value = self.runs.get(route[len("/execution?run_id="):])
            if value is not None:
                return 200, json.loads(json.dumps(value))
            if 404 in allowed:
                return 404, None
            raise ClientError("not_found", 404)
        if route == "/execution":
            return (200, json.loads(json.dumps(self.busy))) if self.busy else (204, None)
        if route == "":
            head = self.head if self.head is not None else max([0] + [e["sequence"] for e in self.events])
            return 200, {"last_sequence": head}
        raise AssertionError(route)


def classify(row_kind, source_key, parent):
    if source_key.startswith("progress:"):
        return "progress_note"
    if source_key.startswith("update:"):
        return "deep_update"
    if parent.get("deep_update"):
        return "deep_update_copy"
    if (parent.get("post") or {}).get("author") == "assistant_question":
        return "run_question"
    if (parent.get("web") or {}).get("kind") == "progress":
        return "web_progress"
    notice = parent.get("activity_notice") or {}
    if notice.get("heartbeat"):
        return "heartbeat_waiting" if notice.get("waiting") else "heartbeat"
    if notice:
        return "activity_running" if notice.get("running") else "activity_missing"
    raise AssertionError((row_kind, source_key, parent))


class Replay:
    def __init__(self, directory, name, config):
        path = Path(directory) / ("ledger-%s.sqlite3" % name)
        self.ledger = Ledger(path, SCOPE)
        self.ledger.scrub_paths = registry.scrubs_paths(config)
        self.stub = Stub()
        self.worker = types.SimpleNamespace(
            client=self.stub, ledger=self.ledger, legacy_companions=False,
            progress_updates=config.get("progress_updates") is True,
            deep_heartbeat=config.get("deep_heartbeat", True) is not False,
            deep_updates=deep_updates.enabled(config))
        for method in ("call", "provider_identity", "own_statuses", "capture_progress", "capture_questions",
                       "web_progress"):
            setattr(self.worker, method, types.MethodType(getattr(worker_module.Worker, method), self.worker))
        self.inputs, self.watches, self.emitted = {}, {}, {}
        self.name = name

    # State helpers.
    def rows(self):
        with self.ledger.connect() as db:
            return {source: (seq, export_id, input_id, kind, message, outcome) for seq, export_id, input_id, kind,
                    source, message, outcome in db.execute(
                        "SELECT seq,export_id,input_id,kind,source_key,message,outcome FROM exports")}

    def parent(self, remote_id):
        with self.ledger.connect() as db:
            row = db.execute("SELECT data FROM inputs WHERE remote_id=?", (remote_id,)).fetchone()
        return json.loads(row[0])

    def emitted_record(self, source, row):
        seq, export_id, input_id, row_kind, message, _ = row
        message = json.loads(message)
        parent = self.parent(input_id)
        kind = classify(row_kind, source, parent)
        record = {"kind": kind, "export_id": export_id, "source_key": source, "input_id": input_id,
                  "export_kind": row_kind, "text": message.get("text"), "phase": message.get("phase"),
                  "source": message.get("source"),
                  "identity": {k: message[k] for k in IDENTITY_FIELDS if k in message}}
        if kind not in ("progress_note", "deep_update"):
            timer = parent.get("timer") or {}
            record["parent"] = {"label": parent["text"], "timer_source_id": timer.get("source_timer_id"),
                                "due_ms": timer.get("due_ms"), "post_author": (parent.get("post") or {}).get("author")}
            notice = parent.get("activity_notice") or (parent.get("deep_update") or {})
            record["reports_on"] = notice.get("input_id")
        else:
            record["parent"] = None
            record["reports_on"] = input_id
        self.emitted.setdefault(kind, []).append(source)
        return record

    # Operations.
    def op_input(self, op):
        now = CLOCK[0]
        data = {"remote_id": op["id"], "public_id": "wa-" + op["name"], "public_thread_id": SCOPE["public_thread_id"],
                "chat_id": SCOPE["chat_id"], "account_id": SCOPE["account_id"], "phase": "queued",
                "queued_at": now, "arrived_at": now, "keys": {}, "cursor": 0, "matched_runs": [],
                "window": {"state": "fixture"}, "intake": {"sequence": 0}}
        if op.get("text") is not None:
            data["text"] = op["text"]
        if op.get("role") is not None:
            data["author"] = {"role": op["role"], "id": "author-" + op["name"], "label": op["name"], "labelled": True}
            if op.get("group_mirror") is not None:
                data["author"]["group_mirror"] = op["group_mirror"]
        if op.get("origin") == "timer":
            data["origin"] = "timer"
            if op.get("timer_label") is not None:
                data["timer"] = {"namespace": "ns", "claim_id": "claim-" + op["name"],
                                 "source_timer_id": "timer-" + op["name"], "label": op["timer_label"],
                                 "due_ms": int(now * 1000)}
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            if data.get("origin") is None:
                notices.remember(db, data.get("text"), op.get("role"))
            db.execute("INSERT INTO inputs VALUES (?,?,?,?)", (data["public_id"], op["id"], op["id"], json.dumps(data)))
        self.inputs[op["name"]] = op["id"]

    def op_admit(self, op):
        data = self.ledger.input(self.inputs[op["input"]])
        data["phase"] = "running"
        data.setdefault("admitted_at", CLOCK[0])
        self.ledger.save(data)

    def op_set(self, op):
        data = self.ledger.input(self.inputs[op["input"]])
        data[op["key"]] = op["value"]
        self.ledger.save(data)

    def op_run(self, op):
        self.stub.runs[op["status"]["run_id"]] = op["status"]

    def op_payload(self, op):
        if op.get("removed"):
            self.stub.payloads.pop(op["removed"], None)
        else:
            self.stub.payloads[op["payload"]["payload_id"]] = op["payload"]

    def op_event(self, op):
        self.stub.events.append(dict(op["event"], **{"for": op["for"]}))

    def op_busy(self, op):
        self.stub.busy = op["status"]

    def op_head(self, op):
        self.stub.head = op["last_sequence"]

    def op_work_delivered(self, op):
        with self.ledger.connect() as db:
            db.execute("INSERT INTO ledger_meta VALUES('work_delivered',?) ON CONFLICT(key) DO UPDATE "
                       "SET value=excluded.value", (str(op["at"]),))

    def op_observe(self, op):
        """The in-run part of `Worker.observe` for one input (single-agent mode)."""
        name = op["input"]
        worker = self.worker
        data = self.ledger.input(self.inputs[name])
        events = [e for e in self.stub.events if e["sequence"] > data["cursor"]]
        ids = set(data.get("matched_runs", []))
        ids |= {(e["payload_ref_or_safe_payload"] or {}).get("run_id") for e in events if e["for"] == name}
        ids.discard(None)
        deep_updates.note_runs(data, events, ids)
        data["matched_runs"] = sorted(ids)
        data["cursor"] = max([data["cursor"]] + [e["sequence"] for e in events])
        self.ledger.save(data)
        statuses = worker.own_statuses(ids, roles=("deep",))
        statuses = {"deep": statuses["deep"]}
        question_ids = {statuses["deep"]["run_id"]} if statuses.get("deep") else set()
        worker.capture_questions(data, events, question_ids)
        record_transport_activity(data, statuses, ids)
        self.ledger.save(data)
        deep = statuses.get("deep") or {}
        if deep.get("run_id") in ids and deep.get("phase") in ("awaiting_acceptance", "completed"):
            data.setdefault("deep_final_ready_at", time.time())
            self.ledger.save(data)
        if data.get("origin") == "timer" and not isinstance(statuses.get("deep"), dict):
            return  # Worker.timer_without_deep keeps the occurrence waiting.
        worker.capture_progress(data, statuses["deep"], ids)
        deep_updates.capture(worker, data, statuses["deep"], ids)
        activity.observe(worker, data, statuses)

    def op_waiting(self, op):
        activity.waiting(self.worker)

    def op_final(self, op):
        remote = self.inputs[op["input"]]
        reply = {"id": str(uuid.uuid5(FIXTURE_NS, "final:" + op["input"])), "role": "assistant", "state": "completed",
                 "phase": "final_answer", "source": "rust-v2-pilot", "parentMessageId": remote, "text": op["text"]}
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            data = json.loads(db.execute("SELECT data FROM inputs WHERE remote_id=?", (remote,)).fetchone()[0])
            self.ledger._export(db, data, "final", "final:" + remote, reply)
            data.update(reply=reply, phase="completed")
            self.ledger.save(data, db)
        self.emitted.setdefault("final", []).append("final:" + remote)

    def op_ack(self, op):
        kind, index = op["target"]
        source = (self.emitted[kind][index] if isinstance(index, int)
                  else "final:" + self.inputs[index])
        op["source_key"] = source
        row = self.rows()[source]
        parent = self.parent(row[2])
        ack = {"outcome": op["outcome"], "parentPublicMessageId": parent["public_id"],
               "outboxJobId": "job-%d" % row[0], "connectorMessageIds": ["wamid-%d" % row[0]]}
        if op.get("delivered_at") is not None:
            ack["deliveredAt"] = iso(T0 + op["delivered_at"])
            assert activity.delivered_at(json.dumps(ack)) == T0 + op["delivered_at"]
        self.ledger.acknowledge(row[1], ack)

    def op_web_watch(self, op):
        message = {"message_id": op["message_id"], "sequence": 1, "text": op["text"]}
        if op.get("internal"):
            self.ledger.await_internal_context(message, excerpt=op["text"])
        else:
            self.ledger.enqueue_web(message, op["text"])
        self.watches[op["name"]] = op["message_id"]

    def op_web_progress(self, op):
        message_id = self.watches[op["watch"]]
        watch = next(w for w in self.ledger.web_watches(64) if w["message_id"] == message_id)
        status = json.loads(json.dumps(self.stub.runs[op["run"]]))
        self.worker.web_progress(watch, status)

    def apply(self, op):
        CLOCK[0] = T0 + op["t"]
        before = self.rows()
        error = None
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            try:
                getattr(self, "op_" + op["op"])(op)
            except worker_module.Refused as refused:
                error = str(refused)
        after = self.rows()
        result = {}
        if op["op"] in ("observe", "waiting", "web_progress"):
            emitted = [self.emitted_record(source, row) for source, row in
                       sorted(after.items(), key=lambda item: item[1][0]) if source not in before]
            if emitted:
                result["emitted"] = emitted
        withdrawn = sorted(source for source, row in after.items()
                           if row[5] == "superseded" and (source not in before or before[source][5] != "superseded"))
        if withdrawn:
            result["withdrawn"] = withdrawn
        alerts = [line.split()[2] for line in stderr.getvalue().splitlines() if line.startswith("ALERT ")]
        if alerts:
            result["alerts"] = alerts
        if error:
            result["error"] = error
        return result


def expand(ops):
    """Every op in execution order: explicit ops before periodic ones at the
    same time, periodic ones in declaration order."""
    keyed = []
    for index, op in enumerate(ops):
        if op["op"] != "every":
            keyed.append(((op["t"], 0, index, 0, 0), op))
            continue
        k = 0
        while op["from"] + k * op["step"] <= op["to"]:
            t = op["from"] + k * op["step"]
            for sub, body in enumerate(op["ops"]):
                keyed.append(((t, 1, index, k, sub), dict(body, t=t)))
            k += 1
    return [op for _, op in sorted(keyed, key=lambda item: item[0])]


def replay(directory, timeline):
    UUID4[0] = 0
    state = Replay(directory, timeline["name"], timeline["config"])
    ops = timeline["ops"]
    for op in ops:
        if op["op"] == "input":
            op["id"] = str(uuid.uuid5(FIXTURE_NS, timeline["name"] + ":" + op["name"]))
    results = []
    for step, op in enumerate(expand(ops)):
        # Explicit ops are the authored objects: an ack records its resolved
        # target in the fixture.
        result = state.apply(op)
        if result:
            results.append(dict(result, step=step, t=op["t"], op=op["op"]))
    return {"name": timeline["name"], "config": timeline["config"], "ops": ops, "results": results}


# Timeline authoring ---------------------------------------------------------

class TL:
    def __init__(self, name, **config):
        self.name, self.config, self.ops = name, config, []
        self.status, self.sequence = {}, 0

    def add(self, t, op, **fields):
        self.ops.append(dict(fields, t=t, op=op))
        return self

    def input(self, t, name, role="owner", text="Please check the deploy.", admit=True, **fields):
        self.add(t, "input", name=name, role=role, text=text, **fields)
        if admit:
            self.add(t, "admit", input=name)
        return self

    def run(self, t, n, phase="running", models=MODELS, **extra):
        status = {"run_id": run_id(n), "phase": phase, "progress": {}, "models": models}
        status.update(extra)
        self.status[n] = status
        return self.add(t, "run", status=json.loads(json.dumps(status)))

    def phase(self, t, n, phase):
        self.status[n] = dict(self.status[n], phase=phase)
        return self.add(t, "run", status=json.loads(json.dumps(self.status[n])))

    def progress(self, t, n, p, text, payload_run=None, payload_pid=None):
        self.add(t, "payload", payload={"run_id": payload_run or run_id(n), "payload_id": payload_pid or payload_id(p),
                                        "text": text})
        self.status[n] = dict(self.status[n], progress={"payload_id": payload_id(p)})
        return self.add(t, "run", status=json.loads(json.dumps(self.status[n])))

    def event(self, t, who, n, occurred=None, question=None, schema=8, kind=None, run=None):
        self.sequence += 1
        payload = {"kind": kind or ("provider_observed" if question else "run_started"),
                   "run_id": run if run is not None else run_id(n)}
        if question is not None:
            payload["observation"] = {"kind": "progress_ref", "payload_id": payload_id(question)}
        event = {"sequence": self.sequence, "event_id": "e-%d" % self.sequence, "schema_version": schema,
                 "occurred_at": iso(T0 + (t if occurred is None else occurred)),
                 "payload_ref_or_safe_payload": payload}
        return self.add(t, "event", event=event, **{"for": who})

    def passes(self, start, end, step, *inputs, waiting=True):
        body = ([{"op": "waiting"}] if waiting else []) + [{"op": "observe", "input": name} for name in inputs]
        return self.add(start, "every", ops=body, step=step, to=end, **{"from": start})

    def ack(self, t, kind, index, outcome="delivered", delivered=True):
        return self.add(t, "ack", target=[kind, index], outcome=outcome,
                        delivered_at=t if delivered and outcome == "delivered" else None)

    def build(self):
        return {"name": self.name, "config": self.config, "ops": self.ops}


OWNER = {"progress_updates": True, "owner_only_verified": True}
GROUP = {"progress_updates": True, "participants": [{"id": "member-1"}]}
LOCAL_PATHS = ("See /home/orkestr/report.md and [the log](/var/log/syslog.txt).\n"
               "[orkestr-attachment manifest=0b0b0b0b-0000-4000-8000-000000000001 "
               "reference=0b0b0b0b-0000-4000-8000-000000000002 name=\"a.txt\"]\nDone.")


def owner_long_run():
    tl = TL("owner_long_run", **OWNER)
    tl.input(0, "A", text="Please check why the nightly deploy failed and fix it.")
    tl.run(1, 1).event(1, "A", 1, occurred=0.5)
    tl.passes(2, 4230, 15, "A")
    tl.progress(40, 1, 1, "Looking at the deploy logs now.")
    tl.ack(80, "progress_note", -1)
    tl.progress(100, 1, 2, "I found the issue in the")
    tl.progress(112, 1, 3, "I found the issue in the parser configuration.")
    tl.ack(150, "progress_note", -1)
    tl.progress(300, 1, 4, "Now running the test suite")
    tl.progress(700, 1, 5, "Tests pass; preparing the fix.")
    tl.ack(760, "progress_note", -1)
    tl.progress(1000, 1, 6, "Still verifying the fix against staging.")
    tl.ack(1300, "heartbeat", -1)
    tl.progress(1500, 1, 7, "Staging looks good, rolling out.")
    tl.ack(1600, "heartbeat", -1)
    tl.ack(1650, "deep_update", -1)
    tl.progress(2800, 1, 8, "Rollout half done.")
    tl.ack(2900, "heartbeat", -1, outcome="uncertain")
    tl.ack(3100, "heartbeat", -1, outcome="failed")
    tl.progress(3500, 1, 9, "Rollout finished, writing the summary.")
    tl.phase(4200, 1, "awaiting_acceptance")
    tl.add(4215, "final", input="A", text="Fixed: the parser config was wrong.")
    tl.ack(4225, "final", "A")
    return tl.build()


def member_group_run():
    tl = TL("member_group_run", **GROUP)
    tl.input(0, "M", role="member", text="Kannst du bitte die Rechnung prüfen? Danke dir.")
    tl.run(1, 2, models=MODELS_RESOLVED).event(1, "M", 2)
    tl.passes(2, 1500, 10, "M")
    tl.progress(70, 2, 11, LOCAL_PATHS)
    tl.progress(150, 2, 12, "NO_REPLY")
    tl.progress(240, 2, 13, "   ")
    tl.progress(330, 2, 14, "Ich prüfe gerade die Positionen.")
    tl.progress(420, 2, 15, "x" * 3600 + ".")
    tl.ack(500, "heartbeat", -1)
    tl.add(1490, "final", input="M", text="Die Rechnung stimmt.")
    return tl.build()


def questions_run():
    tl = TL("questions_run", **OWNER)
    tl.input(0, "Q", text="Please draft the release notes for this week.")
    tl.run(1, 3).event(1, "Q", 3)
    tl.passes(2, 1300, 10, "Q")
    tl.add(30, "payload", payload={"run_id": run_id(3), "payload_id": payload_id(21),
                                   "text": QP + "Which branch should I use? See /home/orkestr/notes.md"})
    tl.event(31, "Q", 3, question=21)
    tl.event(32, "Q", 3, question=21)
    tl.event(33, "Q", 3, question=22)  # Removed payload: nothing to send.
    tl.event(34, "Q", 9, question=23)  # Another run's observation.
    tl.add(35, "payload", payload={"run_id": run_id(3), "payload_id": payload_id(24), "text": "Not a question."})
    tl.event(36, "Q", 3, question=24)
    tl.event(37, "Q", 3, question=25, schema=7)
    tl.add(37, "payload", payload={"run_id": run_id(3), "payload_id": payload_id(25), "text": QP + "Old schema?"})
    tl.ack(60, "run_question", -1)
    tl.progress(120, 3, 26, "Quick note: which branch should I use?")
    tl.progress(200, 3, 27, QP + "Also, which date?")
    tl.progress(300, 3, 28, "Drafting the notes now.")
    tl.add(400, "payload", payload={"run_id": run_id(3), "payload_id": payload_id(29), "text": QP + "   "})
    tl.event(401, "Q", 3, question=29)
    tl.add(1290, "final", input="Q", text="Here are the notes.")
    return tl.build()


def queued_behind_head():
    tl = TL("queued_behind_head", **OWNER)
    tl.input(0, "A", text="Please rebuild the search index for the archive.")
    tl.run(1, 4).event(1, "A", 4)
    tl.input(30, "B", role="member", text="Bu arada faturayı da kontrol eder misin? Teşekkürler.", admit=False)
    tl.input(45, "C", role="owner", text="ok", admit=False)
    tl.input(50, "D", role="v1_owner", text="Local request", admit=False, group_mirror=True)
    tl.add(55, "set", input="C", key="steer", value={"state": "steered"})
    tl.passes(2, 1250, 10, "A")
    tl.ack(200, "heartbeat", -1)
    tl.ack(700, "heartbeat_waiting", -1)
    tl.ack(900, "heartbeat", -1)
    tl.add(1200, "final", input="A", text="Index rebuilt.")
    tl.ack(1230, "final", "A")
    tl.add(1260, "admit", input="B")
    tl.run(1261, 5).event(1261, "B", 5)
    tl.passes(1262, 2400, 15, "B", waiting=False)
    tl.add(2390, "final", input="B", text="Fatura doğru.")
    return tl.build()


def poll_gap_pause():
    tl = TL("poll_gap_pause", **OWNER)
    tl.input(0, "P", text="Please summarize the meeting notes from yesterday.")
    tl.run(1, 6).event(1, "P", 6)
    tl.passes(2, 500, 20, "P")
    tl.ack(300, "heartbeat", -1)
    tl.passes(1400, 3000, 20, "P")
    tl.progress(1450, 6, 31, "Summarizing the notes.")
    tl.add(2990, "final", input="P", text="Summary attached.")
    return tl.build()


def lag_and_missing():
    tl = TL("lag_and_missing", **OWNER)
    tl.input(0, "L", text="Please export the customer list.")
    tl.event(0, "X", 90)
    tl.add(0, "head", last_sequence=50)
    tl.passes(5, 4000, 30, "L")
    tl.add(2000, "head", last_sequence=None)
    tl.ack(2700, "activity_missing", -1)
    tl.run(2500, 7, phase="queued").event(2500, "L", 7)
    tl.phase(3300, 7, "running")
    tl.add(3990, "final", input="L", text="Exported.")
    return tl.build()


def queued_behind_unlisted_run():
    """The running task belongs to no input of this binding (an update
    continuation). One line, no alert; the warning once nothing runs."""
    tl = TL("queued_behind_unlisted_run", **OWNER)
    working = {"run_id": run_id(80), "phase": "running", "progress": {}, "models": MODELS}
    tl.add(0, "busy", status=working)
    tl.input(5, "S", text="Switched to the new server?")
    tl.passes(10, 6500, 15, "S")
    tl.ack(400, "heartbeat_waiting", -1)
    tl.add(4000, "busy", status=None)
    tl.ack(4700, "activity_missing", -1)
    tl.add(5000, "busy", status=dict(working, phase="starting"))
    tl.run(5300, 81).event(5300, "S", 81)
    tl.add(6490, "final", input="S", text="Yes, since this morning.")
    return tl.build()


def legacy_activity():
    tl = TL("legacy_activity", progress_updates=False, deep_heartbeat=False, deep_updates=False)
    tl.input(0, "G", text="Please migrate the database to the new cluster.")
    tl.run(1, 8, models={}).event(1, "G", 8)
    tl.passes(2, 7800, 30, "G")
    tl.ack(700, "activity_running", -1)
    tl.progress(1300, 8, 41, "Copying tables.")
    tl.ack(3700, "activity_running", -1)
    tl.phase(5000, 8, "starting")
    tl.phase(6100, 8, "running")
    tl.add(7790, "final", input="G", text="Migrated.")
    return tl.build()


def timer_run():
    tl = TL("timer_run", progress_updates=True, participants=[{"id": "member-1"}], deep_updates=True)
    tl.input(0, "T", role=None, text=None, origin="timer", timer_label="Weekly report")
    tl.passes(2, 3800, 20, "T")
    tl.run(100, 9).event(100, "T", 9, occurred=90)
    tl.progress(400, 9, 51, "Collecting the weekly numbers.")
    tl.progress(950, 9, 52, "Update: numbers collected, writing the report. " + LOCAL_PATHS)
    tl.ack(1100, "deep_update_copy", -1)
    tl.progress(2800, 9, 53, "Report drafted, checking totals.")
    tl.progress(2840, 9, 54, "Report drafted, checking totals and charts.")
    tl.add(3790, "final", input="T", text="Weekly report ready.")
    return tl.build()


def local_inputs():
    tl = TL("local_inputs", **OWNER)
    tl.input(0, "V", role="v1_owner", text="Local: please tidy the backlog.", group_mirror=True)
    tl.run(1, 10).event(1, "V", 10)
    tl.input(5, "W", role="v1_agent", text="Agent request", group_mirror=False, admit=False)
    tl.passes(2, 2000, 20, "V")
    tl.progress(100, 10, 61, "Tidying the backlog.")
    tl.progress(1000, 10, 62, "Backlog tidied, closing stale tickets.")
    tl.add(1990, "final", input="V", text="Backlog tidy.")
    tl.add(1995, "admit", input="W")
    tl.run(1996, 11).event(1996, "W", 11)
    tl.passes(2000, 3200, 20, "W", waiting=False)
    tl.progress(2100, 11, 63, "Working on the agent request.")
    tl.add(3190, "final", input="W", text="Done for the agent.")
    return tl.build()


def held_snapshots():
    tl = TL("held_snapshots", **OWNER, deep_updates=False, deep_heartbeat=False)
    tl.input(0, "H", text="Please translate the onboarding guide.")
    tl.run(1, 12).event(1, "H", 12)
    tl.passes(2, 600, 1, "H", waiting=False)
    tl.progress(61, 12, 71, "Translating the first")
    tl.progress(70, 12, 72, "Translating the first chapter")
    tl.progress(200, 12, 74, "Chapter two is")
    tl.progress(210, 12, 75, "Chapter three done:")
    tl.progress(301.5, 12, 76, "**Chapter four done.**")
    tl.phase(304, 12, "awaiting_acceptance")
    tl.add(590, "final", input="H", text="Translated.")
    return tl.build()


def update_dedupe():
    tl = TL("update_dedupe", progress_updates=True, owner_only_verified=True)
    tl.input(0, "U", text="Please write the quarterly plan document.")
    tl.run(1, 13).event(1, "U", 13, occurred=-30)
    tl.passes(2, 7300, 15, "U")
    tl.progress(70, 13, 81, "Outlining the plan.")
    tl.progress(880, 13, 82, "Outlining the plan.")
    tl.progress(905, 13, 83, "update: " + "word " * 140)
    tl.ack(1000, "deep_update", -1)
    tl.progress(2700, 13, 84, QP + "Which quarter?")
    tl.progress(2760, 13, 85, "NO_REPLY")
    tl.progress(2800, 13, 86, "Draft with the payload mismatch.", payload_run=run_id(99))
    tl.progress(2900, 13, 87, "Plan drafted.")
    tl.progress(4700, 13, 89, "Removed before it was read.")
    tl.add(4701, "payload", removed=payload_id(89))
    tl.add(4800, "payload", removed=payload_id(87))
    tl.progress(4810, 13, 88, "Plan reviewed, final pass.")
    tl.add(7290, "final", input="U", text="Plan ready.")
    return tl.build()


def heartbeat_cap():
    tl = TL("heartbeat_cap", progress_updates=False, deep_updates=False)
    tl.input(0, "C", text="Please crawl the supplier catalogue.")
    tl.run(1, 14, models={"provider": "codex"}).event(1, "C", 14)
    tl.passes(2, 6400, 15, "C")
    tl.ack(200, "heartbeat", -1)
    tl.ack(520, "heartbeat", -1, delivered=False)
    tl.ack(1000, "heartbeat", -1)
    tl.ack(1900, "heartbeat", -1, outcome="suppressed")
    tl.ack(2900, "heartbeat", -1)
    tl.ack(3900, "heartbeat", -1)
    tl.add(6390, "final", input="C", text="Catalogue crawled.")
    return tl.build()


def answers_in_transit():
    tl = TL("answers_in_transit", **GROUP)
    tl.input(0, "A", text="Please book the venue for Friday.")
    tl.run(1, 15).event(1, "A", 15)
    tl.input(10, "E", role="member", text="What time is the call?", admit=False)
    tl.add(150, "final", input="E", text="At 3 pm.")
    tl.passes(2, 2400, 15, "A")
    tl.ack(400, "final", "E")
    tl.add(1100, "work_delivered", at=T0 + 1100)
    tl.input(700, "F", role="member", text="And the dial-in?", admit=False)
    tl.add(1000, "final", input="F", text="Same link.")
    tl.ack(1300, "final", "F", delivered=False)
    tl.add(2390, "final", input="A", text="Venue booked.")
    return tl.build()


def web_progress():
    tl = TL("web_progress", **OWNER)
    tl.add(0, "web_watch", name="W", message_id="7b0e0c1a-0000-4000-8000-000000000001",
           text="Please check the deploy status from the web.")
    tl.add(0, "web_watch", name="I", message_id="7b0e0c1a-0000-4000-8000-000000000002", text="Task update",
           internal=True)
    tl.run(1, 16)
    tl.run(1, 17, models=MODELS_RESOLVED)
    tl.add(2, "every", ops=[{"op": "web_progress", "watch": "W", "run": run_id(16)},
                            {"op": "web_progress", "watch": "I", "run": run_id(17)}],
           step=5, to=900, **{"from": 2})
    tl.progress(30, 16, 91, "Checking the deploy.")
    tl.progress(130, 16, 95, "Deploy is green. " + LOCAL_PATHS)
    tl.progress(200, 16, 96, "z" * 3600)
    tl.progress(270, 16, 94, "NO_REPLY")
    tl.progress(300, 16, 93, QP + "Which environment?")
    tl.progress(400, 16, 97, "Fourth note is over the limit.")
    tl.progress(70, 17, 98, "Internal step one.")
    tl.progress(140, 17, 92, "Deploy looks")
    tl.phase(500, 17, "completed")
    tl.progress(600, 17, 99, "Never sent once completed.")
    return tl.build()


def web_progress_off():
    tl = TL("web_progress_off", progress_updates=False)
    tl.add(0, "web_watch", name="W", message_id="7b0e0c1a-0000-4000-8000-000000000003", text="Web message")
    tl.run(1, 18)
    tl.add(2, "every", ops=[{"op": "web_progress", "watch": "W", "run": run_id(18)}], step=10, to=300,
           **{"from": 2})
    tl.progress(100, 18, 100, "Never mirrored.")
    return tl.build()


def languages():
    tl = TL("languages", progress_updates=False, owner_only_verified=True, deep_updates=False)
    tl.add(0, "input", name="X1", role="member", text="Danke, das ist gut so.")
    tl.add(0, "input", name="X2", role="member", text="Ja, mach das bitte.")
    tl.add(0, "set", input="X1", key="phase", value="completed")
    tl.add(0, "set", input="X2", key="phase", value="completed")
    tl.input(1, "Z", text="ok")
    tl.run(2, 19).event(2, "Z", 19)
    tl.passes(3, 1500, 30, "Z")
    tl.add(1490, "final", input="Z", text="Erledigt.")
    return tl.build()


def payload_refused():
    tl = TL("payload_refused", **OWNER)
    tl.input(0, "R", text="Please check the invoices.")
    tl.run(1, 20).event(1, "R", 20)
    tl.passes(2, 130, 20, "R")
    tl.progress(100, 20, 101, "Mismatch.", payload_run=run_id(77))
    return tl.build()


def deep_update_copy_withdraw():
    tl = TL("deep_update_copy_withdraw", progress_updates=False, owner_only_verified=True)
    tl.input(0, "V", role="v1_external", text="Request via Orkestr", group_mirror=True)
    tl.run(1, 21).event(1, "V", 21, occurred=-600)
    tl.passes(2, 1500, 15, "V")
    tl.progress(200, 21, 111, "First update text.")
    tl.ack(1000, "deep_update", -1)
    tl.add(1400, "final", input="V", text="Done.")
    return tl.build()


def update_after_heartbeat():
    tl = TL("update_after_heartbeat", progress_updates=False, owner_only_verified=True)
    tl.input(0, "N", text="Please reconcile the bank statements.")
    tl.run(1, 22).event(1, "N", 22)
    tl.passes(2, 3000, 10, "N")
    tl.ack(190, "heartbeat", -1)
    tl.ack(490, "heartbeat", -1)
    tl.progress(700, 22, 121, "Matching the transactions.")
    tl.ack(1100, "heartbeat", -1)
    tl.ack(1200, "deep_update", -1)
    tl.progress(2000, 22, 122, "Half of the transactions matched.")
    tl.add(2990, "final", input="N", text="Reconciled.")
    return tl.build()


TIMELINES = [owner_long_run, member_group_run, questions_run, queued_behind_head, poll_gap_pause, lag_and_missing,
             queued_behind_unlisted_run, legacy_activity, timer_run, local_inputs, held_snapshots, update_dedupe, heartbeat_cap,
             answers_in_transit, web_progress, web_progress_off, languages, payload_refused,
             deep_update_copy_withdraw, update_after_heartbeat]


def generate():
    base = args.tmp_dir or Path(tempfile.gettempdir())
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as directory:
        os.chmod(directory, 0o700)
        value = {"t0": T0, "scope": SCOPE, "fixture_namespace": str(FIXTURE_NS), "pure": pure_tables(),
                 "timelines": [replay(directory, build()) for build in TIMELINES]}
    return json.dumps(value, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


text = generate()
if args.check:
    if FIXTURE.read_text(encoding="utf-8") != text:
        sys.exit("inrun.json differs from the pinned adapter")
    print("inrun.json matches the pinned adapter")
else:
    FIXTURE.write_text(text, encoding="utf-8")
    print("wrote", FIXTURE)
