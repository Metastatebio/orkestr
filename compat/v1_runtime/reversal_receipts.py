"""Validate the generation-scoped export proof consumed during route reversal."""
from datetime import datetime, timezone
import hashlib
import json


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


def inventory(bundle, account, generation, manifest, fenced_epoch):
    """The authenticated Core command supplies this object from its sealed row."""
    require(type(bundle) is dict and set(bundle) == {"digest", "inventory"}, "delivery_proof_shape")
    proof = bundle["inventory"]
    require(type(proof) is dict and hex_digest(bundle["digest"]) and digest(proof) == bundle["digest"],
            "delivery_proof_digest")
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
            require(wire_id(ref) and ref == source["adoption_ref"], "delivery_proof_adoption")
        else:
            acknowledgement(entry)
    require(not any(windows.values()), "delivery_proof_missing_export")
    return proof


def acknowledgement(entry):
    source, result = entry["source"], entry["disposition"]
    ack = {"parentPublicMessageId": source["parent_public_message_id"]}
    if result["kind"] == "sent":
        ids = result["provider_ids"]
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
    from pathlib import Path
    return Path(str(path) + ".core-reversal.json")


def load_ledger(path, scope):
    from .config import private_json
    try:
        record = private_json(ledger_path(path))
    except FileNotFoundError:
        return None
    require(record.get("version") == 1 and record.get("scope") == scope, "ledger_receipt_scope")
    payload = record["payload"]
    require(hex_digest(record["digest"]) and digest(payload) == record["digest"], "ledger_receipt_digest")
    require(type(payload["receipts"]) is list and type(payload["applications"]) is dict,
            "ledger_receipt_shape")
    return payload


def persist_ledger(path, scope, handback, receipts):
    """Called under the stopped Legacy custody lock. Retain prior generations."""
    import os
    from tempfile import NamedTemporaryFile

    target = ledger_path(path)
    existing = load_ledger(path, scope) or {"applications": {}, "receipts": []}
    applications = dict(existing["applications"])
    generation = str(handback["cut_generation"])
    previous = applications.get(generation)
    if previous is not None:
        require(previous == handback, "ledger_receipt_application_conflict")
    if applications:
        require(previous is not None or int(generation) > max(map(int, applications)),
                "ledger_receipt_stale_generation")
    applications[generation] = handback
    merged = {}
    for entry in [*existing["receipts"], *receipts]:
        key = entry["source"]["key"]
        identity = key["export_id"]
        old = merged.setdefault(identity, entry)
        require(old == entry, "ledger_receipt_export_conflict")
    payload = {"applications": applications, "receipts": list(merged.values())}
    value = {"version": 1, "scope": scope, "payload": payload, "digest": digest(payload)}
    with NamedTemporaryFile(dir=target.parent, prefix=".core-reversal-", delete=False) as file:
        temporary = file.name
        try:
            file.write(canonical(value) + b"\n")
            file.flush()
            os.fsync(file.fileno())
            os.replace(temporary, target)
            fd = os.open(target.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        finally:
            try:
                os.unlink(temporary)
            except FileNotFoundError:
                pass
    require(load_ledger(path, scope) == payload, "ledger_receipt_readback")
    return payload


def entry_matches_ledger(entry, scope):
    return (entry["scope"]["account_id"], entry["scope"]["chat_id"], entry["legacy_thread"]) == (
        scope["account_id"], scope["chat_id"], scope["public_thread_id"],
    )


def ledger_export(db, export):
    return db.execute(
        "SELECT e.source_key,e.outcome,e.ack,i.data FROM exports e JOIN inputs i ON e.input_id=i.remote_id "
        "WHERE e.export_id=?", (export,)
    ).fetchone()


def reconcile(ledger, db, receipts, adopt=None):
    """Match receipts before any export can enter a listing or be rediscovered."""
    for entry in receipts:
        require(entry_matches_ledger(entry, ledger.scope), "ledger_receipt_scope")
        source = entry["source"]
        export = source["key"]["export_id"]
        parent = source["parent_public_message_id"]
        row = ledger_export(db, export)
        if row:
            data = json.loads(row[3])
            require(data.get("public_id") == parent and data.get("account_id") == ledger.scope["account_id"]
                    and data.get("chat_id") == ledger.scope["chat_id"]
                    and data.get("public_thread_id") == ledger.scope["public_thread_id"], "ledger_receipt_parent")
        if entry["disposition"]["kind"] == "unsent":
            if adopt is not None:
                if row is None:
                    adopt_export(ledger, db, entry, adopt.get(source["adoption_ref"]))
                else:
                    require(row[1] is None and row[2] is None and not data.get("settled"),
                            "ledger_adoption_not_unsent")
            elif row is None:
                raise ValueError("ledger_adoption_missing")
        elif row is not None:
            ledger._acknowledge_in(db, export, acknowledgement(entry), reversal=True)


def adopt_export(ledger, db, entry, payload):
    """Materialize the reviewed original under its one existing export key."""
    require(type(payload) is dict, "ledger_adoption_missing")
    source = entry["source"]
    require(source["adoption_ref"] == "sha256:" + digest(payload), "ledger_adoption_digest")
    export = source["key"]["export_id"]
    parent = source["parent_public_message_id"]
    message = payload.get("message")
    require(type(message) is dict and message.get("id") == export
            and payload.get("parent_public_message_id") == parent
            and payload.get("scope") == ledger.scope and payload.get("kind") in {"final", "progress"}
            and wire_id(payload.get("source_key")) and wire_id(payload.get("input_id")),
            "ledger_adoption_scope")
    row = db.execute("SELECT data FROM inputs WHERE remote_id=? AND public_id=?",
                     (payload["input_id"], parent)).fetchone()
    require(row is not None, "ledger_adoption_parent")
    data = json.loads(row[0])
    require(not data.get("settled") and data.get("account_id") == ledger.scope["account_id"]
            and data.get("chat_id") == ledger.scope["chat_id"]
            and data.get("public_thread_id") == ledger.scope["public_thread_id"], "ledger_adoption_parent")
    db.execute("INSERT INTO exports(export_id,input_id,kind,source_key,message) VALUES(?,?,?,?,?)",
               (export, payload["input_id"], payload["kind"], payload["source_key"], canonical(message).decode()))


def install_inventory(bundle, account, generation, manifest, fenced_epoch, bindings, adoptions):
    """Import under stopped custody using adapter-ledger scopes from the reviewed manifest."""
    from .ledger import Ledger

    proof = inventory(bundle, account, generation, manifest, fenced_epoch)
    policies = {row["scope"]["binding_id"]: row for row in proof["policies"]}
    require(policies.keys() == bindings.keys(), "ledger_inventory_binding_set")
    by_binding = {binding: [] for binding in bindings}
    for entry in proof["receipts"]:
        by_binding[entry["scope"]["binding_id"]].append(entry)
    handback = {"cut_generation": generation, "inventory_digest": bundle["digest"], "fenced_epoch": fenced_epoch}
    check = []
    for binding, target in bindings.items():
        scope, path = target["scope"], target["path"]
        row = policies[binding]
        require(scope["account_id"] == row["scope"]["account_id"]
                and scope["chat_id"] == row["scope"]["chat_id"]
                and target["binding_generation"] == row["binding_generation"],
                "ledger_inventory_policy_scope")
        receipts = by_binding[binding]
        require(all(entry_matches_ledger(entry, scope) for entry in receipts), "ledger_inventory_receipt_scope")
        ledger = Ledger(path, scope)
        installed = ledger.reversal_receipts
        previous = installed and installed["applications"].get(str(generation))
        if previous:
            require(previous == handback and all(entry in installed["receipts"] for entry in receipts),
                    "ledger_inventory_readback")
        check.append((ledger, receipts, bool(previous)))
    # Preview every target before persisting any. A retry in the stopped route
    # resumes imports after a crash between individual ledgers.
    for ledger, receipts, already_applied in check:
        if already_applied:
            continue
        with ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            admitted = {entry["source"]["key"]["export_id"] for entry in receipts}
            pending = {export for export, in db.execute(
                "SELECT export_id FROM exports WHERE outcome IS NULL OR outcome='uncertain'"
            )}
            require(pending <= admitted, "ledger_inventory_unaccounted_exports")
            reconcile(ledger, db, receipts, adoptions)
            db.rollback()
    for ledger, receipts, already_applied in check:
        if already_applied:
            continue
        with ledger.connect() as db:
            db.execute("BEGIN IMMEDIATE")
            reconcile(ledger, db, receipts, adoptions)
        persist_ledger(ledger.path, ledger.scope, handback, receipts)
    for ledger, _, _ in check:
        installed = load_ledger(ledger.path, ledger.scope)
        require(installed["applications"].get(str(generation)) == handback, "ledger_inventory_readback")
    return dict(handback, version=1, account_id=account, bindings=sorted(bindings))


def install_from_registry(registry, request):
    """Resolve the actual reader's ledger paths from its private binding files."""
    proof = inventory(request["bundle"], request["account_id"], request["cut_generation"],
                      request["manifest_digest"], request["fenced_epoch"])
    expected = request["bindings"]
    actual = {}
    for location, document in registry._documents():
        require(isinstance(document, dict), "ledger_binding_invalid")
        scope = document["scope"]
        if scope["account_id"] != request["account_id"]:
            continue
        physical = scope["chat_id"], scope["public_thread_id"]
        require(physical not in actual, "ledger_duplicate_binding")
        actual[physical] = (location, document)
    bindings = {}
    projections = {}
    for row in proof["policies"]:
        binding = row["scope"]["binding_id"]
        review = expected.get(binding)
        require(type(review) is dict and review["binding_generation"] == row["binding_generation"]
                and review["chat_id"] == row["scope"]["chat_id"], "ledger_binding_generation")
        physical = review["chat_id"], review["public_thread_id"]
        require(physical in actual, "ledger_binding_missing")
        location, doc = actual.pop(physical)
        bindings[binding] = {"scope": doc["scope"], "path": registry._ledger_path(doc),
                             "binding_generation": row["binding_generation"]}
        policy = row["policy"]
        settings = policy["settings"]
        verified = (policy["revision"] > 0 and settings["owner_only_verified"]
                    and settings["has_listed_participants"] == bool(doc["participants"])
                    and review["participant_digest"] == participant_digest(location, doc))
        # The installed reader uses its own immutable file scope. The host
        # applies this projection to the reviewed binding before starting it.
        projections[binding] = {"scope": physical, "location": location,
                                "owner_only_verified": verified, "revision": policy["revision"]}
    require(bindings.keys() == expected.keys(), "ledger_inventory_binding_set")
    readback = install_inventory(
        request["bundle"], request["account_id"], request["cut_generation"],
        request["manifest_digest"], request["fenced_epoch"], bindings, request["adoptions"],
    )
    for projection in projections.values():
        location = projection.pop("location")
        if location.startswith("static:"):
            require(not projection["owner_only_verified"], "ledger_static_policy_projection")
            continue
        write_policy(location, projection["owner_only_verified"])
    return dict(readback, policy_projections=projections)


def write_policy(location, verified):
    import os
    from pathlib import Path
    from tempfile import NamedTemporaryFile
    from .config import private_json

    path = Path(location)
    binding = private_json(path)
    if binding.get("owner_only_verified", False) == verified:
        return
    binding["owner_only_verified"] = verified
    with NamedTemporaryFile(dir=path.parent, prefix=".reversal-policy-", delete=False) as file:
        temporary = Path(file.name)
        try:
            file.write(canonical(binding) + b"\n")
            file.flush()
            os.fsync(file.fileno())
            os.replace(temporary, path)
            fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        finally:
            temporary.unlink(missing_ok=True)
    require(private_json(path).get("owner_only_verified") == verified, "ledger_policy_readback")


def participant_digest(location, document):
    from .config import private_json
    participants = document["participants"] if location.startswith("static:") else private_json(location).get("participants", [])
    return digest(participants)
