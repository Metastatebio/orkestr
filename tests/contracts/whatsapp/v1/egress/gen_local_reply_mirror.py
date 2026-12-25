"""Freeze the pinned adapter's local reply group copies for Core's parity tests.

Exports a final (or refusal notice) of a locally queued input through the real
`Ledger._export` on a temporary ledger, which calls
`local_reply_mirror.wanted` and `copy`, and records what `Ledger.listing()`
hands V1 for the copy: its pseudo timer parent and its export. Covers each
local role, connected assistants and their label, silent finals, files,
refusal notices, path scrubbing, the routine footers and the chat language.
`--check` fails when the committed fixture no longer matches the adapter. Run
with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import json
from pathlib import Path
import sys
import tempfile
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

from v2.compat.v1_runtime import local_inputs, notices  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402
sys.path.insert(0, str(Path(__file__).resolve().parent))
import core_wording  # noqa: E402

core_wording.apply()

FIXTURE = Path(__file__).with_name("local_reply_mirror.json")
SCOPE = {"public_thread_id": "thread-fixture", "chat_id": "120363000000000001@g.us",
         "account_id": "account-fixture", "remote_thread_id": "11111111-2222-4333-8444-555555555555"}
GOALS = "—\n*Goals* · 2 open · next: Ship the fixture"
FOOTER = {"text": "—\n*Needs you here (1)*\n1 · Approve the synthetic plan", "items": [{"n": 1}],
          "work": "—\n*This thread*\n\U0001f535 Working · Synthetic task"}
INPUT = "0d0d0d0d-0000-4000-8000-000000000001"
REPLY = "0e0e0e0e-0000-4000-8000-000000000001"


class GoalCache:
    def line(self, rewrite):
        return rewrite(GOALS)


CASES = []


def case(name, author, text, request="Please check the build status for me", **fields):
    value = {"name": name, "author": author, "text": text, "request": request, "notice": False,
             "no_reply": False, "files": [], "scrub_paths": False, "routine": False, "footer": False,
             "history": [], "origin": None, "kind": "final", "identity": {}}
    value.update(fields)
    CASES.append(value)


def origin(role, label="Planner", source="cli", group_reply=True, **config):
    """The pinned author the adapter derives for one local input."""
    body = {"publicThreadId": "thread-fixture", "chatId": SCOPE["chat_id"], "accountId": SCOPE["account_id"],
            "connector": "orkestr-v1", "role": "user", "source": source,
            "origin": {"role": role, "label": label, "groupReply": group_reply}}
    settings = {"public_thread_id": "thread-fixture", "chat_id": SCOPE["chat_id"],
                "account_id": SCOPE["account_id"]}
    settings.update(config)
    return local_inputs.author(settings, body)


def build():
    owner = origin("owner", label="Can")
    agent = origin("agent", label="Planner")
    external = origin("external", label="Gmail watch", source="gmail.watch")
    bridge = origin("agent", label="Other thread", source=local_inputs.CONNECTED_ASSISTANT_SOURCE,
                    connected_assistant_label="Moteks desk")
    bridge_plain = origin("agent", label="Other thread", source=local_inputs.CONNECTED_ASSISTANT_SOURCE)
    bridge_path = origin("agent", label="Other thread", source=local_inputs.CONNECTED_ASSISTANT_SOURCE,
                         connected_assistant_label="see /home/orkestr/notes.md")
    case("owner_reply", owner, "  The build is green.  ")
    case("agent_reply", agent, "Done: 3 files changed.")
    case("external_no_excerpt", external, "Summary of the mail.")
    case("connected_assistant", bridge, "Answer for the other thread.")
    case("connected_assistant_no_label", bridge_plain, "Answer.")
    case("connected_assistant_label_scrubbed", bridge_path, "Answer.", scrub_paths=True)
    case("connected_assistant_label_kept_unscrubbed", bridge_path, "Answer.")
    case("connected_assistant_silent", bridge, "NO_REPLY")
    case("connected_assistant_blank", bridge, "  \n")
    case("connected_assistant_silent_with_files", bridge, "NO_REPLY", files=[{"filename": "a.txt"}])
    case("owner_silent_not_copied", owner, "NO_REPLY")
    case("no_reply_flag_not_copied", agent, "Some text", no_reply=True)
    case("group_reply_off", origin("owner", group_reply=False), "Hidden")
    case("binding_mirror_off", origin("owner", local_reply_mirror=False), "Hidden")
    case("label_missing_defaults", dict(owner, label=None), "Reply")
    case("long_request_excerpt", agent, "Reply", request="word " * 40 + "\n\tend")
    case("excerpt_cut_at_space", agent, "Reply", request="a" * 79 + " bbbb")
    case("blank_request", agent, "Reply", request="  \n ")
    case("files_listed", agent, "Here are the files.", files=[
        {"filename": "report.pdf"}, {"name": "data  set.csv"}, {"filename": "report.pdf"}, {"filename": ""},
        {"filename": "x" * 130}])
    case("many_files", agent, "Files.", files=[{"filename": "f%d.txt" % n} for n in range(10)])
    case("refusal_notice", owner, "A technical problem kept this message from being processed.",
         notice=True, routine=True)
    case("routine_footers", owner, "Reply with footers.", routine=True, footer=True)
    case("footer_without_routine", owner, "Reply with footer.", footer=True)
    case("paths_scrubbed", agent, "See /home/orkestr/report.md and [log](/var/log/x.txt).",
         request="Open /home/orkestr/input.txt please", scrub_paths=True)
    case("paths_neutralised", agent, "See /home/orkestr/report.md and [log](/var/log/x.txt).",
         request="Open /home/orkestr/input.txt please")
    case("turkish_request", owner, "Tamam.", request="Bunu bir kontrol eder misin lütfen")
    case("german_history", agent, "Erledigt.", request="ok",
         history=["Kannst du das bitte machen", "Ich bin hier und du nicht"])
    case("timer_origin_not_copied", owner, "Timer reply", origin="timer")
    case("member_not_copied", {"role": "member", "group_mirror": True}, "Member reply")
    case("progress_not_copied", owner, "Progress", kind="progress")
    case("identity_copied", agent, "Reply", identity={"provider": "codex", "model": "gpt-6.1-sol",
                                                       "layer": "deep", "identitySource": "run"})


def run(spec, directory):
    path = Path(directory) / ("ledger-%s.sqlite3" % uuid.uuid4().hex)
    ledger = Ledger(path, SCOPE)
    ledger.scrub_paths = spec["scrub_paths"]
    ledger.goal_footer = spec["routine"]
    ledger.goal_footer_cache = GoalCache() if spec["routine"] else None
    data = {"remote_id": INPUT, "public_id": "public-" + INPUT, "origin": spec["origin"], "text": spec["request"],
            "author": spec["author"], "phase": "completed"}
    message = {"id": REPLY, "role": "assistant", "state": "completed", "phase": "final_answer",
               "source": "rust-v2-adapter" if spec["notice"] else "rust-v2-pilot", "parentMessageId": INPUT,
               "text": spec["text"]}
    message.update(spec["identity"])
    if spec["notice"]:
        message["kind"] = "notice"
    if spec["no_reply"]:
        message["noReply"] = True
    if spec["files"]:
        message["attachments"] = spec["files"]
    with ledger.connect() as db:
        db.execute("BEGIN IMMEDIATE")
        for text in spec["history"]:
            notices.remember(db, text, "owner")
        ledger._export(db, data, spec["kind"], "final:" + INPUT, message,
                       group_footer=FOOTER if spec["footer"] else None)
    rows = ledger.listing(500)["messages"]
    out, parent = None, None
    for row in rows:
        if row["role"] == "user":
            parent = row
            continue
        if parent and parent.get("timerSourceId") == "local-reply":
            out = {"parent": {"remote_id": parent["id"], "label": parent["text"],
                              "timer_source_id": parent.get("timerSourceId")},
                   "id": row["id"], "text": row["text"], "kind": row.get("kind"), "source": row.get("source"),
                   "identity": {k: row.get(k) for k in ("provider", "model", "observedReasoningEffort", "layer",
                                                       "identitySource") if row.get(k)}}
    return {"copy": out, "message_text": message["text"]}


def main():
    build()
    with tempfile.TemporaryDirectory(dir=args.tmp_dir) as directory:
        for spec in CASES:
            spec["expect"] = run(spec, directory)
    fixture = {"source": "compat/v1_runtime/local_reply_mirror.py via Ledger._export and Ledger.listing",
               "generator": "tests/contracts/whatsapp/v1/egress/gen_local_reply_mirror.py",
               "input": INPUT, "reply": REPLY, "goals": GOALS, "footer": FOOTER, "cases": CASES}
    output = json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        current = FIXTURE.read_text() if FIXTURE.exists() else ""
        if current != output:
            sys.exit("local_reply_mirror.json differs from the pinned adapter output (%d cases)" % len(CASES))
        print("local_reply_mirror.json matches (%d cases)" % len(CASES))
    else:
        FIXTURE.write_text(output)
        print("wrote local_reply_mirror.json (%d cases)" % len(CASES))


main()
