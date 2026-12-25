"""Validate the generation-scoped export proof consumed during route reversal."""
from contextlib import closing, nullcontext
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import stat

from .export_disposition import open_existing_ledger

MAX_JSON_BYTES = 16 * 1024 * 1024
MAX_RECORDS = 10_000


def canonical(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode()


def digest(value):
    return hashlib.sha256(canonical(value)).hexdigest()


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def wire_id(value):
    return isinstance(value, str) and 1 <= len(value) <= 256 and all("!" <= c <= "~" for c in value)


def hex_digest(value):
    return isinstance(value, str) and len(value) == 64 and all(c in "0123456789abcdef" for c in value)


def number(value, lower=0):
    return type(value) is int and value >= lower


def read_json(stream):
    raw = stream.read(MAX_JSON_BYTES + 1)
    require(len(raw) <= MAX_JSON_BYTES, "reversal_json_size")
    return json.loads(raw)


def count_records(*groups):
    require(all(type(group) in (dict, list) for group in groups), "reversal_record_shape")
    require(sum(map(len, groups)) <= MAX_RECORDS, "reversal_record_count")


def inventory(bundle, account, generation, manifest, fenced_epoch):
    """The authenticated Core command supplies this object from its sealed row."""
    require(type(bundle) is dict and set(bundle) == {"digest", "inventory"}, "delivery_proof_shape")
    proof = bundle["inventory"]
    require(type(proof) is dict, "delivery_proof_shape")
    count_records(*(proof[key] for key in ("producer_fences", "coverage", "policies", "receipts")))
    require(hex_digest(bundle["digest"]) and digest(proof) == bundle["digest"], "delivery_proof_digest")
    require(proof.get("version") == 1 and proof.get("account_id") == account
            and proof.get("cut_generation") == generation and proof.get("manifest_digest") == manifest
            and proof.get("fenced_epoch") == fenced_epoch, "delivery_proof_scope")
    fences, windows = {}, {}
    for fence in proof["producer_fences"]:
        key = fence["binding_id"], fence["producer"]
        require(key not in fences and all(map(wire_id, key)) and number(fence["through"])
                and hex_digest(fence["source_digest"]), "delivery_proof_fence")
        fences[key] = fence["through"], fence["source_digest"]
    for row in proof["coverage"]:
        key = row["binding_id"], row["producer"]
        exports = row["exports"]
        require(key not in windows and fences.get(key) == (row["through"], row["source_digest"])
                and type(exports) is list and all(map(wire_id, exports))
                and len(set(exports)) == len(exports), "delivery_proof_coverage")
        windows[key] = set(exports)
    count_records(*(row["exports"] for row in proof["coverage"]))
    require(fences.keys() == windows.keys(), "delivery_proof_coverage")
    policies = {}
    for policy in proof["policies"]:
        scope = policy["scope"]
        binding = scope["binding_id"]
        require(binding not in policies and scope["account_id"] == account
                and wire_id(scope["chat_id"]) and number(policy["binding_generation"], 1)
                and number(policy["policy"]["revision"]), "delivery_proof_policy_scope")
        settings = policy["policy"]["settings"]
        require(all(type(settings[k]) is bool for k in ("owner_only_verified", "has_listed_participants")),
                "delivery_proof_policy_values")
        require((binding, "legacy_outbox") in windows and (binding, "legacy_rediscovery") in windows,
                "delivery_proof_legacy_coverage")
        policies[binding] = policy
    require(all(binding in policies for binding, _ in windows), "delivery_proof_binding")
    seen = set()
    for entry in proof["receipts"]:
        source = entry["source"]
        key = source["key"]
        binding, producer, export = key["binding_id"], key["producer"], key["export_id"]
        parent = source["parent_public_message_id"]
        identity = binding, entry["legacy_thread"], parent, export
        require(identity not in seen and all(map(wire_id, identity)), "delivery_proof_export")
        seen.add(identity)
        policy = policies.get(binding)
        require(policy is not None and policy["scope"] == entry["scope"]
                and policy["binding_generation"] == entry["binding_generation"]
                and source["cut_generation"] == generation
                and number(source["source_cursor"], 1)
                and (binding, producer) in windows
                and source["source_cursor"] <= fences[binding, producer][0]
                and export in windows[binding, producer], "delivery_proof_receipt_scope")
        windows[binding, producer].remove(export)
        expected_job = f"core-reversal:{generation}:" + digest([1, account, key])
        require(entry["outbox_job_id"] == expected_job, "delivery_proof_job")
        disposition = entry["disposition"]
        if disposition["kind"] == "unsent":
            ref = disposition["adoption_ref"]
            require(isinstance(ref, str) and ref.startswith("sha256:") and hex_digest(ref[7:])
                    and ref == source["adoption_ref"], "delivery_proof_adoption")
        else:
            acknowledgement(entry)
    require(not any(windows.values()), "delivery_proof_missing_export")
    return proof


def acknowledgement(entry):
    source, result = entry["source"], entry["disposition"]
    ack = {"parentPublicMessageId": source["parent_public_message_id"]}
    if result["kind"] == "sent":
        ids = result["provider_ids"]
        count_records(ids)
        require(type(ids) is list and ids and all(map(wire_id, ids))
                and len(ids) == len(set(ids)) and number(result["confirmed_ms"]), "delivery_proof_acceptance")
        seconds, millis = divmod(result["confirmed_ms"], 1000)
        try:
            confirmed = datetime.fromtimestamp(seconds, timezone.utc).replace(microsecond=millis * 1000)
        except (OverflowError, OSError, ValueError):
            raise ValueError("delivery_proof_time") from None
        return dict(ack, outcome="delivered", outboxJobId=entry["outbox_job_id"],
                    connectorMessageIds=ids, deliveredAt=confirmed.isoformat(), deliveryState="accepted")
    require(result["kind"] == "silent" and result["terminal"] in {"no_reply", "superseded", "suppressed"}
            and wire_id(result["cause"]), "delivery_proof_terminal")
    return dict(ack, outcome=result["terminal"], reason=result["cause"])


def ledger_path(path):
    return Path(str(path) + ".core-reversal.json")


def load_ledger(path, scope):
    from .config import private_json
    try:
        record = private_json(ledger_path(path), max_bytes=MAX_JSON_BYTES)
    except FileNotFoundError:
        return None
    require(record.get("version") == 1 and record.get("scope") == scope, "ledger_receipt_scope")
    payload = record["payload"]
    count_records(payload["receipts"], payload["applications"])
    require(type(payload["receipts"]) is list and type(payload["applications"]) is dict,
            "ledger_receipt_shape")
    require(hex_digest(record["digest"]) and digest(payload) == record["digest"], "ledger_receipt_digest")
    return payload


def ledger_record(scope, existing, handback, receipts):
    existing = existing or {"applications": {}, "receipts": []}
    applications = dict(existing["applications"])
    generation = str(handback["cut_generation"])
    previous = applications.get(generation)
    if previous is not None:
        require(previous == handback, "ledger_receipt_application_conflict")
    elif applications:
        require(int(generation) > max(map(int, applications)), "ledger_receipt_stale_generation")
    applications[generation] = handback
    merged = {}
    for entry in [*existing["receipts"], *receipts]:
        identity = entry["source"]["key"]["export_id"]
        old = merged.setdefault(identity, entry)
        require(old == entry, "ledger_receipt_export_conflict")
    payload = {"applications": applications, "receipts": list(merged.values())}
    count_records(payload["applications"], payload["receipts"])
    value = {"version": 1, "scope": scope, "payload": payload, "digest": digest(payload)}
    raw = canonical(value) + b"\n"
    require(len(raw) <= MAX_JSON_BYTES, "reversal_json_size")
    return raw


def entry_matches_ledger(entry, scope):
    return (entry["scope"]["account_id"], entry["scope"]["chat_id"], entry["legacy_thread"]) == (
        scope["account_id"], scope["chat_id"], scope["public_thread_id"],
    )


def reconcile(db, scope, receipts, adoptions=None, *, writer=None):
    """Check receipts and, under explicit rollback custody, apply their effects."""
    from .ledger import Ledger

    for entry in receipts:
        require(entry_matches_ledger(entry, scope), "ledger_receipt_scope")
        source = entry["source"]
        export = source["key"]["export_id"]
        parent = source["parent_public_message_id"]
        row = db.execute(
            "SELECT e.source_key,e.outcome,e.ack,i.data,e.input_id,e.kind,e.message "
            "FROM exports e LEFT JOIN inputs i ON e.input_id=i.remote_id WHERE e.export_id=?", (export,)
        ).fetchone() if db is not None else None
        if row:
            source_key, outcome, ack, raw, input_id, kind, message = row
            require(raw is not None, "ledger_receipt_parent")
            data = json.loads(raw)
            check_parent(data, parent, scope, "ledger_receipt_parent")
        if entry["disposition"]["kind"] == "unsent":
            if row:
                if adoptions is not None:
                    require(outcome is None and ack is None and not data.get("settled"),
                            "ledger_adoption_not_unsent")
                if outcome is None or outcome == "uncertain":
                    require_adoption(source, scope, parent, kind, source_key, input_id, json.loads(message))
            else:
                check_adoption(db, scope, entry, adoptions, writer is not None)
        elif row:
            ack = acknowledgement(entry)
            if writer is None:
                Ledger._check_acknowledgement(db, export, ack, reversal=True)
            else:
                writer._acknowledge_in(db, export, ack, reversal=True)


def check_parent(data, parent, scope, reason):
    require(data.get("public_id") == parent and all(
        data.get(key) == scope[key] for key in ("account_id", "chat_id", "public_thread_id")
    ), reason)


def require_adoption(source, scope, parent, kind, source_key, input_id, message):
    payload = {"scope": scope, "parent_public_message_id": parent, "kind": kind,
               "source_key": source_key, "input_id": input_id, "message": message}
    require(source["adoption_ref"] == "sha256:" + digest(payload), "ledger_adoption_digest")
    return payload


def check_adoption(db, scope, entry, adoptions, apply):
    source = entry["source"]
    ref = source["adoption_ref"]
    payload = adoptions.get(ref) if adoptions is not None else None
    require(db is not None and type(payload) is dict, "ledger_adoption_missing")
    export, parent = source["key"]["export_id"], source["parent_public_message_id"]
    message, kind = payload.get("message"), payload.get("kind")
    source_key, input_id = payload.get("source_key"), payload.get("input_id")
    require(type(message) is dict and message.get("id") == export
            and payload.get("parent_public_message_id") == parent and payload.get("scope") == scope
            and kind in {"final", "progress"} and wire_id(source_key) and wire_id(input_id),
            "ledger_adoption_scope")
    require(require_adoption(source, scope, parent, kind, source_key, input_id, message) == payload,
            "ledger_adoption_scope")
    row = db.execute("SELECT data FROM inputs WHERE remote_id=? AND public_id=?", (input_id, parent)).fetchone()
    require(row is not None, "ledger_adoption_parent")
    data = json.loads(row[0])
    check_parent(data, parent, scope, "ledger_adoption_parent")
    require(not data.get("settled"), "ledger_adoption_parent")
    require(not db.execute("SELECT 1 FROM exports WHERE source_key=?", (source_key,)).fetchone(),
            "ledger_adoption_source_conflict")
    if apply:
        db.execute("INSERT INTO exports(export_id,input_id,kind,source_key,message) VALUES(?,?,?,?,?)",
                   (export, input_id, kind, source_key, canonical(message).decode()))


def stopped_ledger(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return nullcontext(None)
    require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o077,
            "ledger_permissions")
    # Stopped adapter ledgers use a rollback journal. Refuse recovery or a
    # WAL snapshot here; immutable SQLite never writes database side files.
    for suffix in ("-journal", "-wal"):
        require(not os.path.lexists(str(path) + suffix), "ledger_recovery_required")
    return closing(open_existing_ledger(path, immutable=True))


def review_from_registry(registry, request):
    """Return a checked rollback plan without creating or changing Legacy files."""
    proof = inventory(request["bundle"], request["account_id"], request["cut_generation"],
                      request["manifest_digest"], request["fenced_epoch"])
    expected, adoptions = request["bindings"], request["adoptions"]
    count_records(expected, adoptions)
    require(type(expected) is dict and type(adoptions) is dict, "ledger_inventory_shape")
    actual = {}
    for location, document in registry._documents(max_bytes=MAX_JSON_BYTES):
        require(isinstance(document, dict), "ledger_binding_invalid")
        scope = document["scope"]
        if scope["account_id"] != request["account_id"]:
            continue
        physical = scope["chat_id"], scope["public_thread_id"]
        require(physical not in actual, "ledger_duplicate_binding")
        actual[physical] = (location, document)

    by_binding = {binding: [] for binding in expected}
    for entry in proof["receipts"]:
        binding = entry["scope"]["binding_id"]
        require(binding in by_binding, "ledger_inventory_binding_set")
        by_binding[binding].append(entry)
    handback = {"cut_generation": request["cut_generation"], "inventory_digest": request["bundle"]["digest"],
                "fenced_epoch": request["fenced_epoch"]}
    targets = {}
    for row in proof["policies"]:
        binding = row["scope"]["binding_id"]
        review = expected.get(binding)
        require(type(review) is dict and review["binding_generation"] == row["binding_generation"]
                and review["chat_id"] == row["scope"]["chat_id"], "ledger_binding_generation")
        physical = review["chat_id"], review["public_thread_id"]
        require(physical in actual, "ledger_binding_missing")
        location, doc = actual.pop(physical)
        policy = row["policy"]
        settings = policy["settings"]
        verified = (policy["revision"] > 0 and settings["owner_only_verified"]
                    and settings["has_listed_participants"] == bool(doc["participants"])
                    and review["participant_digest"] == participant_digest(location, doc))
        require(not location.startswith("static:") or not verified, "ledger_static_policy_projection")
        scope, path = doc["scope"], Path(registry._ledger_path(doc))
        require(str(path) == review["ledger_path"] and location == review["binding_path"],
                "ledger_inventory_target_path")
        receipts = by_binding[binding]
        installed = load_ledger(path, scope)
        record = ledger_record(scope, installed, handback, receipts)
        admitted = {entry["source"]["key"]["export_id"] for entry in receipts}
        with stopped_ledger(path) as db:
            if db is not None:
                identity = json.dumps({"schema": 1, "scope": scope}, sort_keys=True, separators=(",", ":"))
                require(db.execute("SELECT identity FROM ledger_scope WHERE singleton=1").fetchone() == (identity,),
                        "ledger_scope_changed")
                pending = db.execute("SELECT export_id FROM exports WHERE outcome IS NULL OR outcome='uncertain'")
                require(all(export in admitted for export, in pending), "ledger_inventory_unaccounted_exports")
            reconcile(db, scope, receipts, adoptions)
        targets[binding] = dict(scope=scope, path=path, receipts=receipts, record=record, location=location,
                                owner_only_verified=verified)
    require(targets.keys() == expected.keys(), "ledger_inventory_binding_set")
    return dict(handback, version=1, account_id=request["account_id"], bindings=sorted(targets)), targets


def participant_digest(location, document):
    from .config import private_json
    participants = document["participants"] if location.startswith("static:") else private_json(location, max_bytes=MAX_JSON_BYTES).get("participants", [])
    return digest(participants)
