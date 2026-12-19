"""Check the legacy observation mapping, closed variant fields and group commands against the wire fixtures."""

import hashlib
import json
from pathlib import Path
import runpy

HERE = Path(__file__).resolve().parent
BINDINGS = runpy.run_path(str(HERE / "bindings.py"))
EnvelopeV1 = BINDINGS["EnvelopeV1"]
GROUP_BINDINGS = runpy.run_path(str(HERE / "group-bindings.py"))
GroupEnvelopeV1 = GROUP_BINDINGS["GroupEnvelopeV1"]


def load(name):
    return json.loads((HERE / name).read_text(encoding="utf-8"))


def migrate_observation(old):
    # The V1 journal's id is the provider message ID. The V1 public message
    # ID and the remote runtime message ID live in independent namespaces.
    source = old["journal"]
    remote = old["adapter_input"]
    assert remote["replyTo"]["unavailable"] is True
    attachments = []
    for media in old["media"]:
        content = bytes.fromhex(media["fixture_hex"])
        attachments.append({
            "attachment_id": media["id"],
            "content_ref": media["contentRef"],
            "filename": media["filename"],
            "media_type": media["mimetype"],
            "media_kind": media["kind"],
            "size_bytes": str(len(content)),
            "sha256": hashlib.sha256(content).hexdigest(),
        })
    return {
        "schema_version": 1,
        "kind": "inbound_event",
        "scope": {
            "binding_id": old["binding_id"],
            "account_id": old["physical_account_id"],
            "chat_id": source["chat_id"],
            "chat_kind": "group",
        },
        "session_epoch": str(old["session_epoch"]),
        "event_id": old["event_id"],
        "provider_message_id": source["id"],
        "sender_id": old["verified_participant"],
        "from_me": False,
        "sequence": str(old["ingress_sequence"]),
        "observed_at_ms": str(old["observed_at_ms"]),
        "change": {
            "type": "message",
            "text": remote["text"],
            "quote": {"state": "unavailable"},
            "attachments": attachments,
        },
    }


def check_exchange(rows: list[EnvelopeV1]):
    assert {row["kind"] for row in rows} == {"session", "inbound_event", "send", "receipt", "failure"}
    assert all(type(row["schema_version"]) is int and row["schema_version"] == 1 for row in rows)
    first, replay, edit = rows[1:4]
    migrated = migrate_observation(load("legacy-observation.json"))
    assert first == replay == migrated
    assert first["event_id"] != edit["event_id"]
    assert edit["provider_message_id"] == first["provider_message_id"]
    assert int(edit["sequence"]) - int(first["sequence"]) == 1
    send, receipt, failure = rows[4:7]
    assert send["send_id"] == receipt["send_id"]
    assert send["attempt_id"] == receipt["attempt_id"]
    assert send["action"]["attachment"] == migrated["change"]["attachments"][0]
    assert send["action"]["text"].encode("utf-8") == b"Reply\n\nGr\xc3\xbc\xc3\x9fe \xf0\x9f\x93\x8e\n"
    uncertain_send = rows[13]
    assert failure["failed"]["send_id"] == uncertain_send["send_id"]
    assert failure["failed"]["attempt_id"] == uncertain_send["attempt_id"]
    assert failure["failed"]["dispatch"] == "unknown"
    assert uncertain_send["action"]["attachment"] == migrated["change"]["attachments"][1]


def check_unknown_fields():
    variants = {
        "Quote": "QuoteUnavailable",
        "InboundChange": "InboundChangeDelete",
        "Receipt": "ReceiptMarkedRead",
        "FailedOperation": "FailedOperationSession",
    }
    fixture = load("unknown-fields.json")
    for name, binding_name in variants.items():
        wire = fixture[name]
        binding = BINDINGS[binding_name]
        allowed = binding.__annotations__.keys()
        required = binding.__required_keys__
        assert not required <= wire.keys() <= allowed, name
        assert wire.pop("unexpected") is True
        assert required <= wire.keys() <= allowed, name


def closed(binding_name, wire):
    binding = GROUP_BINDINGS[binding_name]
    return binding.__required_keys__ <= wire.keys() <= binding.__annotations__.keys()


def check_group_exchange(rows: list[GroupEnvelopeV1]):
    """Every command gets one result with its command ID; a retried request keeps its group."""
    assert all(type(row["schema_version"]) is int and row["schema_version"] == 1 for row in rows)
    commands, results = {}, {}
    for row in rows:
        suffix = "".join(word.capitalize() for word in row["kind"].split("_"))
        assert closed("GroupEnvelopeV1" + suffix, row), row["kind"]
        if row["kind"] == "group_command":
            command = row["command"]
            assert closed("GroupCommand" + "".join(w.capitalize() for w in command["type"].split("_")), command)
            assert row["command_id"] not in commands
            commands[row["command_id"]] = command
        else:
            result = row["result"]
            assert closed("GroupResult" + result["state"].capitalize(), result)
            assert row["command_id"] in commands and row["command_id"] not in results
            results[row["command_id"]] = result
    assert results.keys() == commands.keys()
    groups = {}
    for command_id, command in commands.items():
        result = results[command_id]
        if command["type"] == "create_group":
            assert 1 <= len(command["title"]) <= 100 and set(command["admins"]) <= set(command["participants"])
            if result["state"] == "created":
                assert result["request_id"] == command["request_id"] and result["chat_id"].endswith("@g.us")
                assert groups.setdefault(command["request_id"], result["chat_id"]) == result["chat_id"]
        elif result["state"] == "metadata":
            assert result["chat_id"] == command["chat_id"]
    sources = [r["source"] for r in results.values() if r["state"] == "created"]
    assert sources == ["provider", "journal"]
    assert any(r["state"] == "failed" and r["dispatch"] == "unknown" for r in results.values())


if __name__ == "__main__":
    check_exchange(load("exchange.json"))
    check_unknown_fields()
    check_group_exchange(load("group-exchange.json"))
