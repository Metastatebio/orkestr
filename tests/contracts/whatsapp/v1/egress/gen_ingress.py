"""Generate (or check) ingress.json from the pinned Python adapter.

The fixture records two intake decisions Core ingress must reproduce:

* `intake`: the real `Handler.intake` of `server.py` run on synthetic relay
  bodies (owner, listed member, unlisted sender; text, attachments, blank,
  oversized and excluded inputs) with a stub handler and ledger. Each case
  keeps the HTTP refusal (status and error code) or the accepted input's
  author role and captured command. Refusals come before command capture,
  attachments disable capture and every verified author is captured.
* `membership`: `participants.membership_request` on a corpus of member
  texts, including Unicode case, word and whitespace edges, and the ranges
  of Python's Unicode `\\w` (`python_word_ranges`) the patterns rely on.

Rust Core's ingress (store-sqlite `whatsapp::ingress`) and
`whatsapp::egress::refusals` must reproduce every case.

Run with `PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B gen_ingress.py [--check]`.
`--adapter-root DIR` reads an installed adapter release (read-only) instead of
this checkout's `compat/v1_runtime`.
"""
import argparse
import json
import os
from pathlib import Path
import re
import sys
import types
import unicodedata

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--adapter-root", type=Path)
parser.add_argument("--check", action="store_true", help="fail if ingress.json differs")
args = parser.parse_args()
sys.dont_write_bytecode = True
root = Path(__file__).resolve().parents[5]
if args.adapter_root is None:
    namespace = types.ModuleType("v2")
    namespace.__path__ = [str(root)]
    sys.modules["v2"] = namespace
else:
    sys.path.insert(0, str(args.adapter_root.resolve()))

from v2.compat.v1_runtime import participants, server  # noqa: E402

FIXTURE = Path(__file__).with_name("ingress.json")
CONV = "8d3c7d1e-1111-4222-8333-444455556666"
OWNER = "scoped-owner:owner-fixture"
MEMBER = "4915550001@c.us"
VIEWER = "4915550002@c.us"
STRANGER = "4915550003@c.us"
HEADER = "[WhatsApp: Fixture group]\n\n"


def config(attachments):
    return {"public_thread_id": "thread-fixture", "chat_id": "1000@g.us", "account_id": "account-fixture",
            "allowed_principals": [OWNER], "owner_label": "Owner",
            "participants": [{"ids": [MEMBER], "label": "Member", "role": "member"},
                             {"ids": [VIEWER], "label": "Viewer", "role": "viewer"}],
            "excluded_public_ids": ["excluded-input"], "attachments": attachments, "conversation_id": CONV,
            "instructions_path": None}


def body(sender, text, attachments, public_id):
    owner = sender == OWNER
    principal = {"connector": "whatsapp", "accountId": "account-fixture", "chatId": "1000@g.us",
                 "threadId": "thread-fixture", "senderId": sender, "participantId": sender, "fromMe": owner}
    value = {"publicThreadId": "thread-fixture", "chatId": "1000@g.us", "accountId": "account-fixture",
             "source": "whatsapp_inbound", "connector": "whatsapp", "role": "user", "from": sender,
             "senderParticipantId": sender, "externalPrincipal": principal,
             "senderTrustLevel": "owner" if owner else "trusted",
             "senderEffectiveRole": "owner" if owner else "trusted",
             "publicMessageId": public_id, "text": text}
    if not owner:
        principal["phoneId"] = sender
        value["senderPhoneId"] = sender
    if attachments:
        value["attachments"] = [{"uploadId": "upload-fixture"}]
    return value


class Ledger:
    def __init__(self):
        self.enqueued = []

    def enqueue(self, value, author, command):
        self.enqueued.append({"author": author, "command": command})
        return {"remote_id": "remote-fixture"}, False


class Handler:
    """The parts of `server.Handler` that `intake` uses."""

    def __init__(self, value):
        self.value = value
        self.answers = []

    def json_body(self, maximum):
        return self.value

    def answer(self, status, value):
        self.answers.append((status, value))


def intake(sender, text, attachments=False, binding_attachments=True, lanes=False, public_id="input-fixture"):
    if lanes:
        os.environ["ORKESTR_LANES_CONVERSATION"] = CONV
    else:
        os.environ.pop("ORKESTR_LANES_CONVERSATION", None)
    ledger = Ledger()
    binding = types.SimpleNamespace(config=config(binding_attachments), ledger=ledger,
                                    stop=types.SimpleNamespace(wake=lambda: None))
    handler = Handler(body(sender, text, attachments, public_id))
    server.Handler.intake(handler, binding)
    (status, value), = handler.answers
    result = {"status": status}
    if value.get("ok"):
        (entry,) = ledger.enqueued
        command = entry["command"]
        result["role"] = entry["author"]["role"]
        result["command"] = None if command is None else {"kind": command["kind"], "text": command["text"]}
    else:
        result["error"] = value["error"]
    return result


ROLES = {"owner": OWNER, "member": MEMBER, "viewer": VIEWER, "stranger": STRANGER}
INTAKE = [
    # (name, role, body, options)
    ("owner help", "owner", "/help", {}),
    ("owner help spaced upper", "owner", "  /HELP \n", {}),
    ("owner help with words", "owner", "/help me", {}),
    ("owner status", "owner", "/status", {}),
    ("owner model", "owner", "/model", {}),
    ("owner switch", "owner", "/switch gpt-6.1-sol high", {}),
    ("owner switch tab", "owner", "/switch\tback", {}),
    ("owner switch glued", "owner", "/switchback", {}),
    ("owner goal list", "owner", "/goal", {}),
    ("owner goal add", "owner", "/goal add Ship the beta | done when it is live", {}),
    ("owner goals plural", "owner", "/goals", {}),
    ("owner tasks", "owner", "/tasks", {}),
    ("owner task done", "owner", "/Task 2 done", {}),
    ("owner caps", "owner", "/caps", {}),
    ("owner caps words", "owner", "/caps please", {}),
    ("owner lanes off", "owner", "/lanes", {}),
    ("owner lanes on", "owner", "/lanes", {"lanes": True}),
    ("owner long switch", "owner", "/switch " + "x" * 1500, {}),
    ("owner long goal", "owner", "/goal add " + "y" * 1200, {}),
    ("owner kelvin help", "owner", "/helpK", {}),
    ("owner dotted status", "owner", "/İstatus", {}),
    ("owner nested header", "owner", "[WhatsApp: x]\n\n/help", {}),
    ("owner text", "owner", "Please summarise the open tasks.", {}),
    ("owner task intake", "owner", "Task: renew the domain", {}),
    ("owner membership text", "owner", "Add Bob to the group", {}),
    ("member help", "member", "/help", {}),
    ("member caps", "member", "/caps", {}),
    ("member goal add", "member", "/goal add Ship it", {}),
    ("member switch", "member", "/switch claude", {}),
    ("member text", "member", "Could you check the invoice?", {}),
    ("member add person", "member", "please add Bob to the group", {}),
    ("member goal membership", "member", "/goal add invite Bob to the group", {}),
    ("member make admin", "member", "make me an admin", {}),
    ("viewer help", "viewer", "/help", {}),
    ("stranger help", "stranger", "/help", {}),
    ("stranger text", "stranger", "hello", {}),
    ("owner attachment help", "owner", "/help", {"attachments": True}),
    ("owner attachment text only binding", "owner", "/help", {"attachments": True, "binding_attachments": False}),
    ("member attachment text only binding", "member", "photo", {"attachments": True, "binding_attachments": False}),
    ("owner blank", "owner", "", {}),
    ("owner blank text only binding", "owner", "   ", {"binding_attachments": False}),
    ("owner oversized", "owner", "a" * 40000, {}),
    ("owner oversized text only binding", "owner", "a" * 40000, {"binding_attachments": False}),
    ("owner excluded", "owner", "/help", {"public_id": "excluded-input"}),
]

MEMBERSHIP = [
    "please add Bob to the group", "Add Bob to this WhatsApp group", "re-add Anna into the chat",
    "readd Anna in the thread", "kick him out of the conversation", "unban Carl from our group",
    "invite Dana as an admin", "remove Eve as member", "add Frank as a participant",
    "make me an admin", "promote Gina to moderator", "demote the owners", "make Hal administrators",
    "change the group permissions", "update binding", "turn on the allow-list", "turn off whitelist",
    "reset chat roles", "edit bot access", "enable orkestr members",
    "grant me access", "give Ivan admin rights", "allow Jo permissions", "authorise Kim role", "authorize Lu roles",
    "approve the join requests", "accept the invitation", "approve participants",
    "Grubu ekle", "gruba ekleyin lütfen", "sohbetten çıkar onu", "sohbetten cikar", "grubu yönetici yap",
    "ekle beni gruba", "davet et sohbete", "çıkarın gruptan", "yönetici yap", "admin et beni", "yetki ver",
    "izin tanı", "erişim aç", "erisim ac",
    "füge Tom zur Gruppe hinzu", "fuege Tom dem chat hinzu", "lade Uwe in den Thread ein", "entferne Vera aus der Gruppe",
    "wirf ihn aus dem chat", "Gruppe Wim hinzufügen", "chat einladen", "zum Admin machen", "als Besitzer",
    "Berechtigung ändern", "Zugriff geben", "Rechte erteilen", "berechtigungen gewähren",
    # Case, whitespace and word edges.
    "ADD BOB TO THE GROUP", "add\tbob\nto the group", "add bob. to the group", "add bob to the groupchat",
    "add bob to　the group", "add\x1cbob to the group", "add bob to the\x1fgroup",
    "İzin ver", "ızin ver", "IZIN VER", "yetkİ ver", "sohbetten ÇIKAR", "sohbetten çikar",
    "ſohbete ekle", "grup eklé", "grup ekle²", "make‿admin", "grant x accesś",
    "make Ⅻ admin", "add bob to the group‍", "addbob to the group", "ad bob to the group",
    "give " + "z" * 60 + " access", "give " + "z" * 61 + " access",
    "Could you check the invoice?", "what about the group dinner?", "I will add sugar to the tea",
    "the chat is quiet", "set a reminder for Friday", "",
]


def word_ranges():
    ranges, start = [], None
    for code in range(0x110000):
        word = re.match(r"\w", chr(code)) is not None
        if word and start is None:
            start = code
        elif not word and start is not None:
            ranges.append([start, code - 1])
            start = None
    if start is not None:
        ranges.append([start, 0x10FFFF])
    return ranges


def main():
    cases = []
    for name, role, text, options in INTAKE:
        cases.append(dict({"name": name, "role": role, "body": text, "header": HEADER,
                           "attachments": options.get("attachments", False),
                           "binding_attachments": options.get("binding_attachments", True),
                           "lanes": options.get("lanes", False),
                           "excluded": options.get("public_id") == "excluded-input"},
                          **intake(ROLES[role], HEADER + text, **options)))
    membership = [{"text": text, "member_not_permitted": participants.membership_request(HEADER + text)}
                  for text in MEMBERSHIP]
    fixture = {"about": "Pinned adapter intake decisions; generated by gen_ingress.py. Do not edit.",
               "intake": cases, "membership": membership, "python_word_ranges": word_ranges(),
               "unidata_version": unicodedata.unidata_version}
    text = json.dumps(fixture, sort_keys=True, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        if FIXTURE.read_text() != text:
            sys.exit("ingress.json differs from the pinned adapter")
        print("ingress.json matches (%d intake, %d membership cases)" % (len(cases), len(membership)))
    else:
        FIXTURE.write_text(text)
        print("wrote ingress.json (%d intake, %d membership cases)" % (len(cases), len(membership)))


main()
