"""Freeze the pinned adapter's pseudo-timer exports for Core's parity tests.

Drives the real `Ledger` methods (posts, digests, web mirror, web progress,
web answers, returned thread-ask answers, internal task updates) on a
temporary ledger and records what `Ledger.listing()` hands V1: the pseudo
timer parent and the export. `--check` fails when the committed fixture no
longer matches the adapter. Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B`.
"""
import argparse
import json
import os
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

from v2.compat.v1_runtime import worker as worker_module  # noqa: E402
from v2.compat.v1_runtime.ledger import Ledger  # noqa: E402
from v2.compat.v1_runtime import thread_ask_relay  # noqa: E402

FIXTURE = Path(__file__).with_name("adapter_exports.json")
SCOPE = {"public_thread_id": "thread-fixture", "chat_id": "120363000000000001@g.us",
         "account_id": "account-fixture", "remote_thread_id": "11111111-2222-4333-8444-555555555555"}
GOALS = "—\n*Goals* · 2 open · next: Ship the fixture"
NEEDS_YOU = {"text": "—\n*Needs you here (1)*\n1 · Approve the synthetic plan", "items": [{"n": 1}],
             "work": "—\n*This thread*\n\U0001f535 Working · Synthetic task"}
PATHS = ("See /home/orkestr/report.md and [the log](/var/log/syslog.txt) plus "
         "`/opt/keep/in/code.txt`.\n[orkestr-attachment manifest=0b0b0b0b-0000-4000-8000-000000000001 "
         "reference=0b0b0b0b-0000-4000-8000-000000000002 name=\"a.txt\"]\nDone.")


class GoalCache:
    def line(self, rewrite):
        return rewrite(GOALS)


def make_ledger(directory, scrub_paths, routine):
    path = Path(directory) / ("ledger-%s.sqlite3" % uuid.uuid4().hex)
    ledger = Ledger(path, SCOPE)
    ledger.scrub_paths = scrub_paths
    ledger.goal_footer = routine
    ledger.goal_footer_cache = GoalCache() if routine else None
    return ledger


def listed(ledger):
    """The pseudo parent and its exports exactly as V1 reads them."""
    rows = ledger.listing(500)["messages"]
    out = []
    parent = None
    for row in rows:
        if row["role"] == "user":
            parent = {"remote_id": row["id"], "label": row["text"], "public_message_id": row["publicMessageId"],
                      "timer_source_id": row.get("timerSourceId"), "post_author": row.get("postAuthor")}
            continue
        out.append({"parent": parent, "id": row["id"], "text": row["text"], "kind": row.get("kind"),
                    "source": row.get("source"), "phase": row.get("phase"),
                    "identity": {k: row.get(k) for k in ("provider", "model", "observedReasoningEffort",
                                                          "layer", "identitySource") if row.get(k)}})
    return out


def audience_cases():
    for scrub_paths in (False, True):
        for routine in (False, True):
            yield {"scrub_paths": scrub_paths, "routine": routine}


POSTS = [
    {"id": "6f0e0c1a-0000-4000-8000-000000000001", "author": "coordinator", "label": "Coordinator",
     "text": "Status: all green.", "provider": "codex", "model": "gpt-6.1-sol", "reasoning_effort": "high"},
    {"id": "6f0e0c1a-0000-4000-8000-000000000002", "author": "operator", "label": "Operator",
     "text": "Disk at 80%. " + PATHS, "provider": None, "model": None},
    {"id": "6f0e0c1a-0000-4000-8000-000000000003", "author": "agent", "label": "question",
     "text": "Which branch should I use?", "provider": "claude", "model": "opus", "reasoning_effort": "turbo"},
    {"id": "6f0e0c1a-0000-4000-8000-000000000004", "author": "coordinator", "label": "Coordinator · Working",
     "text": "Working on it.  \n", "provider": "codex", "model": "gpt-6.1-sol",
     "request_key": "codex-coordinator-background-9999999999-" + "a" * 32},
    {"id": "6f0e0c1a-0000-4000-8000-000000000005", "author": "coordinator", "label": None,
     "text": "Need a decision. " + PATHS, "provider": "codex", "model": "m", "include_needs_you_footer": True,
     "needs_you_footer": NEEDS_YOU},
    {"id": "6f0e0c1a-0000-4000-8000-000000000006", "author": "coordinator", "label": "L" * 600,
     "text": "Thread work follows.", "provider": None, "model": None, "thread_work": NEEDS_YOU["work"]},
    {"id": "6f0e0c1a-0000-4000-8000-000000000007", "author": "coordinator", "label": "Coordinator",
     "text": "Bad footer is ignored.", "include_needs_you_footer": True, "needs_you_footer": {"text": 3}},
]

WEB = [
    ("7a0e0c1a-0000-4000-8000-000000000001", "Please check the deploy.", True),
    ("7a0e0c1a-0000-4000-8000-000000000002", "  Many   spaces\tand\u001ctabs " + "word " * 30, True),
    ("7a0e0c1a-0000-4000-8000-000000000003",
     "Look at these\n\n[Files attached in the Orkestr app (2):\n- a.pdf (application/pdf, 10 bytes)\n- b.png (image/png, 4 bytes)\n]",
     True),
    ("7a0e0c1a-0000-4000-8000-000000000004",
     "Look at these\n\n[Files attached in the Orkestr app (2):\n- a.pdf (application/pdf, 10 bytes)\n- b.png (image/png, 4 bytes)\n]",
     False),
    ("7a0e0c1a-0000-4000-8000-000000000005",
     "One file\n[File attached in the Orkestr app, encrypted upload u-1: report (v2).pdf (application/pdf, 12 bytes), "
     "SHA-256 abcdef0123, local file /var/lib/x/report.pdf]", True),
    ("7a0e0c1a-0000-4000-8000-000000000006", "x" * 3600, True),
    ("7a0e0c1a-0000-4000-8000-000000000007", "Paths: " + PATHS, True),
    ("7a0e0c1a-0000-4000-8000-000000000008", "Grüße \U0001f469‍\U0001f4bb " * 20, True),
]


def post_cases(directory):
    cases = []
    for audience in audience_cases():
        for post in POSTS:
            ledger = make_ledger(directory, **audience)
            # Work-status posts are listed only while work notices are on.
            ledger.work_notices = True
            record = dict(post, conversation_id="conversation-fixture")
            ledger.enqueue_post(dict(record))
            cases.append({"audience": audience, "post": post, "exports": listed(ledger)})
    return cases


def digest_cases(directory):
    cases = []
    for audience in audience_cases():
        for digest_id, text in (("digest-1", "Morning digest:\n- one\n- two"), ("digest-2", "Report " + PATHS)):
            ledger = make_ledger(directory, **audience)
            data, _ = ledger.enqueue_digest({"id": digest_id, "namespace": "ns", "text": text, "slot_ms": 1})
            worker = types.SimpleNamespace(ledger=ledger, render_final=lambda value: value,
                                           provider_identity=lambda: {"provider": "codex", "model": "gpt-6.1-sol"})
            worker_module.Worker.finish_digest(worker, data)
            cases.append({"audience": audience, "digest": {"id": digest_id, "rendered": text},
                          "identity": {"provider": "codex", "model": "gpt-6.1-sol"}, "exports": listed(ledger)})
    return cases


def web_cases(directory):
    cases = []
    for audience in audience_cases():
        for message_id, raw, attachments in WEB:
            ledger = make_ledger(directory, **audience)
            fake = types.SimpleNamespace(attachments=attachments)
            text = worker_module.Worker.web_text(fake, raw)
            message = {"message_id": message_id, "sequence": 7, "text": raw}
            ledger.enqueue_web(message, text, {"provider": "codex", "model": "gpt-6.1-sol"})
            watch = ledger.web_watches(1)[0]
            ledger.web_progress(watch, "payload-1", "Halfway there. " + raw[:40], {"provider": "codex"})
            ledger.complete_web(watch, "Answer to: " + raw[:80], {"model": "gpt-6.1-sol"},
                                footer=NEEDS_YOU if attachments else None)
            cases.append({"audience": audience, "message_id": message_id, "raw": raw, "attachments": attachments,
                          "web_text": text, "excerpt": watch["excerpt"], "exports": listed(ledger)})
    return cases


def thread_ask_cases(directory):
    cases = []
    for name in ("Research", "  Spaced \t name  ", "", "N" * 80, "Türkçe kanal"):
        ledger = make_ledger(directory, False, True)
        row = {"message_id": "8a0e0c1a-0000-4000-8000-000000000001", "event_id": "8a0e0c1a-0000-4000-8000-000000000002",
               "ask_id": "8a0e0c1a-0000-4000-8000-000000000003", "sequence": 3, "target_name": name, "state": "answered"}
        thread_ask_relay._adopt(ledger, row)
        watch = ledger.web_watches(1)[0]
        ledger.web_progress(watch, "payload-2", "Progress from the other thread.")
        ledger.complete_web(watch, "The other thread answered.", None)
        cases.append({"target_name": name, "message_id": row["message_id"], "exports": listed(ledger)})
    for excerpt in ("Task update", "Message correction"):
        ledger = make_ledger(directory, True, True)
        ledger.await_internal_context({"message_id": "9a0e0c1a-0000-4000-8000-000000000001", "sequence": 4},
                                      excerpt=excerpt)
        watch = ledger.web_watches(1)[0]
        ledger.web_progress(watch, "payload-3", "Internal progress.")
        ledger.complete_web(watch, "Internal answer " + PATHS, None)
        cases.append({"internal_excerpt": excerpt, "message_id": "9a0e0c1a-0000-4000-8000-000000000001",
                      "exports": listed(ledger)})
    return cases


def generate():
    base = args.tmp_dir or Path(tempfile.gettempdir())
    base.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base) as directory:
        os.chmod(directory, 0o700)
        value = {"scope": SCOPE, "goals_line": GOALS, "needs_you": NEEDS_YOU, "paths": PATHS,
                 "posts": post_cases(directory), "digests": digest_cases(directory),
                 "web": web_cases(directory), "thread_asks": thread_ask_cases(directory)}
    return json.dumps(value, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


text = generate()
if args.check:
    if FIXTURE.read_text(encoding="utf-8") != text:
        sys.exit("adapter_exports.json differs from the pinned adapter")
    print("adapter_exports.json matches the pinned adapter")
else:
    FIXTURE.write_text(text, encoding="utf-8")
    print("wrote", FIXTURE)
