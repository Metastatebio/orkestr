"""Generate (or check) recovery.json from the pinned Python adapter.

The fixture records multi-step timelines of the adapter's decisions for an
input whose run ended without an accepted answer: the observe tail of
`Worker.observe` (`timer_without_deep`, `model_recovery.handle`, the policy
notice, `continue_after_deadline`, `deep_terminal`, `refuse_orphaned`) under
the real `foreground.drive`, `recovery.recover`, `held_carry.collect`,
`Ledger.refuse`, `Ledger.continue_notice` and `Ledger.finish_silently`;
`Ledger.expire_stale`; and the notice paths of `auto_steer.resolve` and
`auto_steer.hold_expired`. Each step sets Core's answers (a stub client that
serves every read from the step's snapshot), the clock and the run statuses,
and records the Core mutations the adapter made (input retirements, the
model switch tool), the exports it wrote, and the input row afterwards.
Rust Core's `whatsapp::egress::recovery` replays every step.

Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B gen_recovery.py [--check]`.
`--adapter-root DIR` reads an installed adapter release (read-only) instead of
this checkout's `compat/v1_runtime`.
"""
import argparse
import contextlib
import inspect
import io
import json
from pathlib import Path
import sys
import tempfile
import types
from unittest import mock
from urllib.parse import unquote
import uuid

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path)
parser.add_argument("--tmp-dir", type=Path, help="parent directory for the temporary ledgers")
parser.add_argument("--check", action="store_true", help="fail if recovery.json differs")
args = parser.parse_args()
sys.dont_write_bytecode = True
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import (auto_steer, foreground, held_carry, ledger as ledger_module,  # noqa: E402
                                  model_recovery, notices, recovery, release_interruption, worker as worker_module)
from v2.compat.v1_runtime.journal import Journal  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402
from v2.compat.v1_runtime.policy_refusal import notice as policy_notice  # noqa: E402
from v2.compat.v1_runtime.rust_client import ClientError  # noqa: E402
from v2.compat.v1_runtime.worker import Worker  # noqa: E402
sys.path.insert(0, str(Path(__file__).resolve().parent))
import core_wording  # noqa: E402

core_wording.apply()

FIXTURE = Path(__file__).with_name("recovery.json")
CONVERSATION = "c0c0c0c0-0000-4000-8000-000000000001"
T0 = 1_800_000_000.0


def ident(group, n):
    return "%08x-0000-4000-8000-%012x" % (group, n)


def message(n):
    return ident(0x11111111, n)


def event(n):
    return ident(0x22222222, n)


def run(n):
    return ident(0x33333333, n)


def window_id(n):
    return ident(0x44444444, n)


class Clock:
    now = T0

    def time(self):
        return self.now

    def monotonic(self):
        return self.now


clock = Clock()
uuid_counter = [0]


def fake_uuid4():
    uuid_counter[0] += 1
    return uuid.UUID(ident(0x99999999, uuid_counter[0]))


# Core answers ---------------------------------------------------------------
class Core:
    """Owner client stub: every read answers from the current snapshot;
    every mutation is recorded with its body."""

    conversation = CONVERSATION
    owner = ident(0x55555555, 1)
    features = {recovery.HELD_LOOKUP_FEATURE}

    def __init__(self):
        self.state, self.calls, self.cursor = {}, [], 0

    def fail(self, value):
        if value == "transient":
            raise ClientError("transport_failed")
        raise ClientError("unexpected_status", value)

    def request(self, method, route, body=None, allowed=(200,)):
        state = self.state
        path, _, query = route.partition("?")
        if method != "GET":
            self.calls.append({"method": method, "route": route, "body": body})
        if method == "GET" and route == "/window":
            value = state.get("window")
            if isinstance(value, dict) and "error" in value:
                self.fail(value["error"])
            return (204, None) if value is None else (200, dict(value))
        if method == "GET" and route == "/window/queue":
            value = state.get("queue", [])
            if isinstance(value, dict):
                self.fail(value["error"])
            return 200, {"entries": value}
        if method == "GET" and path == "/held-inputs":
            message_id = unquote(query.split("=", 1)[1])
            if message_id in state.get("held_unknown", []):
                self.fail(403)
            hold = state.get("held", {}).get(message_id)
            return 200, {"held": [dict(hold, message_id=message_id)] if hold else [], "next_after_sequence": None}
        if method == "GET" and route == "":
            journal = state.get("journal", "caught_up")
            return 200, {"last_sequence": self.cursor + (0 if journal == "caught_up" else 10)}
        if method == "GET" and path == "/settings":
            value = state.get("settings")
            if isinstance(value, dict) and "error" in value:
                self.fail(value["error"])
            return 200, dict(value)
        if method == "GET" and path in ("/execution", "/fast/execution"):
            wanted = query.split("=", 1)[1]
            for value in state.get("runs", []):
                if value.get("run_id") == wanted and path == "/execution":
                    return 200, dict(value)
            return 404, None
        if method == "GET" and path.startswith("/timer-inputs"):
            row = state.get("timer_row")
            return 200, {"inputs": [row] if row else []}
        if method == "GET" and path.startswith("/steering/"):
            value = state.get("steering")
            return (404, None) if value is None else (200, dict(value))
        if method == "POST" and path.startswith("/inputs/") and path.endswith("/retire"):
            message_id = path.split("/")[2]
            outcome = state.get("retire", {}).get(message_id, 409)
            # "retired_by_cut": Core's cut pass did; only its key gets the receipt.
            if outcome == "retired_by_cut":
                outcome = "retired" if body["request_key"].startswith("cut-pass:") else 409
            if outcome == "retired":
                return 201, {"retirement_id": ident(0x66666666, int(message_id[-4:], 16)), "message_id": message_id,
                             "event_id": ident(0x77777777, int(message_id[-4:], 16)),
                             "retired_at_ms": int(clock.now * 1000), "state": "retired"}
            self.fail(outcome)
        raise AssertionError((method, route))

    def read_events(self, after, maximum, timeout_s=None):
        if self.state.get("journal") == "behind":
            return [{"sequence": after + 1, "own": True}]
        return []

    def matching_run_ids(self, events, intake):
        return sorted(run(99) for event in events if event.get("own"))


class Switcher:
    def __init__(self, core):
        self.core = core

    def history(self):
        return list(self.core.state.get("switch_history", []))

    def call(self, args, purpose):
        self.core.calls.append({"method": "TOOL", "route": "model-switch", "body": list(args)})
        if "settings_after_switch" in self.core.state:
            self.core.state["settings"] = self.core.state["settings_after_switch"]
        return 0, "", ""


class Stop:
    def wait(self, seconds=None):
        return False


def recorded(path, conversation, run_id):
    """`release_interruption.recorded` with Root's records as the snapshot's
    `released` runs (the file custody checks are Core's own, tested there)."""
    return path is not None and conversation == CONVERSATION and run_id in core.state.get("released", [])


core = Core()


def observe_tail(worker, data, statuses, ids, caught_up):
    """`Worker.observe` from its timer check to `refuse_orphaned`, in order
    (checked against the pinned source below)."""
    if data.get("origin") == "timer":
        if worker.timer_without_deep(data, statuses, caught_up=caught_up):
            return True
    if model_recovery.handle(worker, data, statuses["deep"], ids, caught_up):
        return True
    notice = policy_notice(statuses["deep"], ids)
    if notice:
        worker.settle_own_fast(data, statuses.get("fast"), ids)
        worker.ledger.refuse(data, "provider_policy_refusal", alert=data.get("origin") == "timer", notice=notice)
        return True
    data.setdefault("accepted", {})
    if worker.continue_after_deadline(data, statuses, ids):
        return True
    if worker.deep_terminal(data, statuses, ids, caught_up=caught_up):
        return True
    if worker.refuse_orphaned(data, ids, caught_up):
        return True
    return False


def check_order(function, names):
    source = inspect.getsource(function)
    positions = [source.index(name) for name in names]
    assert positions == sorted(positions), (function.__name__, names)


check_order(Worker.observe, ["self.timer_without_deep(", "model_recovery.handle(", "policy_notice(",
                             "self.continue_after_deadline(", "self.deep_terminal(", "self.refuse_orphaned("])
check_order(auto_steer.drive, ["resolve(worker, row)", "hold_expired(worker, current)"])

# The row fields the decisions read or write (the rest is other slices').
STATE = ["remote_id", "phase", "origin", "text", "intake_text", "author", "timer", "post", "digest",
         "arrived_at", "queued_at", "admitted_at", "intake", "cursor", "window", "window_request",
         "window_refusal", "matched_runs", "accepted", "deep_accept_request", "steered", "deep_group",
         "held_carry", "transport_activity", "waiting_behind_at", "blocked", "absorbed_into", "steer",
         "steer_fallback", "steered_uncertain", "deep_missing_since", "unstarted_since", "retry_due_at",
         "retry_wait_since", "ended_seen_at", "journal_behind_logged", "progress_report_wait_since",
         "deep_stop_seen_ms", "stop_window_state", "model_failure_seen_at", "model_recovery_plan",
         "model_recovery_target", "model_recovery_revision", "continuation_guard", "readmitted",
         "readmissions", "continued", "retry_withheld", "setup_retries_exhausted", "deep_failure_cause",
         "retired_original", "held_carry_wait", "held_carry_of", "refused", "stalled", "settled",
         "notice_language", "chat_id", "account_id", "public_thread_id", "first_response_for"]


def project(data):
    return {key: data[key] for key in STATE if key in data}


# Input construction -----------------------------------------------------------
EN, TR, DE = "Hello, can you please do this?", "Merhaba, bunu yapar mısın?", "Kannst du das bitte machen?"
SETTINGS = {"provider": "codex", "provider_generation": 3, "model": "gpt-x.2", "default_model": "gpt-5.5",
            "revision": 7, "reasoning_effort": "high"}


def window(n, state="closed", deadline=None):
    value = {"window_id": window_id(n), "state": state}
    if deadline is not None:
        value["work_deadline_ms"] = deadline
    return value


def deep(n, phase, failure=None, provider="codex", progress=None, **models):
    value = {"run_id": run(n), "phase": phase, "revision": 4, "control_revision": 1,
             "models": dict({"provider": provider} if provider else {}, **models)}
    if failure:
        value["failure"] = {"class": failure}
    if progress:
        value["progress"] = {"payload_id": progress}
    return value


def admitted(n, sequence=100):
    """The fields Core admission leaves on an input (other slices write them)."""
    return {"intake": {"message_id": message(n), "event_id": event(n), "sequence": sequence},
            "window": {"status": {"window_id": window_id(n), "state": "active"}}, "cursor": sequence,
            "phase": "running"}


def make_row(ledger, spec, index):
    role = spec.get("role")
    author = {"role": role, "id": "author-%s" % (spec.get("author") or role), "label": "Author"} if role else None
    body = {"publicMessageId": "wa-%s" % index, "publicThreadId": "thread", "chatId": "chat",
            "accountId": "account", "text": spec.get("text", EN)}
    data, _ = ledger.enqueue(body, author=author)
    for key, value in spec.items():
        if key in ("role", "author", "text"):
            continue
        if value is None:
            data.pop(key, None)
        else:
            data[key] = value
    data["execution_mode"] = "single"
    ledger.save(data)
    return data


def set_memory(ledger, recent):
    with ledger.connect() as db:
        db.execute("BEGIN IMMEDIATE")
        db.execute("DELETE FROM ledger_meta WHERE key=?", (notices.META_KEY,))
        if recent:
            db.execute("INSERT INTO ledger_meta VALUES (?,?)", (notices.META_KEY, json.dumps(recent)))


def exports_after(ledger, seq):
    with ledger.connect() as db:
        rows = db.execute("SELECT seq,export_id,input_id,kind,source_key,message FROM exports WHERE seq>? ORDER BY seq",
                          (seq,)).fetchall()
    return [{"export_id": r[1], "input_id": r[2], "kind": r[3], "source_key": r[4], "message": json.loads(r[5])}
            for r in rows]


def last_seq(ledger):
    with ledger.connect() as db:
        return db.execute("SELECT coalesce(max(seq),0) FROM exports").fetchone()[0]


def seed_export(ledger, data, source_key, outcome, kind="progress"):
    with ledger.connect() as db:
        db.execute("INSERT INTO exports(export_id,input_id,kind,source_key,message,outcome) VALUES (?,?,?,?,?,?) "
                   "ON CONFLICT(source_key) DO UPDATE SET outcome=excluded.outcome",
                   (str(fake_uuid4()), data["remote_id"], kind, source_key, "{}", outcome))


def environment(tmp, index, timeline):
    binding = timeline.get("binding", {})
    path = Path(tmp) / ("ledger-%03d.sqlite3" % index)
    ledger = Ledger(path, {"remote_thread_id": "thread-%d" % index}, max_outstanding=16)
    ledger.owner_only = bool(binding.get("owner_only"))
    ledger.scrub_paths = bool(binding.get("scrub_paths"))
    worker = Worker.__new__(Worker)
    worker.client, worker.ledger = core, ledger
    worker.legacy_companions = False
    worker.release_interruption_dir = "/release-records" if binding.get("release") else None
    worker.switcher = Switcher(core)
    worker._revoked_alerted = False
    worker._ledger_probe_at = None
    worker.max_input_age_s = binding.get("max_input_age_s", ledger_module.DEFAULT_MAX_INPUT_AGE_S)
    for model, at in (binding.get("model_alerts") or {}).items():
        with ledger.connect() as db:
            db.execute("INSERT INTO model_recovery_alerts VALUES (?,?)", (model, T0 + at))
    return ledger, worker


def resolve_ids(ledger, rows, value):
    """`@n` names the remote_id of row n (rows are enqueued in order)."""
    if isinstance(value, str) and value.startswith("@"):
        return rows[int(value[1:])]["remote_id"]
    if isinstance(value, list):
        return [resolve_ids(ledger, rows, v) for v in value]
    if isinstance(value, dict):
        return {k: resolve_ids(ledger, rows, v) for k, v in value.items()}
    return value


def run_timeline(tmp, index, timeline):
    ledger, worker = environment(tmp, index, timeline)
    clock.now = T0
    rows = []
    for number, spec in enumerate(timeline["rows"]):
        rows.append(make_row(ledger, spec, "%d-%d" % (index, number)))
    for number, data in enumerate(rows):
        rows[number] = resolve_ids(ledger, rows, data)
        ledger.save(rows[number])
    set_memory(ledger, timeline.get("binding", {}).get("recent"))
    initial = [project(ledger.input(row["remote_id"])) for row in rows]
    steps = []
    for step in timeline["steps"]:
        clock.now = T0 + step["at"]
        snapshot = resolve_ids(ledger, rows, json.loads(json.dumps(step.get("core", {}))))
        core.state = json.loads(json.dumps(snapshot))
        core.calls = []
        worker.journal = Journal()
        target = rows[step.get("row", 0)]["remote_id"]
        data = ledger.input(target)
        if step.get("admit"):
            data.update(resolve_ids(ledger, rows, step["admit"]))
            ledger.save(data)
        for payload, outcome in (step.get("progress") or {}).items():
            seed_export(ledger, data, "progress:%s:%s" % (data["remote_id"], payload), outcome)
        if step.get("uncertain"):
            seed_export(ledger, data, "progress:%s:uncertain" % data["remote_id"], "uncertain")
        core.cursor = data.get("cursor") or 0
        before = last_seq(ledger)
        result, ids = {}, step.get("ids", [])
        with contextlib.redirect_stderr(io.StringIO()):
            if timeline["kind"] != "expire" and data.get("phase") == "completed":
                result["outcome"] = "completed"  # Never stepped again (Ledger.next_input).
            elif timeline["kind"] == "observe":
                ids = drive_observe(worker, data, step, result)
            elif timeline["kind"] == "expire":
                result["expired"] = [d["remote_id"] for d in
                                     ledger.expire_stale(step.get("max_age_s", 1800), now=clock.now,
                                                         held=step.get("held", False))]
            elif timeline["kind"] == "steer":
                drive_steer(worker, data, result)
        steps.append({"at": step["at"], "row": step.get("row", 0), "core": snapshot,
                      "deep": step.get("deep"), "ids": ids, "caught_up": step.get("caught_up", True),
                      "admit": resolve_ids(ledger, rows, step.get("admit")), "progress": step.get("progress"),
                      "uncertain": step.get("uncertain", False), "held": step.get("held", False),
                      "max_age_s": step.get("max_age_s", 1800), "result": result,
                      "calls": core.calls, "exports": exports_after(ledger, before),
                      "rows": [project(ledger.input(row["remote_id"])) for row in rows]})
    binding = dict({"owner_only": False, "scrub_paths": False, "release": False, "recent": [],
                    "model_alerts": {}}, **timeline.get("binding", {}))
    return {"name": timeline["name"], "kind": timeline["kind"], "binding": binding, "rows": initial,
            "steps": steps}


def drive_observe(worker, data, step, result):
    """One serial pass of the input; returns the run IDs it matched (the
    step's own runs plus the row's earlier matches)."""
    statuses = {"deep": step.get("deep"), "fast": None}
    ids = set(step.get("ids", [])) | set(data.get("matched_runs", []))
    if step.get("deep") and step["deep"]["run_id"] not in ids and step.get("own_deep", True):
        ids.add(step["deep"]["run_id"])
    if "window" in data:
        data["matched_runs"] = sorted(ids)
        worker.ledger.save(data)

    def step_once(current):
        if "window" not in current:
            result["outcome"] = "unadmitted"
            return
        try:
            handled = observe_tail(worker, current, statuses, ids, step.get("caught_up", True))
        except worker_module.Refused as error:
            result["outcome"] = "refused:" + str(error)
            raise
        except ClientError as error:
            result["outcome"] = "transient" if worker_module.transient(error) else "upstream:" + \
                worker_module.refusal_reason(error)
            raise
        result["outcome"] = "handled" if handled else "open"

    worker.step = step_once
    try:
        foreground.drive(worker, data, Stop())
    finally:
        del worker.step
    if "outcome" not in result:
        result["outcome"] = "blocked"  # foreground.drive closed a legacy blocked row.
    return sorted(ids)


def drive_steer(worker, row, result):
    try:
        auto_steer.resolve(worker, row)
        result["outcome"] = "resolved"
    except Exception as error:
        result["outcome"] = "error:" + type(error).__name__
    current = worker.ledger.input(row["remote_id"])
    if auto_steer.holds(current) and current.get("phase") == "steering":
        if auto_steer.hold_expired(worker, current):
            result["outcome"] += "+expired"


# Timelines ------------------------------------------------------------------
H = 3600
OWNER_ROW = dict(role="owner", text=EN, intake_text=EN, **admitted(1))


def row(base=OWNER_ROW, **changes):
    value = dict(base)
    value.update(changes)
    return value


def closed(n=1, deadline=None):
    return window(n, "closed", deadline)


# The hold of a release cut: its run and its Stop.
HELD_BY_RELEASE = {"boundary_run_id": run(8), "boundary_event_id": ident(0x88888888, 8)}

TIMELINES = [
    # --- deep_terminal: a started run is never retried -----------------------
    dict(name="deep_failed_capacity_owner", kind="observe", binding=dict(owner_only=True, recent=["tr"]),
         rows=[row(text=TR, intake_text=TR)],
         steps=[dict(at=0, deep=deep(1, "failed", "provider"), caught_up=False, core=dict(window=closed())),
                dict(at=5, deep=deep(1, "failed", "provider"), core=dict(window=closed()))]),
    dict(name="deep_cancelled_member_short", kind="observe", binding=dict(recent=["de"]),
         rows=[row(role="member", text=DE, intake_text=DE)],
         steps=[dict(at=3, deep=deep(1, "cancelled", provider=None), core=dict(window=closed()))]),
    dict(name="deep_lost_failure_class_ignored", kind="observe",
         rows=[row()],
         steps=[dict(at=3, deep=deep(1, "lost", "Not-A-Class"), core=dict(window=closed()))]),
    dict(name="deep_running_then_cancelled", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "running"), core=dict(window=window(1, "active"))),
                dict(at=10, deep=deep(1, "failed", "capacity"), caught_up=False, core=dict(window=closed())),
                dict(at=11, deep=deep(1, "cancelled"), core=dict(window=closed()))]),
    dict(name="progress_delivered_softened", kind="observe", binding=dict(recent=["en"]),
         rows=[row(steered=["@1"]), dict(role="owner", text="also this", intake_text="also this",
                                         phase="completed", absorbed_into="@0")],
         steps=[dict(at=0, deep=deep(1, "failed", "provider", progress="pay-1"), progress={"pay-1": None},
                     core=dict(window=closed())),
                dict(at=60, deep=deep(1, "failed", "provider", progress="pay-1"), core=dict(window=closed())),
                dict(at=90, deep=deep(1, "failed", "provider", progress="pay-1"), progress={"pay-1": "delivered"},
                     core=dict(window=closed()))]),
    dict(name="progress_report_late", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "interrupted", progress="pay-2"), progress={"pay-2": None},
                     core=dict(window=closed())),
                dict(at=121, deep=deep(1, "interrupted", progress="pay-2"), core=dict(window=closed()))]),
    dict(name="progress_uncertain_and_unexported", kind="observe",
         rows=[row(), row(**admitted(2))],
         steps=[dict(at=0, deep=deep(1, "blocked", progress="pay-3"), progress={"pay-3": "uncertain"},
                     core=dict(window=closed())),
                dict(at=1, row=1, deep=deep(2, "stopped", progress="pay-9"), core=dict(window=closed(2)))]),
    dict(name="timer_never_softened", kind="observe",
         rows=[row(origin="timer", timer={"label": "Daily report"}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=0, deep=deep(1, "failed", progress="pay-4"), progress={"pay-4": "delivered"},
                     core=dict(window=closed()))]),
    dict(name="too_old_suppressed", kind="observe",
         rows=[row(arrived_at=T0 - 25 * H)],
         steps=[dict(at=0, deep=deep(1, "failed"), core=dict(window=closed()))]),
    dict(name="owner_stop_held_silent", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "stopped"), core=dict(window=closed(),
                                                               held={message(1): {"boundary_run_id": run(7)}}))]),
    dict(name="release_hold_started_closes_with_notice", kind="observe", binding=dict(release=True),
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "stopped"),
                     core=dict(window=closed(), held={message(1): HELD_BY_RELEASE}, released=[run(8)]))]),
    dict(name="release_hold_asks_to_send_again", kind="observe", binding=dict(release=True),
         rows=[row()],
         steps=[dict(at=at, core=dict(window=closed(), held={message(1): HELD_BY_RELEASE},
                                      released=[run(8)], retire={message(1): "retired"}))
                for at in (0, 31, 61, 430, 431, 461, 462)]),
    dict(name="release_hold_retired_by_the_cut_asks_to_send_again", kind="observe", binding=dict(release=True),
         rows=[row()],
         steps=[dict(at=at, core=dict(window=closed(), held={message(1): HELD_BY_RELEASE},
                                      released=[run(8)], retire={message(1): "retired_by_cut"}))
                for at in (0, 31, 61, 461, 462)]),
    dict(name="release_hold_still_core_owned_never_asks_to_send_again", kind="observe", binding=dict(release=True),
         rows=[row()],
         steps=[dict(at=at, core=dict(window=closed(), held={message(1): HELD_BY_RELEASE}, released=[run(8)]))
                for at in (0, 31, 61, 461, 659, 661, 662)]),
    dict(name="release_hold_queued_is_never_retired", kind="observe", binding=dict(release=True),
         rows=[row()],
         steps=[dict(at=at, core=dict(window=closed(), held={message(1): HELD_BY_RELEASE}, released=[run(8)],
                                      retire={message(1): "retired"},
                                      queue=[{"input_event_id": event(1), "state": "queued"}]))
                for at in (0, 31, 61, 461, 659, 661)]),
    # --- refuse_orphaned: guarded re-admission ---------------------------------
    dict(name="setup_failed_retried_until_exhausted", kind="observe", binding=dict(recent=["de"]),
         rows=[row(role="member", text=DE, intake_text=DE)],
         steps=[
             dict(at=0, core=dict(window=window(1, "active", int(T0 * 1000) + 60_000))),
             dict(at=30, caught_up=False, core=dict(window=closed())),
             dict(at=31, core=dict(window=closed())),
             dict(at=91, core=dict(window=closed())),
             dict(at=100, core=dict(window=closed())),
             dict(at=121, core=dict(window=closed(), retire={message(1): "retired"})),
             dict(at=122, admit=admitted(2), core=dict(window=window(2, "active"))),
             dict(at=190, core=dict(window=closed(2))),
             dict(at=200, core=dict(window=closed(2))),
             dict(at=251, core=dict(window=closed(2))),
             dict(at=290, core=dict(window=closed(2), retire={message(2): "retired"})),
             dict(at=300, admit=admitted(3), core=dict(window=window(3, "retiring"))),
             dict(at=361, core=dict(window=window(3, "retiring"), retire={message(3): "retired"})),
             dict(at=420, core=dict(window=window(3, "retiring"), retire={message(3): "retired"})),
             dict(at=481, core=dict(window=window(3, "retiring"))),
             dict(at=511, core=dict(window=window(3, "retiring"), retire={message(3): "retired"})),
             dict(at=511.5),
             dict(at=512, admit=admitted(4), core=dict(window=None)),
             dict(at=573, core=dict(window=None)),
             dict(at=800, core=dict(window=None)),
             dict(at=813, core=dict(window=None)),
             dict(at=843, core=dict(window=None, retire={message(4): "retired"})),
             dict(at=844, admit=admitted(5), core=dict(window=window(9, "active"))),
             dict(at=905, core=dict(window=window(9, "active"))),
         ]),
    dict(name="successor_open_retired_readmits", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=window(2, "active"))),
                dict(at=60, core=dict(window=window(2, "active"), retire={message(1): "retired"}))]),
    dict(name="successor_open_conflict_waits_then_refuses", kind="observe", binding=dict(owner_only=True),
         rows=[row(role=None)],
         steps=[dict(at=0, core=dict(window=window(2, "opening"))),
                dict(at=60, core=dict(window=window(2, "opening"))),
                dict(at=300, core=dict(window=window(2, "opening"))),
                dict(at=660, core=dict(window=window(2, "opening")))]),
    dict(name="successor_open_queued_not_retired", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=window(2, "active"))),
                dict(at=60, core=dict(window=window(2, "active"),
                                      queue=[{"input_event_id": event(1), "state": "queued"}],
                                      retire={message(1): "retired"}))]),
    dict(name="successor_queued_waits", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=closed())),
                dict(at=60, core=dict(window=closed(), queue=[{"input_event_id": event(1), "state": "queued"},
                                                              {"input_event_id": event(5), "state": "queued"}])),
                dict(at=659, core=dict(window=closed(), queue=[{"input_event_id": event(1), "state": "queued"}])),
                dict(at=660, core=dict(window=closed(), queue=[{"input_event_id": event(1), "state": "queued"}]))]),
    dict(name="queue_absent_and_unknown", kind="observe",
         rows=[row(), row(**admitted(2))],
         steps=[dict(at=0, core=dict(window=closed(), queue={"error": 404})),
                dict(at=60, core=dict(window=closed(), queue={"error": 404})),
                dict(at=90, core=dict(window=closed(), queue={"error": 404}, retire={message(1): "retired"})),
                dict(at=91, row=1, core=dict(window=closed(2))),
                dict(at=151, row=1, core=dict(window=closed(2), queue={"error": 403}))]),
    dict(name="reconciliation_required_waits", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=window(1, "reconciliation_required"))),
                dict(at=60, core=dict(window=window(1, "reconciliation_required")))]),
    dict(name="journal_behind_then_unreadable", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=closed())),
                dict(at=60, core=dict(window=closed(), journal="behind")),
                dict(at=70, core=dict(window=closed(), journal="behind")),
                dict(at=80, core=dict(window=closed(), journal="unreadable")),
                dict(at=680, core=dict(window=closed(), journal="unreadable"))]),
    dict(name="ended_hold_unknown_withheld", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=closed())),
                dict(at=60, core=dict(window=closed(), held_unknown=[message(1)])),
                dict(at=90, core=dict(window=closed(), held_unknown=[message(1)]))]),
    dict(name="ended_retire_refused_waits", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=closed())),
                dict(at=60, core=dict(window=closed())),
                dict(at=90, core=dict(window=closed())),
                dict(at=700, core=dict(window=closed()))]),
    dict(name="continued_input_not_retried", kind="observe", binding=dict(recent=["tr"]),
         rows=[row(continued={"previous_message_id": message(0), "at": T0 - 100}, text="ok", intake_text="ok")],
         steps=[dict(at=0, core=dict(window=closed())), dict(at=60, core=dict(window=closed()))]),
    dict(name="blocking_export_not_retried", kind="observe",
         rows=[row()],
         steps=[dict(at=0, core=dict(window=closed())), dict(at=60, uncertain=True, core=dict(window=closed()))]),
    dict(name="pre_upgrade_row_withheld", kind="observe",
         rows=[row(arrived_at=None)],
         steps=[dict(at=0, core=dict(window=closed())), dict(at=60, core=dict(window=closed()))]),
    dict(name="window_ended_without_deep", kind="observe",
         rows=[row()],
         steps=[dict(at=0, ids=[run(5)], core=dict(window=window(1, "active"))),
                dict(at=60, ids=[run(5)], core=dict(window=window(1, "active"))),
                dict(at=61, ids=[run(5)], caught_up=False, core=dict(window=closed())),
                dict(at=62, ids=[run(5)], core=dict(window=closed())),
                dict(at=92, ids=[run(5)], core=dict(window=closed()))]),
    dict(name="transient_and_upstream_errors", kind="observe",
         rows=[row(), row(**admitted(2))],
         steps=[dict(at=0, core=dict(window=closed())),
                dict(at=60, core=dict(window=closed(), queue={"error": "transient"})),
                dict(at=61, core=dict(window={"error": 503})),
                dict(at=62, core=dict(window={"error": 403})),
                dict(at=63, row=1, core=dict(window=window(2, "active"))),
                dict(at=124, row=1, core=dict(window={"error": 409}))]),
    # --- timers ------------------------------------------------------------------
    dict(name="timer_window_ended_without_run", kind="observe", binding=dict(recent=["de"]),
         rows=[row(origin="timer", timer={"label": "Wochenbericht"}, role=None, admitted_at=T0, queued_at=None,
                   text="Scheduled timer", intake_text="Scheduled timer")],
         steps=[dict(at=0, core=dict(window=window(1, "active"))),
                dict(at=30, caught_up=False, core=dict(window=closed())),
                dict(at=61, core=dict(window=window(1, "active"))),
                dict(at=62, core=dict(window=closed(), timer_row={"message_id": message(1), "event_id": event(1),
                                                                  "sequence": 100, "request_key": "timer:x",
                                                                  "namespace": "n", "claim_id": "c",
                                                                  "window": "queued"})),
                dict(at=130, core=dict(window=closed()))]),
    dict(name="timer_retired_by_a_cut_closes_silently", kind="observe",
         rows=[row(origin="timer", timer={"label": "Report"}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=at, core=dict(window=closed(), timer_row={"message_id": message(1), "event_id": event(1),
                                                                 "sequence": 100, "request_key": "timer:x",
                                                                 "namespace": "n", "claim_id": "c", "held": True,
                                                                 "window": "dispatched"}))
                for at in (0, 61, 62)]),
    dict(name="timer_deep_failed_interrupted", kind="observe",
         rows=[row(origin="timer", timer={"label": ""}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=0, deep=deep(1, "failed", "provider"), core=dict(window=closed()))]),
    dict(name="timer_post_generic_text", kind="observe", binding=dict(recent=["tr"]),
         rows=[row(origin="timer", post={"post_id": "p1"}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=0, deep=deep(1, "lost"), core=dict(window=closed()))]),
    # --- policy --------------------------------------------------------------------
    dict(name="policy_member_de", kind="observe", binding=dict(recent=["de"]),
         rows=[row(role="member", text=DE, intake_text=DE)],
         steps=[dict(at=0, deep=deep(1, "failed", "policy", refused_model="gpt-x.2"), core=dict(window=closed()))]),
    dict(name="policy_timer_unreported", kind="observe",
         rows=[row(origin="timer", timer={"label": "T"}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=0, deep=deep(1, "cancelled", "policy", provider="bad provider!"),
                     core=dict(window=closed()))]),
    dict(name="policy_not_own_run", kind="observe",
         rows=[row()],
         steps=[dict(at=0, own_deep=False, ids=[run(2)], deep=deep(1, "failed", "policy"),
                     core=dict(window=window(1, "active")))]),
    # --- model recovery ------------------------------------------------------------
    dict(name="model_unavailable_member_not_safe", kind="observe", binding=dict(recent=["tr"]),
         rows=[row(role="member", text=TR, intake_text=TR, steered=["@1"]),
               dict(role="member", text="ek", phase="completed", absorbed_into="@0")],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"), caught_up=False,
                     core=dict(window=closed())),
                dict(at=1, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=window(1, "active"))),
                dict(at=151, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=window(1, "active")))]),
    dict(name="model_unavailable_owner_retried", kind="observe", binding=dict(recent=["de"]),
         rows=[row(text=DE, intake_text=DE)],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window={"error": 409}, settings=SETTINGS)),
                dict(at=20, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=closed(), settings=SETTINGS,
                               settings_after_switch=dict(SETTINGS, model="gpt-5.4", revision=8,
                                                          reasoning_effort="xhigh"),
                               switch_history=[{"kind": "switch", "layer": "deep", "reason": "owner",
                                                "changed": [{"conversation": CONVERSATION,
                                                             "after": {"provider": "codex", "model": "gpt-x.2",
                                                                       "effort": "high"},
                                                             "revision": 7,
                                                             "before": {"provider": "codex",
                                                                        "model": "gpt-5.4", "effort": "xhigh"}}]}],
                               ))]),
    dict(name="model_unavailable_owner_default_target", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "cancelled", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=closed(), settings=SETTINGS,
                               settings_after_switch=dict(SETTINGS, model=None, revision=8))),
                dict(at=5, admit=admitted(2), deep=deep(2, "failed", "model_unavailable", refused_model="gpt-5.5"),
                     core=dict(window=closed(2), settings=dict(SETTINGS, model=None, revision=8)))]),
    dict(name="model_unavailable_reset_unconfirmed", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=closed(), settings=SETTINGS,
                               settings_after_switch=dict(SETTINGS, model=None, revision=9)))]),
    dict(name="model_unavailable_no_safe_fallback", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=closed(), settings=dict(SETTINGS, default_model="GPT-X.2")))]),
    dict(name="model_unavailable_close_unconfirmed", kind="observe", binding=dict(model_alerts={"gpt-x.2": -600}),
         rows=[row(), row(**admitted(2)), row(**admitted(3))],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=window(1, "active"), settings=SETTINGS)),
                dict(at=150, deep=deep(1, "failed", "model_unavailable", refused_model="gpt-x.2"),
                     core=dict(window=window(1, "active"), settings=SETTINGS)),
                dict(at=151, row=1, deep=deep(2, "failed", "model_unavailable", refused_model="o4-mini",
                                              provider="claude"),
                     core=dict(window=None, settings=SETTINGS)),
                dict(at=152, row=2, deep=deep(3, "failed", "model_unavailable", refused_model="o4-mini"),
                     core=dict(window=None, settings=SETTINGS))]),
    dict(name="model_unavailable_unknown_model_timer", kind="observe",
         rows=[row(origin="timer", timer={"label": "T"}, role=None, admitted_at=T0, queued_at=None)],
         steps=[dict(at=0, deep=deep(1, "failed", "model_unavailable", refused_model="fable-1",
                                     resolved_model="bad model"),
                     core=dict(window=None))]),
    # --- continuations ---------------------------------------------------------------
    dict(name="deadline_continue_then_second_stop", kind="observe", binding=dict(recent=["tr"]),
         rows=[row(text="ok", intake_text="Bu işi bitir")],
         steps=[dict(at=0, deep=deep(1, "cancelled", actual_model="gpt-x.2", actual_reasoning_effort="high"),
                     core=dict(window=window(1, "closed", int(T0 * 1000) - 10_000), settings=SETTINGS)),
                dict(at=5, admit=admitted(2), deep=deep(2, "stopped"),
                     core=dict(window=window(2, "closed", int(T0 * 1000)), settings=SETTINGS))]),
    dict(name="deadline_not_reached_refuses", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "cancelled"),
                     core=dict(window=window(1, "active", int(T0 * 1000) + 31_000), settings=SETTINGS))]),
    dict(name="deadline_boundary_continues", kind="observe",
         rows=[row(role="member", intake_text="[WhatsApp: x] Author: do it")],
         steps=[dict(at=0.25, deep=deep(1, "interrupted"),
                     core=dict(window=window(1, "retiring", int(T0 * 1000) + 30_250), settings=SETTINGS))]),
    dict(name="blocked_legacy_row", kind="observe", binding=dict(recent=["de"]),
         rows=[row(role="member", text="ok", blocked="window_refused")],
         steps=[dict(at=0, core=dict(window=closed()))]),
    dict(name="server_continue_from_first_state", kind="observe", binding=dict(recent=["de"]),
         rows=[row(steered=["@1"]),
               dict(role="owner", text="Und das hier", phase="completed", absorbed_into="@0")],
         steps=[dict(at=0, deep=deep(1, "interrupted", provider="claude"),
                     core=dict(window=window(1, "reconciliation_required"),
                               settings=dict(SETTINGS, provider="claude"))),
                ]),
    dict(name="server_continue_later_state", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "stopped"), caught_up=False,
                     core=dict(window=window(1, "active"), settings=SETTINGS)),
                dict(at=1, deep=deep(1, "stopped"),
                     core=dict(window=window(1, "reconciliation_required"), settings=SETTINGS))]),
    dict(name="release_continue_with_carry", kind="observe", binding=dict(release=True, recent=["en"]),
         rows=[row(),
               dict(role="owner", text="second", intake_text="second", **admitted(2, 101)),
               dict(role="owner", text="third", intake_text="third", **admitted(3, 102)),
               dict(role="member", author="other", text="not mine", intake_text="nm", **admitted(4, 103)),
               dict(role="owner", text="fourth", intake_text="fourth", **admitted(5, 104))],
         steps=[dict(at=0, deep=deep(1, "stopped"),
                     core=dict(window=window(1, "retiring"), settings=SETTINGS, released=[run(1)])),
                dict(at=10, deep=deep(1, "stopped"),
                     core=dict(window=closed(), settings=SETTINGS, released=[run(1)],
                               held={message(2): {"boundary_run_id": run(1)}, message(3): {"boundary_run_id": run(1)},
                                     message(5): {"boundary_run_id": run(6)}},
                               retire={message(2): "retired", message(3): "retired"}))]),
    dict(name="release_continue_carry_wait_expires", kind="observe", binding=dict(release=True),
         rows=[row(), dict(role="owner", text="second", intake_text="second", **admitted(2, 101))],
         steps=[dict(at=0, deep=deep(1, "stopped"),
                     core=dict(window=window(1, "retiring"), settings=SETTINGS, released=[run(1)])),
                dict(at=201, deep=deep(1, "stopped"),
                     core=dict(window=window(1, "retiring"), settings=SETTINGS, released=[run(1)],
                               held={message(2): {"boundary_run_id": run(1)}},
                               queue=[{"input_event_id": event(2), "state": "queued"}]))]),
    dict(name="continuation_lineage_unknown", kind="observe",
         rows=[row()],
         steps=[dict(at=0, deep=deep(1, "cancelled", provider=None),
                     core=dict(window=window(1, "closed", int(T0 * 1000)), settings=SETTINGS))]),
    dict(name="continuation_provider_changed", kind="observe", binding=dict(recent=["de"]),
         rows=[row(role="member", text=DE)],
         steps=[dict(at=0, deep=deep(1, "cancelled"),
                     core=dict(window=window(1, "closed", int(T0 * 1000)), settings=dict(SETTINGS, provider="claude")))]),
    dict(name="deep_group_continuation_text", kind="observe",
         rows=[row(deep_group={"inputs": ["@1", "@2"]}),
               dict(role="owner", text="grouped one", intake_text="grouped one", phase="completed",
                    absorbed_into="@0"),
               dict(role="owner", text="   ", phase="completed", absorbed_into="@0")],
         steps=[dict(at=0, deep=deep(1, "cancelled"),
                     core=dict(window=window(1, "closed", int(T0 * 1000)), settings=SETTINGS))]),
    # --- input expiry ----------------------------------------------------------------
    dict(name="expire_stale_queue", kind="expire", binding=dict(recent=["tr"]),
         rows=[dict(role="owner", text=TR, phase="running", intake={"message_id": message(1)},
                    transport_activity={"observed_at_ms": int(T0 * 1000) + 950_000, "deep_running": True},
                    window={"window_id": window_id(1)}),
               dict(role="owner", text="sonra"),
               dict(role="member", text="later", phase="admitted"),
               dict(origin="timer", text="timer", role=None),
               dict(role="owner", text="w", phase="waiting_for_window", window_request={"k": 1}),
               dict(role="owner", text="w2", phase="admitted", window_request={"k": 2}),
               dict(role="owner", text="w3", phase="waiting_for_window", window_request={"k": 3},
                    window_refusal={"code": "busy"}),
               dict(role="owner", text="nq", queued_at=None),
               dict(role="owner", text="blocked", blocked="legacy")],
         steps=[dict(at=1000, max_age_s=1800),
                dict(at=1900, max_age_s=1800),
                dict(at=2000, max_age_s=1800, held=True),
                dict(at=2121, max_age_s=1800),
                dict(at=3700, max_age_s=1800),
                dict(at=3800, max_age_s=1800),
                dict(at=3801, max_age_s=1800),
                dict(at=4000, max_age_s=600)]),
    # --- auto-steer notices ------------------------------------------------------------
    dict(name="steer_delivery_unknown", kind="steer", binding=dict(recent=["tr"]),
         rows=[row(text=TR), dict(role="owner", text=TR, phase="steering",
                                  steer={"request": {"control": {"request_key": "auto-steer:x"}}, "head": "@0",
                                         "run_id": run(1), "mode": "question", "decided_at": T0,
                                         "receipt": {"message_id": message(9), "disposition": "reserved"},
                                         "receipt_at": T0})],
         steps=[dict(at=10, row=1, core=dict(steering={"state": "delivery_unknown", "written_bytes": 5,
                                                      "receipt": {"request_key": "auto-steer:x"}},
                                            runs=[deep(1, "running")])),
                dict(at=20, row=1, core=dict(steering={"state": "delivery_unknown", "written_bytes": 5,
                                                      "receipt": {"request_key": "auto-steer:x"}},
                                            runs=[deep(1, "completed")]))]),
    dict(name="steer_queued_unretired", kind="steer", binding=dict(recent=["de"]),
         rows=[row(text=DE), dict(role="owner", text=DE, phase="steering",
                                  steer={"request": {"control": {"request_key": "auto-steer:y"}}, "head": "@0",
                                         "run_id": run(1), "mode": "running", "decided_at": T0,
                                         "receipt": {"message_id": message(8), "disposition": "queued_ordered"},
                                         "receipt_at": T0})],
         steps=[dict(at=10, row=1, core=dict(steering={"state": "queued", "written_bytes": 0,
                                                      "receipt": {"request_key": "auto-steer:y"}}))]),
    dict(name="steer_queued_retired_falls_back", kind="steer",
         rows=[row(), dict(role="owner", text="x", phase="steering",
                           steer={"request": {"control": {"request_key": "auto-steer:z"}}, "head": "@0",
                                  "run_id": run(1), "mode": "running", "decided_at": T0,
                                  "receipt": {"message_id": message(7), "disposition": "queued_ordered"},
                                  "receipt_at": T0})],
         steps=[dict(at=10, row=1, core=dict(steering={"state": "queued", "written_bytes": 0,
                                                      "receipt": {"request_key": "auto-steer:z"}},
                                            retire={message(7): "retired"}))]),
    dict(name="steer_not_written_and_hold_expiry", kind="steer",
         rows=[row(), dict(role="owner", text="x", phase="steering",
                           steer={"request": {"control": {"request_key": "auto-steer:w"}}, "head": "@0",
                                  "run_id": run(1), "mode": "question", "decided_at": T0,
                                  "receipt": {"message_id": message(6), "disposition": "reserved"},
                                  "receipt_at": T0}),
               dict(role="owner", text="y", phase="steering",
                    steer={"request": {"control": {"request_key": "auto-steer:v"}}, "head": "@0",
                           "run_id": run(1), "mode": "question", "decided_at": T0,
                           "receipt": {"message_id": message(4), "disposition": "reserved"}, "receipt_at": T0})],
         steps=[dict(at=10, row=1, core=dict(steering={"state": "delivery_unknown", "written_bytes": 0,
                                                      "receipt": {"request_key": "auto-steer:w"}},
                                            runs=[deep(1, "failed")])),
                dict(at=1199, row=2, core=dict(steering={"state": "delivery_unknown", "written_bytes": 3,
                                                        "receipt": {"request_key": "auto-steer:v"}},
                                              runs=[deep(1, "running")])),
                dict(at=1200, row=2, core=dict(steering={"state": "delivery_unknown", "written_bytes": 3,
                                                        "receipt": {"request_key": "auto-steer:v"}},
                                              runs=[deep(1, "running")]))]),
    dict(name="steer_reserved_and_acknowledged", kind="steer",
         rows=[row(), dict(role="owner", text="x", phase="steering",
                           steer={"request": {"control": {"request_key": "auto-steer:u"}}, "head": "@0",
                                  "run_id": run(1), "mode": "question", "decided_at": T0,
                                  "receipt": {"message_id": message(5), "disposition": "reserved"},
                                  "receipt_at": T0})],
         steps=[dict(at=10, row=1, core=dict(steering={"state": "reserved", "written_bytes": 0,
                                                      "receipt": {"request_key": "auto-steer:u"}},
                                            runs=[deep(1, "running")])),
                dict(at=20, row=1, core=dict(steering={"state": "acknowledged", "written_bytes": 9,
                                                      "receipt": {"request_key": "auto-steer:u"}},
                                            runs=[deep(1, "running")]))]),
]


def constants():
    return {
        "max_age_s": recovery.MAX_AGE_S, "legacy_continued_margin_s": recovery.LEGACY_CONTINUED_MARGIN_S,
        "retry_backoff_s": list(recovery.RETRY_BACKOFF_S), "retire_wait_s": recovery.RETIRE_WAIT_S,
        "ended_confirm_s": recovery.ENDED_CONFIRM_S, "orphan_grace_s": worker_module.ORPHAN_GRACE_S,
        "deadline_slack_ms": worker_module.DEADLINE_SLACK_MS,
        "progress_report_wait_s": worker_module.PROGRESS_REPORT_WAIT_S,
        "deep_terminal_phases": list(worker_module.DEEP_TERMINAL_PHASES),
        "deadline_stop_phases": list(worker_module.DEADLINE_STOP_PHASES),
        "continue_prefix": worker_module.CONTINUE_PREFIX, "release_prefix": worker_module.RELEASE_PREFIX,
        "server_prefix": worker_module.SERVER_PREFIX, "close_wait_s": model_recovery.CLOSE_WAIT_S,
        "alert_cooldown_s": model_recovery.COOLDOWN_S, "carry_wait_s": held_carry.CARRY_WAIT_S,
        "max_carry": held_carry.MAX_CARRY, "carry_text_max_bytes": held_carry.CARRY_TEXT_MAX_BYTES,
        "carry_note": held_carry.NOTE, "steer_carry_note": auto_steer.CARRY_NOTE,
        "group_carry_note": worker_module.deep_group.CARRY_NOTE,
        "default_max_input_age_s": ledger_module.DEFAULT_MAX_INPUT_AGE_S,
        "live_head_activity_s": ledger_module.LIVE_HEAD_ACTIVITY_S,
        "waiting_behind_stamp_s": ledger_module.WAITING_BEHIND_STAMP_S,
        "steer_max_hold_s": auto_steer.STEER_MAX_HOLD_S, "reserved_grace_s": auto_steer.RESERVED_GRACE_S,
        "conversation": CONVERSATION, "t0": T0,
    }


def generate(tmp):
    with mock.patch("time.time", clock.time), mock.patch("time.monotonic", clock.monotonic), \
            mock.patch("uuid.uuid4", fake_uuid4), mock.patch.object(release_interruption, "recorded", recorded):
        uuid_counter[0] = 0
        timelines = [run_timeline(tmp, index, timeline) for index, timeline in enumerate(TIMELINES)]
    return {"constants": constants(), "timelines": timelines}


def main():
    parent = args.tmp_dir
    if parent is not None:
        parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        fixture = generate(tmp)
    text = json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        if FIXTURE.read_text() != text:
            print("recovery.json differs from the pinned adapter", file=sys.stderr)
            return 1
        return 0
    FIXTURE.write_text(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
