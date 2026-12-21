"""Generate (or check) commands.json from the pinned Python adapter.

The fixture records the adapter's chat commands (`/help`, `/status`, `/model`,
`/switch`, `/goal`, `/task`, `/tasks`, `/caps`, `/lanes`): the intake capture
(the real block from `server.py`), and for each captured command the real
handler run against stub Core, switch tool and ledger objects. A case keeps
every Core request (method, route, body, allowed statuses), every switch tool
argument list (the tool itself never runs), the pending `/switch` confirmation
the handler left, and the export the real `adapter_commands.reply` wrote:
`text + footer` before the ledger's export stage (path scrubbing and the goal
footer). Rust Core's `whatsapp::egress::commands` must reproduce every case
byte for byte.

Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B gen_commands.py [--check]`.
`--adapter-root DIR` reads an installed adapter release (read-only) instead of
this checkout's `compat/v1_runtime`. Temporary lanes files go to `--tmp-dir`
(default: the system temporary directory) and are removed afterwards.
"""
import argparse
import contextlib
import copy
import io
import json
import math
import os
from pathlib import Path
import sqlite3
import sys
import tempfile
import textwrap
import time
import types
import unicodedata
import uuid

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path)
parser.add_argument("--tmp-dir", type=Path, help="parent directory for the temporary lanes files")
parser.add_argument("--check", action="store_true", help="fail if commands.json differs")
args = parser.parse_args()
sys.dont_write_bytecode = True
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
    source_dir = root / "compat" / "v1_runtime"
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))
    source_dir = args.adapter_root.resolve() / "v2" / "compat" / "v1_runtime"

from v2.compat.v1_runtime import caps_command, goals_command, lanes_command, switch_command  # noqa: E402
from v2.compat.v1_runtime.goals_tasks_client import GoalsTasksClient  # noqa: E402
from v2.compat.v1_runtime.rust_client import ClientError  # noqa: E402
from v2.compat.v1_runtime.switch_tool import Switcher  # noqa: E402

FIXTURE = Path(__file__).with_name("commands.json")
CONV = "8d3c7d1e-1111-4222-8333-444455556666"
BINDING = "c0ffee00-0000-4000-8000-000000000001"
NOW = 1797415200.25
# POSIX rule, so the local clock needs no zoneinfo files.
TZ = "CET-1CEST,M3.5.0,M10.5.0/3"
REWRITE = {"from": "/srv/state/", "to": "~/[state]  "}
CASE_NAMESPACE = uuid.UUID("6f1d2c3b-4a59-4e68-9d7c-0b1a2f3e4d5c")
# A scripted receipt with this command_id echoes the one in the request body.
ECHO = "$echo"


def capture_block():
    """The adapter's capture lines from server.py `intake`, compiled as they are."""
    lines = (source_dir / "server.py").read_text().splitlines()
    start = next(i for i, line in enumerate(lines) if "switch = switch_command.command_text(text)" in line)
    end = next(i for i in range(start, len(lines)) if "goals_command.capture(text" in lines[i])
    return compile(textwrap.dedent("\n".join(lines[start:end + 1])), "server.py:capture", "exec")


CAPTURE = capture_block()


def capture(text, attachments, lanes_enabled):
    if lanes_enabled:
        os.environ["ORKESTR_LANES_CONVERSATION"] = CONV
    else:
        os.environ.pop("ORKESTR_LANES_CONVERSATION", None)
    scope = {"switch_command": switch_command, "lanes_command": lanes_command, "caps_command": caps_command,
             "goals_command": goals_command, "text": text, "attachments": [{"id": "a1"}] if attachments else [],
             "config": {"conversation_id": CONV}}
    exec(CAPTURE, scope)
    return scope["command"]


class Ledger:
    """The tables adapter_commands and switch_command use, in memory."""

    def __init__(self, data, pending):
        self.db = sqlite3.connect(":memory:", isolation_level=None)
        self.db.execute("CREATE TABLE inputs (public_id TEXT, digest TEXT, remote_id TEXT, data TEXT)")
        self.db.execute("CREATE TABLE ledger_meta (key TEXT PRIMARY KEY, value TEXT)")
        self.db.execute("INSERT INTO inputs VALUES (?,?,?,?)", (data["public_id"], "d", data["remote_id"],
                                                               json.dumps(data)))
        if pending is not None:
            raw = pending["raw"] if "raw" in pending else json.dumps(pending["json"])
            self.db.execute("INSERT INTO ledger_meta VALUES (?,?)", (switch_command.PENDING_KEY, raw))
        self.scope = {"remote_thread_id": BINDING}
        self.exports = []

    def connect(self):
        return self.db

    def scrub(self, message):
        message["text"] = message["text"].replace(REWRITE["from"], REWRITE["to"])
        return message

    def _export(self, db, data, kind, source_key, message, scrub_text=True):
        self.exports.append({"kind": kind, "source_key": source_key, "message": copy.deepcopy(message),
                             "scrub_text": scrub_text})

    def pending(self):
        row = self.db.execute("SELECT value FROM ledger_meta WHERE key=?", (switch_command.PENDING_KEY,)).fetchone()
        return json.loads(row[0]) if row else None


class Worker:
    """Scripted Core responses and switch tool results; records every call."""

    def __init__(self, ledger, core, tool, history):
        self.ledger = ledger
        self.core, self.tool = list(core), list(tool)
        self.calls, self.tool_calls = [], []
        self.client = types.SimpleNamespace(conversation=CONV, request=self.request)
        self.goals_tasks = GoalsTasksClient(self.request, goals_request=self.request)
        self.switcher = Switcher(tool="/nonexistent", records="/nonexistent", run=self.run)
        self.switcher.history = lambda: copy.deepcopy(history)

    def request(self, method, route, body=None, allowed=(200,)):
        self.calls.append({"method": method, "route": route, "body": copy.deepcopy(body), "allowed": list(allowed)})
        response = self.core.pop(0)
        if "oserror" in response:
            raise OSError("scripted")
        if "error" in response:
            raise ClientError("scripted", status=response["error"].get("status"),
                              outcome=response["error"].get("outcome"))
        if response["status"] not in allowed:
            raise ClientError("unexpected_status", status=response["status"])
        value = copy.deepcopy(response["value"])
        if isinstance(value, dict) and value.get("command_id") == ECHO and isinstance(body, dict):
            value["command_id"] = body["command_id"]
        return response["status"], value

    def call(self, method, route, body=None, allowed=(200,)):
        return self.client.request(method, route, body=body, allowed=allowed)[1]

    def run(self, argv, kind):
        self.tool_calls.append({"args": list(argv), "kind": kind})
        result = self.tool.pop(0)
        return result["code"], result["out"], result["err"]


def offsets(lanes_file):
    """UTC offset of every timestamp the lanes reply may format."""
    found = {}
    if not lanes_file:
        return found
    try:
        doc = json.loads(lanes_file["text"])
    except ValueError:
        return found
    if not isinstance(doc, dict):
        return found
    stamps = [doc.get("generated_at")] + [lane.get("since") for lane in doc.get("lanes") or []
                                          if isinstance(lane, dict)]
    for ts in stamps:
        if isinstance(ts, (int, float)) and not isinstance(ts, bool):
            try:
                found[str(math.floor(ts))] = time.localtime(ts).tm_gmtoff
            except (OverflowError, OSError, ValueError):
                pass
    return found


def run_case(spec, tmp):
    case = dict(spec)
    case.setdefault("attachments", False)
    case.setdefault("lanes_enabled", False)
    case.setdefault("role", "owner")
    case.setdefault("recovering", False)
    case.setdefault("now", NOW)
    case.setdefault("core", [])
    case.setdefault("tool", [])
    case.setdefault("history", [])
    case.setdefault("pending", None)
    case.setdefault("lanes_file", None)
    case["remote_id"] = str(uuid.uuid5(CASE_NAMESPACE, case["name"]))
    command = capture(case["message"], case["attachments"], case["lanes_enabled"])
    case["command"] = None if command is None else {"kind": command["kind"], "text": command["text"]}
    if command is None or spec.get("capture_only"):
        assert not case["core"] and not case["tool"], case["name"]
        for key in ("role", "recovering", "now", "core", "tool", "history", "pending", "lanes_file", "remote_id"):
            del case[key]
        case.pop("capture_only", None)
        return case
    now = case["now"]
    data = {"remote_id": case["remote_id"], "public_id": "wa-" + case["remote_id"][:8], "text": case["message"],
            "phase": "completed", "command": dict(command, state="started", claim="claim-1", started_at=now)}
    if case["role"] is not None:
        data["author"] = {"role": case["role"], "id": "author-1", "label": "Author"}
    ledger = Ledger(data, case["pending"])
    worker = Worker(ledger, case["core"], case["tool"], case["history"])
    switch_command.time = types.SimpleNamespace(time=lambda: now)
    lanes_command.time = types.SimpleNamespace(time=lambda: now, localtime=time.localtime, strftime=time.strftime)
    path = tmp / ("lanes-%s.json" % case["remote_id"])
    os.environ["ORKESTR_LANES_FILE"] = str(path)
    lanes = case["lanes_file"]
    if lanes is not None:
        content = (b"\xef\xbb\xbf" if lanes.get("bom") else b"") + lanes["text"].encode() + b" " * lanes.get("pad", 0)
        path.write_bytes(content)
        os.chmod(path, lanes.get("mode", 0o644))
        lanes.setdefault("bom", False)
        lanes.setdefault("pad", 0)
        # Python's open/stat trust checks (mode, owner, size) happen before parsing.
        lanes["trusted"] = not lanes.pop("mode", 0o644) & 0o022
    handlers = {
        "switch": lambda w, d, r: switch_command.handle(w, d, r, now),
        "goals_tasks": goals_command.drive_one,
        "caps": caps_command.handle,
        "lanes": lanes_command.handle,
    }
    with contextlib.redirect_stderr(io.StringIO()):
        message = handlers[command["kind"]](worker, data, case["recovering"])
    if path.exists():
        path.unlink()
    assert message is not None and len(ledger.exports) == 1, case["name"]
    assert not worker.core and not worker.tool, ("unused script", case["name"])
    export = ledger.exports[0]
    assert export["kind"] == "final" and export["source_key"] == "final:" + case["remote_id"], case["name"]
    assert export["message"]["parentMessageId"] == case["remote_id"], case["name"]
    case["calls"] = worker.calls
    case["tool_calls"] = worker.tool_calls
    case["pending_after"] = ledger.pending()
    case["offsets"] = offsets(lanes)
    case["export"] = {"id": export["message"]["id"], "command": export["message"]["command"],
                      "text": export["message"]["text"], "scrub_text": export["scrub_text"]}
    return case


# ------------------------------------------------------------------ cases

CASES = []


def capture_case(name, message, **kw):
    CASES.append(dict(name=name, message=message, capture_only=True, **kw))


def case(name, message, **kw):
    CASES.append(dict(name=name, message=message, **kw))


def tool(code=0, out="", err=""):
    return {"code": code, "out": out, "err": err}


def status_json(chats, deep=None, codex=None):
    return json.dumps({"chats": chats, "deep": deep if deep is not None else {},
                       "global_codex_default": codex if codex is not None else {"model": "gpt-6.1-sol",
                                                                                 "effort": "high"}})


def plan(rows, n=None, head="deep model"):
    n = len(rows) if n is None else n
    out = "plan: %s for %d conversation%s\n" % (head, n, "" if n == 1 else "s")
    return out + "".join("  %-40s %s -> %s%s\n" % row for row in rows)


def applied(rows, changed, skipped, skipped_lines=(), verb="changed", head="deep model"):
    out = "applied: %s, %d %s, %d skipped\n" % (head, changed, verb, skipped)
    out += "".join("  changed %-40s %s -> %s%s\n" % row for row in rows)
    return out + "".join("  skipped %s\n" % line for line in skipped_lines)


def ok(value, status=200):
    return {"status": status, "value": value}


def http(status, code=None):
    return {"status": status, "value": {"code": code} if code else {}}


ROW = {"conversation": CONV, "name": "Ops *room*", "provider": "codex", "model": None, "effort": "medium"}
CLAUDE_ROW = {"conversation": CONV, "name": "Ops", "provider": "claude", "model": "opus", "effort": "max"}
OTHER = {"conversation": "other-chat", "name": "Other", "provider": "claude", "model": "opus", "effort": "high"}
STATUS = status_json([OTHER, ROW], deep={"codex:default": 3, "claude:opus": 1, "codex:gpt-6.1-sol": 3})
STATUS_CLAUDE = status_json([CLAUDE_ROW], deep={"claude:opus": 1})
STATUS_NO_ROW = status_json([OTHER], deep={})
SET_ROW = ("Ops *room*", "codex:default/medium", "codex:gpt-6.1-sol/high", "")
REASON = ["--reason", "WhatsApp /switch by the owner in conversation %s" % CONV]
SET_ARGS = ["--layer", "deep", "--to", "gpt-6.1-sol", "--effort", "high", "--scope", CONV]


def dry(argv, yes=False):
    return argv + ["--dry-run"] + (["--yes"] if yes else [])


# Capture: what becomes a command, and its stored text.
capture_case("help", "/help")
capture_case("help upper", "/HELP")
capture_case("help with words", "/help me")
capture_case("status padded", "  /status  ")
capture_case("status mixed case", "/Status")
capture_case("status with words", "/status now")
capture_case("switch bare", "/switch")
capture_case("switch model", "/switch gpt-6.1-sol high")
capture_case("switch glued", "/switchx")
capture_case("model tab", "/model\topus")
capture_case("model ideographic space", "/model　gpt-5")
capture_case("inline switch", "please /switch")
capture_case("header switch", "[WhatsApp: Team room]\n\n/switch status")
capture_case("header without blank line", "[WhatsApp: Team room]\n/switch")
capture_case("header 256", "[WhatsApp: %s]\n\n/caps" % ("g" * 256))
capture_case("header 257", "[WhatsApp: %s]\n\n/caps" % ("g" * 257))
capture_case("header newline in name", "[WhatsApp: a\nb]\n\n/caps")
capture_case("goal", "/goal")
capture_case("goals plural", "/goals")
capture_case("goal upper add", "/GOAL add x")
capture_case("goal em space", "/goal add x")
capture_case("tasks", "/tasks")
capture_case("capture task done", "/task 3 done")
capture_case("tasks kelvin", "/tasK")
capture_case("taskss", "/taskss")
capture_case("caps", "/caps")
capture_case("caps upper newline", "/CAPS\n")
capture_case("caps with words", "/caps all")
capture_case("lanes enabled", "/lanes", lanes_enabled=True)
capture_case("lanes upper enabled", " /LANES ", lanes_enabled=True)
capture_case("lanes disabled", "/lanes")
capture_case("lanes with words", "/lanes x", lanes_enabled=True)
capture_case("attachment help", "/help", attachments=True)
capture_case("attachment caps", "/caps", attachments=True)
capture_case("switch oversized", "/switch " + "a" * 1500)
capture_case("capture goal oversized", "/goal add " + "x" * 1200)
capture_case("long s status", "/ſtatus")
capture_case("dotted i switch", "/swİtch gpt-5")
capture_case("dotless i switch", "/swıtch")
capture_case("nbsp help", "/heLp ")
capture_case("file separator help", "\x1c/help\x1f")
capture_case("help two lines", "/help\n\nmore")
capture_case("empty", "")
capture_case("header caps padded", "[WhatsApp: A]\n\n  /caps  ")
capture_case("model line separator", "/model x")

# /help and the restart notice.
case("help owner", "/help")
case("help member", "/HELP", role="member")
case("help v1 agent", "/help", role="v1_agent")
case("help no author", "/help", role=None)
case("help recovering", "/help", recovering=True)

# /status: Core text, relayed as is.
STATUS_ROUTE_OK = ok({"text": "Result: deploy finished\nWait: none\nNext: review the *PR*"})
case("status owner", "/status", core=[STATUS_ROUTE_OK])
case("status member", "/STATUS", role="member")
case("status v1 owner", "/status", role="v1_owner")
case("status core error", "/status", core=[{"error": {"status": 403}}])
case("status transport error", "/status", core=[{"oserror": True}])
case("status blank", "/status", core=[ok({"text": "  \n "})])
case("status too long", "/status", core=[ok({"text": "x" * 2401})])
case("status at limit", "/status", core=[ok({"text": "y" * 2400})])
case("status recovering", "/status", recovering=True, core=[STATUS_ROUTE_OK])
case("status null text", "/status", core=[ok({"text": None})])
case("status list", "/status", core=[ok(["text"])])

# /switch and /model without the tool.
case("switch help", "/switch")
case("switch help word", "/switch help")
case("switch help member", "/switch HELP", role="member")
case("model v1 owner", "/model", role="v1_owner")
case("switch no author", "/switch status", role=None)
case("fable", "/switch fable-1")
case("fable model", "/model gpt-5 FABLE")
case("fast retired", "/switch fast gpt-5")
case("provider missing", "/switch provider")
case("provider unknown", "/switch provider gemini")
case("deep without model", "/switch deep")
case("effort first", "/switch High")
case("slash effort", "/switch gpt-6.1-sol/high")
case("deep slash effort", "/switch deep gpt-6.1-sol/XHIGH")
case("digits model", "/switch 12345")
case("keyword model", "/switch all")
case("quote model", "/switch o'brien")
case("both quotes model", "/switch it's\"x\"")
case("zero width model", "/switch gpt​mini")
case("model extra word", "/model opus high extra")
case("switch extra word", "/switch gpt-5 high sideways")
case("for claude with claude model", "/switch opus for claude")
case("all twice", "/switch gpt-5 all all")
case("from keyword", "/switch gpt-5 from from")
case("long s status is help", "/ſtatus")
case("switch recovering", "/switch gpt-5", recovering=True)

# Status reads.
case("model status", "/model", tool=[tool(out=STATUS)])
case("switch status", "/switch status", tool=[tool(out=STATUS)])
case("header model status", "[WhatsApp: Team]\n\n/MODEL", tool=[tool(out=STATUS_CLAUDE)])
case("status read failure", "/switch status", tool=[tool(3, err="\n settings API down \nmore")])
case("status read failure silent", "/model", tool=[tool(4)])
case("status empty output", "/model", tool=[tool(out="")])
case("status not json", "/model", tool=[tool(out="  \n oops")])
case("status extra data", "/model", tool=[tool(out="{} trailing")])
case("status not object", "/model", tool=[tool(out="[]")])
case("status no row", "/switch status", tool=[tool(out=STATUS_NO_ROW)])
case("status null provider", "/model", tool=[tool(out=status_json(
    [{"conversation": CONV, "name": None, "provider": None, "model": None, "effort": None}], codex={}))])

# Changes.
case("set applied", "/switch gpt-6.1-sol high", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])),
    tool(out=plan([SET_ROW]) + applied([SET_ROW], 1, 0))])
case("model set low", "/model gpt-6.1-sol LOW", tool=[
    tool(out=STATUS), tool(out=plan([("Ops", "codex:default/medium", "codex:gpt-6.1-sol/low", "")])),
    tool(out=plan([("Ops", "codex:default/medium", "codex:gpt-6.1-sol/low", "")]) +
         applied([("Ops", "codex:default/medium", "codex:gpt-6.1-sol/low", "")], 1, 0))])
case("dry refused usage", "/switch zz-9 high", tool=[
    tool(out=STATUS), tool(2, err="refused: unknown model zz-9.\nmore")])
case("dry catalog refused", "/switch zz-9", tool=[
    tool(out=STATUS), tool(5, err="  Unknown model zz-9. Available: gpt-6.1-sol, gpt-5, opus  \nsecond")])
case("dry catalog refused silent", "/switch zz-9", tool=[tool(out=STATUS), tool(5, err="\nx")])
case("dry refused silent", "/switch gpt-5", tool=[tool(out=STATUS), tool(1)])
case("dry api error", "/switch gpt-5", tool=[tool(out=STATUS), tool(3, err="V2 API error: 502 bad gateway...")])
case("zero planned effort", "/switch gpt-5 high", tool=[
    tool(out=STATUS),
    tool(out=plan([("Ops", "codex:gpt-5/medium", "codex:gpt-5/medium", "  [effort unsupported by gpt-5]")], n=0))])
case("zero planned effort no reason", "/switch gpt-5 high", tool=[
    tool(out=STATUS), tool(out=plan([("Ops", "codex:gpt-5/medium", "codex:gpt-5/medium", "")], n=0))])
case("zero planned", "/switch gpt-5", tool=[tool(out=STATUS), tool(out=plan([], n=0))])
case("apply failed", "/switch gpt-5", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])), tool(3, err="V2 API error: 500 boom")])
case("apply catalog refused", "/switch gpt-5", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])), tool(5, err="Model list changed; nothing changed.")])
case("apply exit one", "/switch gpt-6.1-sol high", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])), tool(1, out=plan([SET_ROW]) + applied([SET_ROW], 1, 0))])
SKIP_ROWS = [SET_ROW, ("Other chat", "codex:default/low", "codex:gpt-6.1-sol/high", "")]
case("applied with skipped", "/switch gpt-6.1-sol high all", tool=[
    tool(out=STATUS), tool(out=plan(SKIP_ROWS)),
    tool(out=plan(SKIP_ROWS) + applied([SET_ROW], 1, 1, ["Other chat: busy"]))])
CAPPED = ("Ops *room*", "codex:default/medium", "codex:gpt-5/medium", "  [effort capped at medium]")
case("applied effort ignored", "/switch gpt-5 high", tool=[
    tool(out=STATUS), tool(out=plan([CAPPED])), tool(out=plan([CAPPED]) + applied([CAPPED], 1, 0))])
DEFAULT_ROW = ("Ops *room*", "codex:default/medium", "codex:gpt-5/medium", "")
case("effort default", "/switch gpt-5 default", tool=[
    tool(out=STATUS), tool(out=plan([DEFAULT_ROW])), tool(out=plan([DEFAULT_ROW]) + applied([DEFAULT_ROW], 1, 0))])
case("applied none skipped mismatch", "/switch gpt-5 high", tool=[
    tool(out=STATUS), tool(out=plan(SKIP_ROWS)),
    tool(out=plan(SKIP_ROWS) + applied([], 0, 2, ["Ops: server stored gpt-5/medium", "Other chat: busy"]))])
case("set provider claude", "/switch opus high", tool=[
    tool(out=STATUS), tool(out=plan([("Ops *room*", "codex:default/medium", "claude:opus/high", "")]))])
case("set all", "/switch gpt-5 all", tool=[
    tool(out=STATUS), tool(out=plan(SKIP_ROWS)), tool(out=plan(SKIP_ROWS) + applied(SKIP_ROWS, 2, 0))])
case("set for claude", "/switch gpt-5 high for claude", tool=[
    tool(out=STATUS), tool(out=plan([("Other", "claude:opus/high", "codex:gpt-5/high", "")]))])
case("set from all", "/switch gpt-5 from gpt-4.1 all", tool=[
    tool(out=STATUS), tool(out=plan([("Ops", "codex:gpt-4.1/medium", "codex:gpt-5/medium", "")])),
    tool(out=plan([("Ops", "codex:gpt-4.1/medium", "codex:gpt-5/medium", "")]) +
         applied([("Ops", "codex:gpt-4.1/medium", "codex:gpt-5/medium", "")], 1, 0))])
case("set default model", "/switch default", tool=[
    tool(out=STATUS_CLAUDE), tool(out=plan([("Ops", "claude:opus/max", "claude:default/max", "")])),
    tool(out=plan([("Ops", "claude:opus/max", "claude:default/max", "")]) +
         applied([("Ops", "claude:opus/max", "claude:default/max", "")], 1, 0))])
MANY = [("Chat %d" % i, "codex:default/low", "codex:gpt-5/high", "") for i in range(8)]
case("many rows", "/switch gpt-5 high all", tool=[
    tool(out=STATUS), tool(out=plan(MANY)), tool(out=plan(MANY) + applied(MANY, 8, 0))])
case("apply plan branch", "/switch gpt-5 high", tool=[
    tool(out=STATUS), tool(out=plan(SKIP_ROWS)),
    tool(out=plan(SKIP_ROWS) + applied([], 2, 1, ["Other chat: busy"]))])
case("apply rows missing", "/switch gpt-5 high", tool=[
    tool(out=STATUS), tool(out=plan([], n=2)), tool(out=plan([], n=2) + applied([], 2, 0))])
case("apply planned none", "/switch gpt-5", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])), tool(out=plan([], n=0))])
case("apply no summary", "/switch gpt-5", tool=[
    tool(out=STATUS), tool(out=plan([SET_ROW])), tool(out=plan([SET_ROW]))])
case("pending replaced", "/switch gpt-5", pending={"json": {"args": ["--revert", "r1"], "expires_at": NOW + 60,
                                                             "conversation": CONV}},
     tool=[tool(out=STATUS), tool(out=plan([], n=0))])

# Provider shorthands.
case("provider claude", "/switch claude", tool=[
    tool(out=status_json([dict(ROW, effort="xhigh")])),
    tool(out=plan([("Ops", "codex:default/xhigh", "claude:opus/high", "")]))])
case("provider claude keeps effort", "/switch provider CLAUDE", tool=[
    tool(out=status_json([dict(ROW, effort="low")])),
    tool(out=plan([("Ops", "codex:default/low", "claude:opus/low", "")]))])
case("provider already codex", "/switch codex", tool=[tool(out=STATUS)])
case("provider already claude", "/switch deep claude", tool=[tool(out=STATUS_CLAUDE)])
case("provider no row", "/switch provider claude", tool=[tool(out=STATUS_NO_ROW)])
case("provider codex claude default", "/switch codex", tool=[
    tool(out=status_json([CLAUDE_ROW], codex={"model": "opus-x", "effort": "high"})),
    tool(out=plan([("Ops", "claude:opus/max", "codex:gpt-6.1-sol/high", "")]))])
case("provider codex configured", "/switch model codex", tool=[
    tool(out=status_json([CLAUDE_ROW], codex={"model": "gpt-6.2", "effort": "medium"})),
    tool(out=plan([("Ops", "claude:opus/max", "codex:gpt-6.2/high", "")]))])

# Confirmation.
PENDING_ARGS = ["--layer", "deep", "--to", "opus", "--effort", "high", "--scope", CONV, "--provider", "claude"]
PENDING_ROW = ("Ops", "codex:default/medium", "claude:opus/high", "")
case("yes applied", "/switch yes",
     pending={"json": {"args": PENDING_ARGS, "expires_at": NOW + 60, "conversation": CONV}},
     tool=[tool(out=plan([PENDING_ROW])), tool(out=plan([PENDING_ROW]) + applied([PENDING_ROW], 1, 0))])
case("yes expired", "/switch YES",
     pending={"json": {"args": PENDING_ARGS, "expires_at": NOW - 1, "conversation": CONV}})
case("yes other chat", "/switch yes",
     pending={"json": {"args": PENDING_ARGS, "expires_at": NOW + 60, "conversation": "other-chat"}})
case("yes nothing", "/switch yes")
case("yes malformed", "/switch yes", pending={"raw": "{not json"})
case("yes fast", "/switch yes",
     pending={"json": {"args": ["--layer", "fast", "--to", "x", "--scope", CONV], "expires_at": NOW + 60,
                       "conversation": CONV}})
case("yes refused", "/switch yes",
     pending={"json": {"args": PENDING_ARGS, "expires_at": NOW + 60, "conversation": CONV}},
     tool=[tool(2, err="refused: provider claude is disabled")])

# Back.
REC = "20261218T101500Z-ab12"
SINGLE = {"kind": "switch", "layer": "deep", "record": REC, "at": "2026-12-18T10:15:00Z", "changed": [
    {"conversation": CONV, "before": {"provider": "codex", "model": "gpt-5", "effort": "medium"},
     "after": {"provider": "codex", "model": None, "effort": "medium"}}]}
MULTI = {"kind": "switch", "layer": "deep", "record": "r-multi", "changed": [
    {"conversation": CONV, "before": {"provider": "claude", "model": "opus", "effort": "high"},
     "after": {"provider": "codex", "model": None, "effort": "medium"}},
    {"conversation": "other-chat", "before": {}, "after": {}}]}
SUPERSEDED = {"kind": "switch", "layer": "deep", "record": "r-old", "changed": [
    {"conversation": CONV, "before": {"model": "gpt-4"}, "after": {"model": "gpt-4.1"}}]}
REVERT_ROW = ("Ops *room*", "codex:default/medium", "codex:gpt-5/medium", "")
case("back single", "/switch back", history=[{"kind": "revert", "record": "x"}, SINGLE], tool=[
    tool(out=STATUS), tool(out=plan([REVERT_ROW], head="revert " + REC)),
    tool(out=plan([REVERT_ROW], head="revert " + REC) + applied([REVERT_ROW], 1, 0, verb="restored",
                                                                head="revert"))])
case("back multi", "/switch BACK", history=[MULTI], tool=[
    tool(out=STATUS), tool(out=plan([("Ops", "codex:default/medium", "claude:opus/high", "")]))])
case("back superseded", "/switch back", history=[SUPERSEDED], tool=[tool(out=STATUS)])
case("back nothing", "/switch back", tool=[tool(out=STATUS)])
case("back no row", "/switch back", history=[SINGLE], tool=[tool(out=STATUS_NO_ROW)])
case("back not revertable", "/switch back", history=[SINGLE], tool=[
    tool(out=STATUS), tool(out="nothing to revert: %s was superseded\n" % REC)])
case("back not revertable silent", "/switch back", history=[SINGLE], tool=[tool(out=STATUS), tool(out="\n")])
case("back all retired", "/switch back all", history=[{"kind": "switch", "layer": "fast", "record": "r9"}],
     tool=[tool(out=STATUS)])
case("back all", "/switch back ALL", history=[SINGLE], tool=[
    tool(out=STATUS), tool(out=plan([REVERT_ROW], head="revert " + REC)),
    tool(out=plan([REVERT_ROW], head="revert " + REC) + applied([REVERT_ROW], 1, 0, verb="restored",
                                                                head="revert"))])
PROVIDER_BACK = {"kind": "switch", "layer": "deep", "record": "r-prov", "changed": [
    {"conversation": CONV, "before": {"provider": "claude", "model": "opus"},
     "after": {"provider": "codex", "model": None}}]}
case("back provider warning", "/switch back", history=[PROVIDER_BACK], tool=[
    tool(out=STATUS),
    tool(out=plan([("Ops", "codex:default/medium", "claude:opus/medium", "")], head="PROVIDER SWITCH revert r-prov") +
         "WARNING: the chat changes provider\n")])

# /goal, /task, /tasks.
GOALS = "/ledger/whatsapp/goals"
TASKS = "/ledger/whatsapp/tasks"
GOAL_ROWS = [
    {"n": 1, "title": "Ship *v2* to `prod` ~today~", "status": "active", "next_step": "merge [PR] > now @team"},
    {"n": 2, "title": "Answer mail!", "status": "paused", "next_step": ""},
    {"n": 3, "title": "Read /srv/state/notes.txt​\x07  carefully", "status": "done"},
    {"n": 4, "title": "x" * 300, "status": "active", "next_step": None},
    {"n": 5, "title": "", "status": "active", "next_step": "‮flip‬\tnow?"},
]
case("goal list", "/goal", core=[ok({"goals": GOAL_ROWS, "summary": {}})])
case("goal list empty", "/Goal", core=[ok({"goals": []})])
case("goal list many", "/goal", core=[ok({"goals": [{"n": i, "title": "Goal %d" % i, "status": "active"}
                                                   for i in range(1, 11)]})])
case("goal member", "/goal", role="member")
case("goal v1 external", "/goal", role="v1_external")
case("goal no author", "/goal", role=None)
case("goal adapter required", "/goal", core=[http(403, "adapter_required")])
case("goal not enrolled", "/goal", core=[http(409, "ledger_not_enrolled")])
case("goal route missing", "/goal", core=[http(404)])
case("goal forbidden", "/goal", core=[http(403, "forbidden")])
case("goal client error", "/goal", core=[{"error": {"status": None, "outcome": "unknown"}}])
case("goal client 409", "/goal", core=[{"error": {"status": 409}}])
case("goal os error", "/goal", core=[{"oserror": True}])
case("goal invalid row", "/goal", core=[ok({"goals": [{"n": 1, "title": "x", "status": "weird"}]})])
case("goal invalid n", "/goal", core=[ok({"goals": [{"n": 0, "title": "x", "status": "active"}]})])
case("goal not object", "/goal", core=[ok(["goals"])])
TASK_ROWS = [
    {"t_number": 7, "title": "Call *bank*", "goal_n": 1, "state": "due", "due_ms": 1797415200000},
    {"t_number": 8, "title": "Plan `trip` ~x~", "state": "planned", "due_ms": 1797501600000},
    {"t_number": 9, "title": "Write report", "goal_n": None, "state": "planned"},
    {"t_number": 10, "title": "Fix /srv/state/a.py", "goal_n": 2, "state": "stalled"},
    {"t_number": 11, "title": "y" * 260, "state": "waiting"},
    {"t_number": 12, "title": "Max date", "state": "due", "due_ms": 253402300799999},
    {"t_number": 13, "title": "Past max", "state": "due", "due_ms": 253402300800000},
    {"t_number": 14, "title": "Min date", "state": "waiting", "due_ms": -62135596800000},
    {"t_number": 15, "title": "Before min", "state": "waiting", "due_ms": -62135596800001},
    {"t_number": 16, "title": "Negative", "state": "planned", "due_ms": -1},
    {"t_number": 17, "title": "Hidden", "state": "stalled"},
    {"t_number": 18, "title": "Hidden too", "state": "planned"},
]
case("tasks list", "/tasks", core=[ok({"tasks": TASK_ROWS, "open_count": len(TASK_ROWS)})])
case("tasks list empty", "/TASKS", core=[ok({"tasks": [], "open_count": 0})])
case("tasks list fallback picks", "/tasks", core=[ok({"tasks": [
    {"t_number": 3, "title": "a", "state": "due", "due_ms": 0},
    {"t_number": 4, "title": "b", "state": "waiting"}], "open_count": 2})])
case("tasks count mismatch", "/tasks", core=[ok({"tasks": TASK_ROWS[:2], "open_count": 5})])
case("tasks route missing", "/tasks", core=[http(404)])
case("tasks bad state", "/tasks", core=[ok({"tasks": [{"t_number": 1, "title": "a", "state": "done"}],
                                            "open_count": 1})])
case("tasks os error", "/tasks", core=[{"oserror": True}])


def goal_receipt(command_n, status=201, kind="goal.set", duplicate=None, goal_n=None):
    return {"status": status, "value": {"command_id": ECHO, "kind": kind, "applied": True,
                                        "duplicate": status == 200 if duplicate is None else duplicate,
                                        "event_sequence": 4, "n": command_n,
                                        "goal": {"n": command_n if goal_n is None else goal_n}}}


def task_receipt(n, lifecycle, status=201):
    return {"status": status, "value": {"command_id": ECHO, "kind": "task.owner_edit", "applied": True,
                                        "duplicate": status == 200, "event_sequence": 9,
                                        "task": {"short_ref": "T-%d" % n, "lifecycle": lifecycle}}}


SOURCE = ok({"message_id": "5b7e0c52-8d1f-4c3a-9e2b-7a6d5c4b3a21"})
case("goal add", "/goal add Ship *v2* Täsk ✓ \U0001f680", core=[SOURCE, goal_receipt(4)])
case("goal add done when", "/goal ADD Ship it | DONE WHEN CI is green", core=[SOURCE, goal_receipt(5, status=200)])
case("goal add done when glued", "/goal add a |done when b", core=[SOURCE, goal_receipt(6)])
case("goal add done whenever", "/goal add a | done whenever b | done when c", core=[SOURCE, goal_receipt(7)])
case("goal add empty", "/goal add")
case("goal add only condition", "/goal add | done when x")
case("goal add control", "/goal add bad\x07title")
case("goal add format char", "/goal add zero​width")
case("goal add title bytes", "/goal add " + "é" * 101)
case("goal add title at limit", "/goal add " + "é" * 100, core=[SOURCE, goal_receipt(8)])
case("goal add condition bytes", "/goal add x | done when " + "\U0001f680" * 501)
case("goal add empty condition", "/goal add x | done when")
case("goal edit", "/goal 2 edit New *title*", core=[SOURCE, goal_receipt(2)])
case("goal edit empty", "/goal 2 edit")
case("goal pause", "/goal 2 PAUSE", core=[SOURCE, goal_receipt(2)])
case("goal done", "/goal 02 done", core=[SOURCE, goal_receipt(2)])
case("goal first", "/goal 3 first", core=[SOURCE, goal_receipt(1)])
case("goal float n receipt", "/goal 3 pause", core=[SOURCE, goal_receipt(3, goal_n=3.0)])
case("goal max number", "/goal 4294967295 pause", core=[SOURCE, goal_receipt(4294967295)])
case("goal number too big", "/goal 4294967296 pause")
case("goal zero", "/goal 0 pause")
case("goal number only", "/goal 2")
case("goal word number", "/goal two edit x")
case("goal pause extra", "/goal 2 pause now")
case("goal oversized", "/goal add " + "x" * 995)
case("goal at size limit", "/goal add " + "x" * 190 + " " * 799 + "y", core=[SOURCE, goal_receipt(9)])
case("goal source route missing", "/goal 2 pause", core=[http(404, "not_found")])
case("goal source refused retry", "/goal add retry", core=[
    {"error": {"outcome": "refused"}}, SOURCE, goal_receipt(10)])
case("goal source invalid twice", "/goal add x", core=[ok({"message_id": "nope"}), ok({"message_id": None})])
case("goal commands adapter required", "/goal 2 done", core=[SOURCE, http(403, "adapter_required")])
case("goal commands not enrolled", "/goal 2 done", core=[SOURCE, http(409, "ledger_not_enrolled")])
case("goal commands refused", "/goal 2 done", core=[SOURCE, {"error": {"status": 422}}])
case("goal commands uncertain", "/goal 2 done", core=[SOURCE, goal_receipt(5), http(409, "conflict")])
case("goal commands wrong number", "/goal 2 done", core=[SOURCE, goal_receipt(3), goal_receipt(2)])
case("task done", "/task 5 done", core=[SOURCE, task_receipt(5, "completed")])
case("task drop", "/Task 5 DROP", core=[SOURCE, task_receipt(5, "cancelled", status=200)])
case("task max number", "/task 9223372036854775807 done",
     core=[SOURCE, task_receipt(9223372036854775807, "completed")])
case("task number too big", "/task 9223372036854775808 done")
case("task twenty digits", "/task 99999999999999999999 done")
case("task missing action", "/task 5")
case("tasks with action", "/tasks 5 done")
case("task bare", "/task")
case("task member", "/task 5 done", role="member")
case("task not found", "/task 9 done", core=[SOURCE, http(404, "ledger_not_found")])
case("task refused", "/task 9 drop", core=[SOURCE, http(409, "conflict")])
case("task uncertain", "/task 9 done", core=[SOURCE, ok({"command_id": "wrong"}), http(409, "conflict")])
case("task uncertain twice", "/task 9 done", core=[
    SOURCE, {"error": {"status": None, "outcome": "unknown"}}, {"oserror": True}])
case("task refused transport then ok", "/task 9 done", core=[
    SOURCE, {"error": {"outcome": "refused"}}, task_receipt(9, "completed")])
case("task source forbidden", "/task 9 done", core=[{"error": {"status": 403}}])
case("task commands route missing", "/task 9 done", core=[SOURCE, http(404)])

# /caps: Core text as is, no footer.
case("caps owner", "/caps", core=[ok({"text": "Capabilities for this chat (1):\n- mail 1.0 - tool, live, ok, owner *me*"})])
case("caps header", "[WhatsApp: G]\n\n/CAPS", core=[ok({"text": "No capabilities are granted to this chat."})])
case("caps error", "/caps", core=[{"error": {"status": 500}}])
case("caps os error", "/caps", core=[{"oserror": True}])
case("caps blank", "/caps", core=[ok({"text": " 　"})])
case("caps number", "/caps", core=[ok({"text": 5})])
case("caps member", "/caps", role="member")
case("caps v1 agent", "/caps", role="v1_agent")

# /lanes: the host's lanes export.
LANES = {"schema": 1, "available": True, "generated_at": NOW - 60, "expires_at": NOW + 300, "lanes": [
    {"name": "idle lane", "state": "Idle"},
    {"name": "deploy *train*", "state": "Working", "since": NOW - 3600, "next": "merge #42 [ci] `now`"},
    {"name": "mail", "state": "Waiting", "waiting_on": "owner_reply @can", "since": NOW - 7200.9},
    {"name": "crawler", "state": "No output", "no_output_minutes": 17},
    {"name": "flag", "state": "No output", "no_output_minutes": True},
    {"name": "odd", "state": "Stalled?"},
    {"name": "custom", "state": "Paused-ish", "next": 5},
    {"name": "‮evil‬ name\twith\nspace", "state": "Working"},
    {"name": "waiting nothing", "state": "Waiting", "waiting_on": 3},
    {"name": 5, "state": "Working"},
    "junk",
], "shell_jobs": 2, "monitors": 0}


def lanes(doc=None, text=None, **kw):
    return dict(kw, text=json.dumps(LANES if doc is None else doc) if text is None else text)


case("lanes owner", "/lanes", lanes_enabled=True, lanes_file=lanes())
case("lanes summer", "/lanes", lanes_enabled=True, now=1782900000.0, lanes_file=lanes(dict(
    LANES, generated_at=1782899940, expires_at=1782900300)))
case("lanes empty", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[], shell_jobs=0)))
case("lanes extras", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(
    LANES, lanes=[], shell_jobs=-3, monitors=4)))
case("lanes bool extras", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(
    LANES, lanes=[], shell_jobs=True, monitors=2.0)))
case("lanes expired", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, expires_at=NOW - 1)))
case("lanes schema", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, schema=2)))
case("lanes schema float", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, schema=1.0, lanes=[])))
case("lanes unavailable", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, available=1)))
case("lanes no generated", "/lanes", lanes_enabled=True, lanes_file=lanes({k: v for k, v in LANES.items()
                                                                          if k != "generated_at"}))
case("lanes lanes not list", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes={})))
case("lanes malformed", "/lanes", lanes_enabled=True, lanes_file=lanes(text='{"schema": 1,'))
case("lanes nan", "/lanes", lanes_enabled=True, lanes_file=lanes(text=json.dumps(dict(
    LANES, lanes=[])).replace('"monitors": 0', '"monitors": NaN')))
case("lanes not object", "/lanes", lanes_enabled=True, lanes_file=lanes(text="[1]"))
case("lanes untrusted", "/lanes", lanes_enabled=True, lanes_file=lanes(mode=0o664))
case("lanes missing", "/lanes", lanes_enabled=True)
case("lanes member", "/lanes", lanes_enabled=True, role="member", lanes_file=lanes())
case("lanes oversized", "/lanes", lanes_enabled=True, lanes_file=lanes(pad=2_000_001))
case("lanes bom", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[]), bom=True))
case("lanes odd states", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[
    {"name": "none"}, {"name": "num", "state": 7}, {"name": "float", "state": 1e20},
    {"name": "small", "state": 0.0001}, {"name": "tiny", "state": -1.5e-7}, {"name": "list", "state": ["a", 1, None]},
    {"name": "dict", "state": {"k": "it's", "b": False}}, {"name": "bool", "state": True},
    {"name": "spaced", "state": "No  output", "no_output_minutes": 3},
    {"name": "escape", "state": "tab\there​"}])))
case("lanes since overflow", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[
    {"name": "far", "state": "Working", "since": 1e20}])))
case("lanes since far future", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[
    {"name": "far", "state": "Working", "since": 1e15}])))
case("lanes truncated", "/lanes", lanes_enabled=True, lanes_file=lanes(dict(LANES, lanes=[
    {"name": "lane %02d " % i + "n" * 60, "state": "Working", "since": NOW - i * 60, "next": "x" * 130}
    for i in range(40)])))


def unicode_tables():
    space = [i for i in range(sys.maxunicode + 1) if chr(i).isspace()]
    ranges, start = [], None
    for i in range(sys.maxunicode + 2):
        other = i <= sys.maxunicode and unicodedata.category(chr(i)).startswith("C")
        if other and start is None:
            start = i
        elif not other and start is not None:
            ranges.append([start, i - 1])
            start = None
    return {"unidata_version": unicodedata.unidata_version, "space": space, "other_ranges": ranges}


def generate():
    os.environ["TZ"] = TZ
    time.tzset()
    lanes_command.trusted_owners = lambda: {os.getuid()}
    parent = str(args.tmp_dir) if args.tmp_dir else None
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        cases = [run_case(copy.deepcopy(spec), Path(tmp)) for spec in CASES]
    names = [c["name"] for c in cases]
    assert len(names) == len(set(names)), "duplicate case names"
    fixture = {
        "conversation": CONV,
        "binding": BINDING,
        "rewrite": REWRITE,
        "unicode": unicode_tables(),
        "cases": cases,
    }
    return json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"


def main():
    text = generate()
    if args.check:
        current = FIXTURE.read_bytes() if FIXTURE.exists() else b""
        if current != text.encode():
            print("commands.json is stale: regenerate with gen_commands.py", file=sys.stderr)
            return 1
        return 0
    temporary = FIXTURE.with_name(FIXTURE.name + ".tmp")
    temporary.write_text(text)
    os.replace(temporary, FIXTURE)
    return 0


if __name__ == "__main__":
    sys.exit(main())
