"""Freeze the pinned adapter's work notices for Core's parity tests.

Drives the real `work_notices.observe`, `work_delivery.admit`,
`Ledger.acknowledge` (with `work_delivery.receipt`) and `Ledger.enqueue_post`
for coordinator background posts on a temporary ledger, over scripted
`/ledger/whatsapp-activity` pages and an injected clock. The chat's status
slot and in-transit answers (`activity.status_slot_free`,
`activity.chat_answers`) are scripted per step: they belong to every status
output of the chat, not to work notices alone. Each step records the notice
exported, the notices withdrawn and the admission and receipt results.
`--check` fails when the committed fixture no longer matches the adapter. Run
with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import json
from pathlib import Path
import sys
import tempfile
import time
import types
from unittest.mock import patch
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

from v2.compat.v1_runtime import activity, work_delivery, work_notices  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402

FIXTURE = Path(__file__).with_name("work_notices.json")
CONVERSATION = "c0c0c0c0-0000-4000-8000-0000000000aa"
SCOPE = {"public_thread_id": "thread-fixture", "chat_id": "120363000000000001@g.us",
         "account_id": "account-fixture", "remote_thread_id": "11111111-2222-4333-8444-555555555555",
         "conversation_id": CONVERSATION}
T0 = 1_800_000_000


def task(n):
    return "7a5c0000-0000-4000-8000-%012d" % n


def row(n, state, title=None, expires=900, **fields):
    """A page row; `expires` seconds after T0 (None: no expiry)."""
    value = {"task": task(n), "state": state, "title": title or "Task %d" % n}
    if expires is not None:
        value["expires_ms"] = (T0 + expires) * 1000
    value.update(fields)
    return value


SCENARIOS = []


def scenario(name, steps):
    SCENARIOS.append({"name": name, "steps": steps})


def observe(at, rows, free=True, transit=False):
    return {"op": "observe", "at": at, "rows": rows, "free": free, "transit": transit}


def ack(at, notice, outcome="delivered", stamp=None, ids=True):
    """Receipt of the `notice`-th exported notice; `stamp` seconds after T0."""
    return {"op": "ack", "at": at, "notice": notice, "outcome": outcome, "stamp": stamp, "ids": ids}


def admit(at, notice, deadline_shift=0, enabled=True, rows=None):
    return {"op": "admit", "at": at, "notice": notice, "deadline_shift": deadline_shift,
            "enabled": enabled, "rows": rows}


def build():
    run1 = [row(1, "running")]
    scenario("first_adoption_running_speaks", [
        observe(0, run1), observe(60, run1, free=False), ack(70, 0, stamp=65), observe(120, run1),
        observe(400, run1), ack(410, 1, stamp=405), observe(460, run1), observe(720, run1)])
    scenario("first_adoption_silent_for_waits", [
        observe(0, [row(1, "verified", result="Done", progress_ms=(T0 - 10) * 1000),
                    row(2, "decision"), row(3, "blocked", detail="Needs keys")]),
        observe(60, [row(1, "verified", result="Done", progress_ms=(T0 - 10) * 1000),
                     row(2, "decision"), row(3, "blocked", detail="Needs keys")])])
    fresh = [row(1, "running", expires=2000)]
    scenario("fresh_transitions", [
        observe(0, fresh), ack(10, 0, stamp=5),
        observe(100, [row(1, "verified", result="Image built", progress_ms=(T0 + 90) * 1000, expires=2000)]),
        ack(110, 1, stamp=105),
        observe(200, [row(1, "verified", result="Image built", progress_ms=(T0 + 90) * 1000, expires=2000),
                      row(2, "decision", expires=2000)]),
        ack(210, 2, stamp=206),
        observe(300, [row(2, "decision", expires=2000), row(3, "blocked", actor="Agent", detail="Waiting on keys"),
                      row(4, "waiting", detail="Paused"), row(5, "waiting", detail="Review pending")]),
    ])
    scenario("no_active_run_after_running", [
        observe(0, [row(1, "running", expires=3000)]), ack(5, 0, stamp=5),
        observe(100, [row(1, "waiting", detail="Next · Deploy", expires=3000)]),
        observe(160, [row(1, "waiting", detail="Next · Deploy", expires=3000)]),
        observe(200, [row(2, "running", expires=3000)]), ack(205, 1, stamp=205),
        observe(300, [row(2, "blocked", detail="No active run", expires=3000)]),
        observe(400, [row(3, "waiting", detail="No active run", expires=3000)])])
    still = [row(1, "running", expires=5000)]
    scenario("still_working_with_verified_result", [
        observe(0, still), ack(5, 0, stamp=5),
        observe(320, [row(1, "running", expires=5000, result="Half done", progress_ms=(T0 + 200) * 1000)]),
        ack(325, 1, stamp=330),
        observe(700, [row(1, "running", expires=5000, result="Half done", progress_ms=(T0 + 200) * 1000)]),
        observe(1100, [row(1, "running", expires=5000, result="More", progress_ms=(T0 + 1000) * 1000)])])
    six = [row(n, state, expires=600 + n) for n, state in
           ((1, "running"), (2, "waiting"), (3, "verified"), (4, "decision"), (5, "blocked"), (6, "running"))]
    for item in six:
        item.setdefault("detail", "Detail %s" % item["task"][-1]) if item["state"] in ("waiting", "blocked") else None
    six[2]["progress_ms"] = (T0 - 5) * 1000
    scenario("batch_order_and_limit", [
        observe(0, [row(9, "running", expires=4000)]), ack(5, 0, stamp=5),
        observe(100, six + [row(9, "running", expires=4000)])])
    scenario("slot_and_transit", [
        observe(0, run1, free=False), observe(10, run1, transit=True), observe(20, run1)])
    scenario("retire_on_change_and_expiry", [
        observe(0, run1), observe(30, [row(1, "running", title="Renamed")], free=False),
        observe(60, [row(1, "running", title="Renamed")]), observe(901, [row(1, "running", title="Renamed")])])
    scenario("disabled_page_retires_and_forgets", [
        observe(0, run1), observe(30, None), observe(60, run1)])
    scenario("admission", [
        observe(0, run1), admit(10, 0, deadline_shift=1), admit(10, 0, enabled=False), admit(10, 0),
        admit(11, 0), ack(20, 0, stamp=15), admit(21, 0),
        observe(100, [row(2, "running")]), admit(150, 1, rows=[row(2, "running", title="Changed")]),
        admit(401, 1), observe(402, [row(2, "running")])])
    scenario("claimed_notice_fenced_when_withdrawn", [
        observe(0, run1), admit(5, 0), observe(30, [row(1, "running", title="Other")]),
        observe(60, run1), observe(120, run1), observe(200, [row(1, "running", title="Third")])])
    scenario("uncertain_and_unstamped_receipts", [
        observe(0, run1), ack(5, 0, outcome="uncertain", stamp=None),
        observe(60, run1), observe(120, [row(1, "running", title="Next")]), ack(125, 1, stamp=None, ids=True),
        observe(180, [row(1, "running", title="Next")]), observe(240, [row(1, "running", title="Last")]),
        ack(245, 2, outcome="failed", stamp=None, ids=False), observe(300, [row(1, "running", title="Last")])])
    scenario("late_receipt_on_withdrawn", [
        observe(0, run1), observe(30, [row(1, "running", title="Changed")]), ack(40, 0, stamp=35),
        observe(400, [row(1, "running", title="Changed")])])
    scenario("baseline_kept_within_interval", [
        observe(0, [row(1, "waiting", detail="Review", expires=None)]),
        observe(100, [row(1, "waiting", detail="Review", expires=None)]),
        observe(200, [row(1, "waiting", detail="Review again", expires=None)]),
        observe(800, [row(1, "waiting", detail="Review later", expires=None)]),
        observe(900, [row(1, "waiting", detail="Review last", expires=None)])])
    scenario("invalid_pages_change_nothing", [
        observe(0, run1),
        observe(10, [{"task": "not-a-uuid", "state": "running", "title": "x", "expires_ms": (T0 + 900) * 1000}]),
        observe(20, [row(1, "running", expires=None)]), observe(30, [row(1, "unknown")]),
        observe(40, [row(1, "running", title=" ")]), observe(50, [row(1, "running", title="Tab\there")]),
        observe(60, [row(1, "running", progress_ms=(T0 + 61) * 1000)]),
        observe(70, [row(1, "running", title="x" * 161)]), observe(80, [row(1, "running")] * 2),
        observe(90, [row(1, "running", progress_ms=True)]),
        observe(100, [row(1, "running", title="Ünïcödé · ok ✓ \U0001f680")])])
    scenario("expired_rows_dropped", [
        observe(0, [row(1, "running", expires=5), row(2, "waiting", detail="Hold", expires=50)]),
        observe(60, [row(1, "running", expires=5), row(2, "waiting", detail="Hold", expires=50)])])


def background(name, steps):
    SCENARIOS.append({"name": name, "background": True, "steps": steps})


def build_background():
    key = "codex-coordinator-background-%d-%s" % (T0, "a" * 32)
    background("background_post", [
        {"op": "post", "at": 0, "key": key},
        admit(1, 0), admit(299, 0, enabled=False), admit(299, 0, rows="disabled"), admit(299, 0),
        admit(300, 0)])
    background("background_post_bad_key", [
        {"op": "post", "at": 0, "key": "codex-coordinator-background-123-%s" % ("a" * 32)}, admit(1, 0)])
    background("background_post_future", [
        {"op": "post", "at": 0, "key": "codex-coordinator-background-%d-%s" % (T0 + 100, "b" * 32)},
        admit(50, 0), admit(150, 0)])


def page(rows):
    return {"conversation_id": CONVERSATION, "rows": rows}


def exported(ledger):
    with ledger.connect() as db:
        return db.execute("SELECT e.export_id, i.data, e.message, e.outcome FROM exports e "
                          "JOIN inputs i ON i.remote_id=e.input_id ORDER BY e.seq").fetchall()


def run(spec, directory):
    path = Path(directory) / ("ledger-%s.sqlite3" % uuid.uuid4().hex)
    ledger = Ledger(path, SCOPE)
    ledger.scrub_paths = False
    ledger.goal_footer = False
    ledger.goal_footer_cache = None
    ledger.work_notices = True
    rows_now = {"value": None}
    last = {"rows": [] if spec.get("background") else None}
    worker = types.SimpleNamespace(ledger=ledger, client=types.SimpleNamespace(conversation=CONVERSATION),
                                   work_notices=True, deep_heartbeat=True,
                                   call=lambda method, route: page(rows_now["value"]))
    config = {"progress_updates": True, "owner_only_verified": True, "participants": [],
              "public_thread_id": SCOPE["public_thread_id"], "conversation_id": CONVERSATION}
    binding = types.SimpleNamespace(state="enabled", worker=worker, ledger=ledger, config=config)
    notices, seen, results = [], set(), []
    for step in spec["steps"]:
        now = T0 + step["at"]
        result = {}
        with patch("time.time", return_value=float(now)):
            if step["op"] == "observe":
                before = {export_id: outcome for export_id, _, _, outcome in exported(ledger)}
                with patch.object(activity, "status_slot_free", return_value=step["free"]), \
                        patch.object(activity, "chat_answers", return_value=([], step["transit"])):
                    try:
                        work_notices.observe(worker, page(step["rows"]), float(now))
                        result["error"] = None
                    except (ValueError, KeyError, TypeError) as error:
                        result["error"] = type(error).__name__
                last["rows"] = step["rows"]
                rows = exported(ledger)
                result["withdrawn"] = [export_id for export_id, _, _, outcome in rows
                                       if outcome == "superseded" and before.get(export_id) != "superseded"]
                result["notice"] = None
                for export_id, data, message, _ in rows:
                    if export_id in seen:
                        continue
                    seen.add(export_id)
                    data, message = json.loads(data), json.loads(message)
                    note = data["activity_notice"]
                    notices.append((export_id, data))
                    result["notice"] = {"export_id": export_id, "parent": note["input_id"], "text": message["text"],
                                        "deadline_ms": message["workDeadlineMs"], "issued": note["issued"],
                                        "until": note["until"], "running": note["running"],
                                        "observed": note["observed"], "states": note["states"],
                                        "source_timer_id": data["timer"]["source_timer_id"]}
            elif step["op"] == "post":
                ledger.enqueue_post({"id": "post-" + spec["name"], "author": "coordinator", "label": "Coordinator",
                                     "text": "Background update", "request_key": step["key"],
                                     "created_ms": now * 1000})
                export_id, data, message, _ = exported(ledger)[-1]
                data, message = json.loads(data), json.loads(message)
                notices.append((export_id, data))
                result["deadline_ms"] = message["workDeadlineMs"]
                result["source_timer_id"] = data["timer"]["source_timer_id"]
            elif step["op"] == "admit":
                export_id, data = notices[step["notice"]]
                note = data["activity_notice"]
                rows = step["rows"]
                rows_now["value"] = None if rows == "disabled" else rows if rows is not None else last["rows"]
                worker.work_notices = step["enabled"]
                body = {"export": export_id, "parent": data["remote_id"], "thread": SCOPE["public_thread_id"],
                        "deadline": int(note["until"] * 1000) + step["deadline_shift"]}
                result["admitted"] = work_delivery.admit(binding, body)
                result["live"] = rows_now["value"]
                worker.work_notices = True
            elif step["op"] == "ack":
                export_id, data = notices[step["notice"]]
                body = {"outcome": step["outcome"], "parentPublicMessageId": data["public_id"],
                        "outboxJobId": "job-%d" % step["notice"]}
                if step["ids"]:
                    body["connectorMessageIds"] = ["provider-%d" % step["notice"]]
                if step["stamp"] is not None:
                    body["deliveredAt"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(T0 + step["stamp"]))
                try:
                    ledger.acknowledge(export_id, body)
                    result["ack"] = "ok"
                except Exception as error:  # noqa: BLE001 - the refusal code is the result
                    result["ack"] = str(error)
        results.append(result)
    return results


def main():
    build()
    build_background()
    with tempfile.TemporaryDirectory(dir=args.tmp_dir) as directory:
        for spec in SCENARIOS:
            spec["expect"] = run(spec, directory)
    fixture = {"source": "compat/v1_runtime/work_notices.py, work_delivery.py, ledger.py (enqueue_post, acknowledge)",
               "generator": "tests/contracts/whatsapp/v1/egress/gen_work_notices.py",
               "conversation": CONVERSATION, "t0": T0, "scenarios": SCENARIOS}
    output = json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        current = FIXTURE.read_text() if FIXTURE.exists() else ""
        if current != output:
            sys.exit("work_notices.json differs from the pinned adapter output (%d scenarios)" % len(SCENARIOS))
        print("work_notices.json matches (%d scenarios)" % len(SCENARIOS))
    else:
        FIXTURE.write_text(output)
        print("wrote work_notices.json (%d scenarios)" % len(SCENARIOS))


main()
