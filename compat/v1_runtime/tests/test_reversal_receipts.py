from contextlib import closing
from io import BytesIO
import json
from pathlib import Path
import sqlite3
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from v2.compat.v1_runtime.ledger import Ledger
from v2.compat.v1_runtime import reversal_receipts as receipts
from v2.compat.v1_runtime.reversal_receipts import digest, inventory, reconcile


ACCOUNT = "fixture-account"
BINDING = "fixture-binding"
CHAT = "123@g.us"
THREAD = "fixture-thread"
MANIFEST = "a" * 64
SCOPE = {"account_id": ACCOUNT, "chat_id": CHAT, "public_thread_id": THREAD}
ROUTE = {"binding_id": BINDING, "account_id": ACCOUNT, "chat_id": CHAT, "chat_kind": "group"}
HANDOFF = {"cut_generation": 7, "inventory_digest": MANIFEST, "fenced_epoch": 2}


def entry(export, parent, disposition):
    key = {"binding_id": BINDING, "producer": "reply", "export_id": export}
    return {
        "scope": ROUTE, "binding_generation": 1, "legacy_thread": THREAD,
        "source": {"key": key, "cut_generation": 7, "source_id": "input",
                   "source_revision": 1, "source_cursor": 1,
                   "parent_public_message_id": parent, "adoption_ref": disposition.get("adoption_ref")},
        "outbox_job_id": "core-reversal:7:" + digest([1, ACCOUNT, key]), "disposition": disposition,
    }


def package(receipts):
    producers = ["reply", "legacy_outbox", "legacy_rediscovery"]
    fences = [{"binding_id": BINDING, "producer": name, "through": 1, "source_digest": MANIFEST}
              for name in producers]
    proof = {
        "version": 1, "account_id": ACCOUNT, "cut_generation": 7,
        "manifest_digest": MANIFEST, "fenced_epoch": 2,
        "producer_fences": fences, "coverage": [
            dict(item, exports=[row["source"]["key"]["export_id"] for row in receipts]
                 if item["producer"] == "reply" else []) for item in fences],
        "policies": [{"scope": ROUTE, "binding_generation": 1, "policy": {
            "revision": 0, "settings": {"owner_only_verified": False, "has_listed_participants": False}}}],
        "receipts": receipts,
    }
    return {"digest": digest(proof), "inventory": proof}


class ReversalReceipts(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "ledger.sqlite3"
        self.ledger = Ledger(self.path, SCOPE)

    def put(self, parent, export=None, *, text="fixture reply", ledger=None):
        ledger = ledger or self.ledger
        data = dict(SCOPE, public_id=parent, remote_id="input-" + parent, text="fixture")
        with ledger.connect() as db:
            db.execute("INSERT INTO inputs VALUES(?,?,?,?)", (parent, "fixture", data["remote_id"], json.dumps(data)))
            if export:
                ledger._export(db, data, "final", "final:" + data["remote_id"],
                                    {"id": export, "role": "assistant", "text": text})

    def record(self, entries):
        sidecar = receipts.ledger_path(self.path)
        sidecar.write_bytes(receipts.ledger_record(SCOPE, receipts.load_ledger(self.path, SCOPE), HANDOFF, entries))
        sidecar.chmod(0o600)

    def registry_request(self, entries):
        binding_path = self.path.with_name("fixture-binding.json")
        binding_path.write_text('{"participants":[],"owner_only_verified":true}')
        binding_path.chmod(0o600)
        registry = SimpleNamespace(
            _documents=lambda **_: [(str(binding_path), {"scope": SCOPE, "participants": []})],
            _ledger_path=lambda _: self.path,
        )
        request = {
            "bundle": package(entries), "account_id": ACCOUNT, "cut_generation": 7,
            "manifest_digest": MANIFEST, "fenced_epoch": 2, "adoptions": {},
            "bindings": {BINDING: {"binding_generation": 1, "chat_id": CHAT,
                                   "public_thread_id": THREAD, "participant_digest": digest([]),
                                   "binding_path": str(binding_path), "ledger_path": str(self.path)}},
        }
        return registry, request

    def snapshot(self):
        return {path.name: (path.read_bytes(), path.stat().st_mtime_ns) for path in self.path.parent.iterdir()}

    def test_terminal_receipt_applies_to_present_and_later_exports(self):
        ids = ["provider-" + str(i) for i in range(35)]
        sent = {"kind": "sent", "provider_ids": ids, "confirmed_ms": 1234}
        now, later = entry("export-now", "a", sent), entry("export-later", "b", sent)
        self.put("a", "export-now")
        bundle = package([now, later])
        validated = inventory(bundle, ACCOUNT, 7, MANIFEST, 2)
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(db, SCOPE, validated["receipts"], writer=self.ledger)
        self.record(validated["receipts"])
        restored = Ledger(self.path, SCOPE)
        self.assertEqual(restored.messages(), [])
        self.put("b", "export-later", ledger=restored)
        before = self.snapshot()
        self.assertEqual(restored.messages(), [])
        self.assertEqual(self.snapshot(), before)
        with restored.connect() as db:
            for outcome, ack in db.execute("SELECT outcome,ack FROM exports"):
                self.assertEqual(outcome, "delivered")
                self.assertEqual(json.loads(ack)["connectorMessageIds"], ids)
        self.assertEqual(Ledger(self.path, SCOPE).messages(), [])

    def test_stale_epoch_hole_and_wrong_parent_refuse(self):
        receipt = entry("export", "actual", {"kind": "silent", "terminal": "suppressed", "cause": "policy"})
        bundle = package([receipt])
        with self.assertRaisesRegex(ValueError, "delivery_proof_scope"):
            inventory(bundle, ACCOUNT, 7, MANIFEST, 3)
        proof = bundle["inventory"]
        proof["coverage"][0]["exports"].append("missing-export")
        with self.assertRaisesRegex(ValueError, "delivery_proof_missing_export"):
            inventory({"digest": digest(proof), "inventory": proof}, ACCOUNT, 7, MANIFEST, 2)
        self.put("different", "export")
        registry, request = self.registry_request([receipt])
        with self.assertRaisesRegex(ValueError, "ledger_receipt_parent"):
            receipts.review_from_registry(registry, request)

    def test_adoption_is_once_and_uses_original_export_id(self):
        self.put("a")
        original = {"scope": SCOPE, "parent_public_message_id": "a", "kind": "final",
                    "source_key": "final:input-a", "input_id": "input-a",
                    "message": {"id": "export", "role": "assistant", "text": "original"}}
        ref = "sha256:" + digest(original)
        receipt = entry("export", "a", {"kind": "unsent", "adoption_ref": ref})
        registry, request = self.registry_request([receipt])
        request["adoptions"][ref] = original
        before = self.snapshot()
        receipts.review_from_registry(registry, request)
        self.assertEqual(self.snapshot(), before)
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(db, SCOPE, [receipt], request["adoptions"], writer=self.ledger)
            reconcile(db, SCOPE, [receipt], request["adoptions"], writer=self.ledger)
        self.record([receipt])
        messages = Ledger(self.path, SCOPE).messages()
        self.assertEqual([msg["id"] for msg in messages], ["input-a", "export"])
        self.assertEqual(messages[-1]["text"], "original")

    def test_existing_unsent_export_requires_exact_approved_body(self):
        self.put("a", "export", text="different body")
        with self.ledger.connect() as db:
            message = json.loads(db.execute("SELECT message FROM exports").fetchone()[0])
        original = {"scope": SCOPE, "parent_public_message_id": "a", "kind": "final",
                    "source_key": "final:input-a", "input_id": "input-a",
                    "message": dict(message, text="approved original")}
        ref = "sha256:" + digest(original)
        receipt = entry("export", "a", {"kind": "unsent", "adoption_ref": ref})
        registry, request = self.registry_request([receipt])
        request["adoptions"][ref] = original
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, "ledger_adoption_digest"):
            receipts.review_from_registry(registry, request)
        self.assertEqual(self.snapshot(), before)
        with self.ledger.connect() as db:
            db.execute("UPDATE exports SET message=?", (json.dumps(original["message"]),))
        receipts.review_from_registry(registry, request)
        self.record([receipt])
        reader = Ledger(self.path, SCOPE)
        self.assertEqual(reader.messages()[-1]["text"], "approved original")
        with self.ledger.connect() as db:
            db.execute("UPDATE exports SET message=?", (json.dumps(message),))
        with self.assertRaisesRegex(ValueError, "ledger_adoption_digest"):
            reader.messages()

    def test_reader_previews_terminal_ack_and_policy_projection_without_writes(self):
        receipt = entry("export", "a", {"kind": "silent", "terminal": "suppressed", "cause": "policy"})
        self.put("a", "export")
        registry, request = self.registry_request([receipt])
        before = self.snapshot()
        result, targets = receipts.review_from_registry(registry, request)
        self.assertEqual(result["inventory_digest"], request["bundle"]["digest"])
        self.assertEqual(result, receipts.review_from_registry(registry, request)[0])
        self.assertFalse(targets[BINDING]["owner_only_verified"])
        self.assertEqual(self.snapshot(), before)
        with self.ledger.connect() as db:
            self.assertEqual(db.execute("SELECT outcome,ack FROM exports").fetchone(), (None, None))
        self.path.unlink()
        before = self.snapshot()
        receipts.review_from_registry(registry, request)
        self.assertEqual(self.snapshot(), before)
        request["bindings"][BINDING]["binding_generation"] = 2
        with self.assertRaisesRegex(ValueError, "ledger_binding_generation"):
            receipts.review_from_registry(registry, request)

    def test_stopped_ledger_preserves_readonly_uri_and_timeout(self):
        path = self.path.with_name("ledger #1?review.sqlite3")
        self.path.rename(path)
        before = self.snapshot()
        with closing(sqlite3.connect(path)) as writer:
            writer.execute("BEGIN EXCLUSIVE")
            with receipts.stopped_ledger(path) as db:
                self.assertEqual(db.execute("PRAGMA busy_timeout").fetchone(), (5000,))
                self.assertEqual(db.execute("SELECT COUNT(*) FROM inputs").fetchone(), (0,))
                with self.assertRaisesRegex(sqlite3.OperationalError, "readonly"):
                    db.execute("DELETE FROM inputs")
        with self.assertRaises(sqlite3.ProgrammingError):
            db.execute("SELECT 1")
        self.assertEqual(self.snapshot(), before)
        for suffix in ("-journal", "-wal"):
            sidecar = path.with_name(path.name + suffix)
            sidecar.touch()
            with self.assertRaisesRegex(ValueError, "ledger_recovery_required"):
                receipts.stopped_ledger(path)
            sidecar.unlink()

    def test_rejects_oversized_input_before_json_parsing(self):
        with patch.object(receipts, "MAX_JSON_BYTES", 32):
            stream = BytesIO(b" " * 64 + b"{}")
            with self.assertRaisesRegex(ValueError, "reversal_json_size"):
                receipts.read_json(stream)
            self.assertEqual(stream.tell(), 33)
            self.assertEqual(receipts.read_json(BytesIO(b" " * 30 + b"{}")), {})
            sidecar = receipts.ledger_path(self.path)
            sidecar.write_bytes(b" " * 64 + b"{}")
            sidecar.chmod(0o600)
            with self.assertRaisesRegex(ValueError, "private_file_size"):
                receipts.load_ledger(self.path, SCOPE)

    def test_small_input_with_too_many_records_is_refused(self):
        rows = [entry(f"export-{i}", f"parent-{i}",
                      {"kind": "silent", "terminal": "suppressed", "cause": "policy"}) for i in range(10)]
        bundle = package(rows)
        self.assertLess(len(receipts.canonical(bundle)), receipts.MAX_JSON_BYTES)
        with patch.object(receipts, "MAX_RECORDS", 16):
            with self.assertRaisesRegex(ValueError, "reversal_record_count"):
                inventory(bundle, ACCOUNT, 7, MANIFEST, 2)

    def test_existing_acceptance_must_match_the_ordered_ids(self):
        self.put("a", "export")
        self.ledger.acknowledge("export", {"outcome": "delivered", "parentPublicMessageId": "a",
                                          "outboxJobId": "native-job", "connectorMessageIds": ["one", "two"]})
        conflict = entry("export", "a", {"kind": "sent", "provider_ids": ["two", "one"], "confirmed_ms": 14})
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            with self.assertRaisesRegex(ValueError, "reversal_ack_conflict"):
                reconcile(db, SCOPE, [conflict], writer=self.ledger)
        equivalent = entry("export", "a", {"kind": "sent", "provider_ids": ["one", "two"], "confirmed_ms": 14})
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(db, SCOPE, [equivalent], writer=self.ledger)
            outcome, ack = db.execute("SELECT outcome,ack FROM exports").fetchone()
            self.assertEqual(outcome, "delivered")
            self.assertEqual(json.loads(ack)["outboxJobId"], "native-job")
