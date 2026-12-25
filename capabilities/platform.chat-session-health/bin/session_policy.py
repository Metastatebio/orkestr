"""State and alert episodes for native session size and failed-run checks."""
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

NOTIFY = 'orkestr-notify'
MB = 1_000_000
FAIL_STREAK = 3


def load_state(path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {"paths": {}, "episodes": {}}


def save_state(path, state):
    fd, temporary = tempfile.mkstemp(prefix=".state-", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as file:
            json.dump(state, file, sort_keys=True)
            file.write("\n")
            file.flush()
            os.fsync(file.fileno())
        os.replace(temporary, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        Path(temporary).unlink(missing_ok=True)


def alert_args(chat_id, chat, condition, threshold, opened_at):
    name = chat["name"]
    handoff = f"a provider handoff to a fresh session (POST /conversations/{chat_id}/provider-handoffs) while the window is closed."
    if condition == "size":
        size, path = chat["largest"]
        title = f"{name}: native session is {size / MB:.1f} MB"
        impact = "Large native sessions can stall turns if the provider refuses compaction."
        action = f"Prepare {handoff}"
        detail = f"Above the {threshold / MB:g} MB threshold"
        evidence = path if not any(char.isspace() for char in path) else "journal:orkestr-chat-session-health.service"
    else:
        evidence, occurred_at = chat["latest_failure"]
        title = f"{name}: {chat['streak']} consecutive runs failed"
        impact = "Recent turns failed before completing."
        action = f"Review the latest provider failure. If it points to the native session, prepare {handoff}"
        detail = f"Latest failed run began {occurred_at}"
    return [
        NOTIFY, "--key", f"chat-session-health:{chat_id[:8]}:{condition}", "--severity", "info",
        "--route", "digest", "--title", title, "--summary", f"{detail}. Detected {opened_at}.",
        "--impact", impact, "--action", action, "--evidence", evidence,
    ]


def prepare_episodes(chats, previous, threshold, opened_at):
    episodes = {}
    for chat_id, chat in chats.items():
        conditions = {}
        if chat["largest"] is not None and chat["largest"][0] > threshold:
            conditions["size"] = None
        if chat["streak"] >= FAIL_STREAK:
            conditions["failstreak"] = chat["last_success"]
        for condition, anchor in conditions.items():
            key = f"{chat_id}:{condition}"
            former = previous.get(key)
            if former is not None and former["anchor"] == anchor:
                episodes[key] = former
            else:
                episodes[key] = {
                    "anchor": anchor, "notified": False,
                    "args": alert_args(chat_id, chat, condition, threshold, opened_at),
                }
    return episodes


def check(chats, state, state_file, threshold, run, output=print):
    opened_at = datetime.now(timezone.utc).isoformat(timespec="microseconds")
    episodes = prepare_episodes(chats, state["episodes"], threshold, opened_at)
    state["episodes"] = episodes
    save_state(state_file, state)
    sent = failed = 0
    for episode in episodes.values():
        if episode["notified"]:
            continue
        args = episode["args"]
        title = args[args.index("--title") + 1]
        try:
            result = run(args, capture_output=True, text=True, check=True, timeout=30)
        except (OSError, subprocess.SubprocessError) as error:
            if output is not None:
                output(f"Notify failed for {title} ({type(error).__name__}); pending retry", file=sys.stderr)
            failed += 1
            continue
        episode["notified"] = True
        save_state(state_file, state)
        sent += 1
        if output is not None:
            output(f"{title} | {result.stdout.strip()}")
    if output is not None:
        output(f"Checked {len(chats)} chats; {len(episodes)} open episodes; {sent} alerts accepted; {failed} pending retries")
    return int(bool(failed))
