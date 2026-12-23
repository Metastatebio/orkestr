"""A timer occurrence that a release cut holds waits for Core's release.
An occurrence Core lists as held is kept open until Core releases it after the restart,
instead of being closed at once, so its reply still reaches WhatsApp.
Retires: W3-09/W3-10
"""
import sys
import time

from . import recovery
from .release_interruption import record as release_record

PHASE = "waiting_for_cut_release"
# Core's resume wait after its restart (apps/server cut_release.rs
# RESUME_WAIT_MS), plus slack for its next pass and this adapter's.
RESUME_WAIT_S = 6 * 60
SLACK_S = 3 * 60
# No restart seen: an aborted train's drain releases the cut instead.
UNSEEN_WAIT_S = 30 * 60
EXPIRY_SLACK_S = RESUME_WAIT_S + SLACK_S
# Intents Core restores or still holds queued (cut_release.rs `releasable`).
RELEASABLE = ("queued", "withdrawn")


def clock():
    return time.time()


def release_cut(worker, hold):
    """The Root record that makes `hold` a release cut's Stop boundary
    (`recovery.release_hold`), else None: another Stop holds it."""
    return release_record(getattr(worker, "release_interruption_dir", None),
                          getattr(worker.client, "conversation", None), (hold or {}).get("boundary_run_id"))


def listed(worker, sequence, message):
    """The occurrence's row in Core's timer-inputs listing, read again."""
    rows = [row for row in worker.timer_inputs(sequence - 1, 1) if row["message_id"] == message]
    return rows[0] if len(rows) == 1 else None


def released_meanwhile(worker, sequence, message):
    """Core released the hold between the listing and the hold read."""
    current = listed(worker, sequence, message)
    return current is not None and not current.get("held")


def deadline(mark):
    """When Core no longer releases the cut's holds (seconds)."""
    up = mark.get("core_up")
    end = up + RESUME_WAIT_S + SLACK_S if up is not None else mark["since"] + UNSEEN_WAIT_S
    expires = mark.get("expires")
    return min(end, expires + EXPIRY_SLACK_S) if expires is not None else end


def waits(worker, data, row):
    """For an occurrence Core lists as `held`: True to keep it open (waiting
    for Core's release, or released meanwhile); False when it closes."""
    now = clock()
    mark = data.get("cut_hold")
    state, hold = recovery.hold_row(worker, data)
    if state == "unknown":
        if mark:
            return keep(worker, data, mark, now)  # A failed read never ends a cut's wait.
        recovery.log(worker, "timer_closed_hold_unknown", data, alert=True)
        return False
    if state != "held":
        if released_meanwhile(worker, data["intake"]["sequence"], data["intake"]["message_id"]):
            recovery.log(worker, "timer_hold_released_meanwhile", data)
            return True  # The next pass takes the ordinary path.
        if mark:
            recovery.log(worker, "timer_cut_hold_closed", data, alert=True, reason="not_stop_held",
                         run=mark.get("run_id"))
        return False
    run = hold.get("boundary_run_id")
    new = not (mark and mark.get("run_id") == run)
    if new:
        value = release_cut(worker, hold)
        if value is None:
            # The owner's or an operator's Stop, or a forced release (no Root
            # record): the adapter cannot tell them apart. Logged, not alerted.
            recovery.log(worker, "timer_cut_hold_closed", data, reason="no_root_record", run=run)
            return False
        mark = {"run_id": run, "boundary_event_id": hold.get("boundary_event_id"),
                "since": min(now, value["interrupted_at_ms"] / 1000), "expires": value["expires_at_ms"] / 1000,
                "source": value["release_source"]}
        data["cut_hold"] = mark
    if row.get("window") not in RELEASABLE and row.get("cut_retry_pending") is not True:
        recovery.log(worker, "timer_closed_release_hold", data, alert=True, reason="not_releasable",
                     run=run, window=row.get("window") or "none")
        return False
    return keep(worker, data, mark, now, new)


def keep(worker, data, mark, now, changed=False):
    if "core_up" not in mark and mark.get("source") and getattr(worker.client, "source", None) == mark["source"]:
        # This pass read Core running the release's source: it restarted.
        mark["core_up"], changed = now, True
    if now >= deadline(mark):
        recovery.log(worker, "timer_cut_release_wait_expired", data, alert=True, run=mark.get("run_id"),
                     waited_s=int(now - mark["since"]), restart_seen="yes" if "core_up" in mark else "no")
        return False
    if data.get("phase") != PHASE or changed:
        logged, data["phase"] = data.get("phase") == PHASE, PHASE
        worker.ledger.save(data)
        if not logged:
            recovery.log(worker, "timer_waiting_for_cut_release", data, run=mark.get("run_id"))
    return True


def retry_wait(worker, data):
    """Observe Core's retry of an already-dispatched timer without opening a window."""
    intake = data["intake"]
    row = listed(worker, intake["sequence"], intake["message_id"])
    if row is None or row["event_id"] != intake["event_id"]:
        return False
    if row.get("held") and row.get("cut_retry_pending") is True:
        return waits(worker, data, row)
    if not row.get("held"):
        released(worker, data)
    return row.get("window") == "queued"


def never_runs(worker, data):
    """Core lists the occurrence held, but no Stop holds it: it was retired or
    its timer was disabled. It closes without a notice."""
    row = listed(worker, data["intake"]["sequence"], data["intake"]["message_id"])
    return bool(row and row.get("held")) and recovery.hold_row(worker, data)[0] == "not_held"


def released(worker, data):
    """Core released the hold this occurrence waited for (logged once)."""
    mark = data.get("cut_hold")
    if mark and "released_at" not in mark:
        mark["released_at"] = clock()
        worker.ledger.save(data)
        recovery.log(worker, "timer_cut_hold_released", data, run=mark.get("run_id"))


def adopt(worker, row):
    """Whether discovery adopts an occurrence Core lists as held: one a
    release cut holds, one Core released meanwhile, and one whose hold cannot
    be read (the wait decides, and alerts when it closes one). Any other held
    occurrence is skipped, as before."""
    state, hold = recovery.hold_row(worker, {"intake": {"message_id": row["message_id"]}})
    if state == "unknown":
        return True
    if state != "held":
        return released_meanwhile(worker, row["sequence"], row["message_id"])
    if release_cut(worker, hold) is not None:
        return True
    # Never adopted, as before; a forced release cannot be told apart.
    print("orkestr-v2-wa-adapter timer_cut_hold_closed conversation=%s message=%s reason=no_root_record run=%s"
          % (getattr(worker.client, "conversation", "?"), row["message_id"], hold.get("boundary_run_id")),
          file=sys.stderr, flush=True)
    return False
