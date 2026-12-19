import json
from pathlib import Path
import tempfile
import unittest

from v2.compat.v1_runtime.ledger import Ledger
from v2.compat.v1_runtime.reversal_receipts import digest, inventory, persist_ledger, reconcile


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

    def put(self, parent, export=None):
        data = dict(SCOPE, public_id=parent, remote_id="input-" + parent, text="fixture")
        with self.ledger.connect() as db:
            db.execute("INSERT INTO inputs VALUES(?,?,?,?)", (parent, "fixture", data["remote_id"], json.dumps(data)))
            if export:
                self.ledger._export(db, data, "final", "final:" + data["remote_id"],
                                    {"id": export, "role": "assistant", "text": "fixture reply"})

    def test_terminal_receipt_applies_to_present_and_later_exports(self):
        ids = ["provider-" + str(i) for i in range(35)]
        sent = {"kind": "sent", "provider_ids": ids, "confirmed_ms": 1234}
        now, later = entry("export-now", "a", sent), entry("export-later", "b", sent)
        self.put("a", "export-now")
        bundle = package([now, later])
        validated = inventory(bundle, ACCOUNT, 7, MANIFEST, 2)
        persist_ledger(self.path, SCOPE, HANDOFF, validated["receipts"])
        restored = Ledger(self.path, SCOPE)
        self.assertEqual(restored.messages(), [])
        self.put("b", "export-later")
        self.assertEqual(restored.messages(), [])
        with restored.connect() as db:
            for outcome, ack in db.execute("SELECT outcome,ack FROM exports"):
                self.assertEqual(outcome, "delivered")
                self.assertEqual(json.loads(ack)["connectorMessageIds"], ids)
        persist_ledger(self.path, SCOPE, HANDOFF, validated["receipts"])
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
        persist_ledger(self.path, SCOPE, HANDOFF, [receipt])
        with self.assertRaisesRegex(ValueError, "ledger_receipt_parent"):
            Ledger(self.path, SCOPE).messages()

    def test_adoption_is_once_and_uses_original_export_id(self):
        self.put("a")
        original = {"scope": SCOPE, "parent_public_message_id": "a", "kind": "final",
                    "source_key": "final:input-a", "input_id": "input-a",
                    "message": {"id": "export", "role": "assistant", "text": "original"}}
        ref = "sha256:" + digest(original)
        receipt = entry("export", "a", {"kind": "unsent", "adoption_ref": ref})
        persist_ledger(self.path, SCOPE, HANDOFF, [receipt])
        ledger = Ledger(self.path, SCOPE)
        with ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(ledger, db, [receipt], {ref: original})
            reconcile(ledger, db, [receipt], {ref: original})
        messages = ledger.messages()
        self.assertEqual([msg["id"] for msg in messages], ["input-a", "export"])

    def test_installer_reads_back_authoritative_binding_and_retries(self):
        from types import SimpleNamespace
        from v2.compat.v1_runtime.reversal_receipts import install_from_registry

        receipt = entry("export", "a", {"kind": "silent", "terminal": "suppressed", "cause": "policy"})
        self.put("a", "export")
        binding_path = self.path.with_name("fixture-binding.json")
        binding_path.write_text('{"participants":[],"owner_only_verified":true}')
        binding_path.chmod(0o600)
        registry = SimpleNamespace(
            _documents=lambda: [(str(binding_path), {"scope": SCOPE, "participants": []})],
            _ledger_path=lambda _: self.path,
        )
        request = {
            "bundle": package([receipt]), "account_id": ACCOUNT, "cut_generation": 7,
            "manifest_digest": MANIFEST, "fenced_epoch": 2, "adoptions": {},
            "bindings": {BINDING: {"binding_generation": 1, "chat_id": CHAT,
                                   "public_thread_id": THREAD, "participant_digest": digest([])}},
        }
        result = install_from_registry(registry, request)
        self.assertEqual(result["inventory_digest"], request["bundle"]["digest"])
        self.assertEqual(result, install_from_registry(registry, request))
        self.assertFalse(result["policy_projections"][BINDING]["owner_only_verified"])
        self.assertFalse(json.loads(binding_path.read_bytes())["owner_only_verified"])
        self.assertEqual(Ledger(self.path, SCOPE).messages(), [])
        request["bindings"][BINDING]["binding_generation"] = 2
        with self.assertRaisesRegex(ValueError, "ledger_binding_generation"):
            install_from_registry(registry, request)

    def test_existing_acceptance_must_match_the_ordered_ids(self):
        self.put("a", "export")
        self.ledger.acknowledge("export", {"outcome": "delivered", "parentPublicMessageId": "a",
                                          "outboxJobId": "native-job", "connectorMessageIds": ["one", "two"]})
        conflict = entry("export", "a", {"kind": "sent", "provider_ids": ["two", "one"], "confirmed_ms": 14})
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            with self.assertRaisesRegex(ValueError, "reversal_ack_conflict"):
                reconcile(self.ledger, db, [conflict])
        equivalent = entry("export", "a", {"kind": "sent", "provider_ids": ["one", "two"], "confirmed_ms": 14})
        with self.ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(self.ledger, db, [equivalent])
            outcome, ack = db.execute("SELECT outcome,ack FROM exports").fetchone()
            self.assertEqual(outcome, "delivered")
            self.assertEqual(json.loads(ack)["outboxJobId"], "native-job")
