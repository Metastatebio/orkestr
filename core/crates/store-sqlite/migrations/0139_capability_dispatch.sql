-- Broker receipts retain the original dispatch authority independently of
-- rotating chat grants, broker policy, and execution leases.
CREATE TABLE capability_dispatch_bindings (
    receipt_seq INTEGER PRIMARY KEY REFERENCES capability_audit(seq),
    owner_id TEXT NOT NULL REFERENCES owners(id),
    deployment_id TEXT NOT NULL,
    broker_id TEXT NOT NULL,
    broker_hash TEXT NOT NULL,
    chat_grant_hash TEXT NOT NULL,
    chat_grant_generation INTEGER NOT NULL,
    grant_event_seq INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    dispatch_fence TEXT NOT NULL,
    watcher_activation TEXT,
    snapshot_sha256 TEXT NOT NULL,
    schema_sha256 TEXT,
    request_sha256 TEXT NOT NULL,
    boot_id TEXT NOT NULL,
    settle_token_hash TEXT NOT NULL,
    recovery_token_hash TEXT NOT NULL,
    overdue_alerted_at_ms INTEGER,
    stop_evidence TEXT CHECK(stop_evidence IS NULL OR json_valid(stop_evidence))
);

-- Serialize a lost or cancelled start against settlement in either order.
CREATE TABLE capability_dispatch_no_receipt (
    invocation_id TEXT PRIMARY KEY NOT NULL,
    recovery_token_hash TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);

CREATE INDEX capability_dispatch_watcher ON capability_dispatch_bindings(run_id,watcher_activation)
    WHERE watcher_activation IS NOT NULL;
CREATE TABLE capability_watcher_read_tokens (
    receipt_seq INTEGER PRIMARY KEY REFERENCES capability_dispatch_bindings(receipt_seq),
    token_hash TEXT NOT NULL UNIQUE,
    domains TEXT NOT NULL CHECK(json_valid(domains)),
    revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0,1))
);
CREATE TRIGGER capability_watcher_read_revoke_chat AFTER UPDATE OF enabled ON capability_chat_grants
WHEN NEW.enabled=0 AND OLD.enabled=1
BEGIN
    UPDATE capability_watcher_read_tokens SET revoked=1 WHERE revoked=0 AND receipt_seq IN (
        SELECT seq FROM capability_audit WHERE capability_seq=NEW.capability_seq
          AND conversation_id=NEW.conversation_id AND outcome='running'
    );
END;
CREATE TRIGGER capability_watcher_read_revoke_version AFTER UPDATE OF lifecycle,current_install ON capability_versions
WHEN OLD.lifecycle='active' AND (NEW.lifecycle<>'active' OR NEW.current_install=0)
BEGIN
    UPDATE capability_watcher_read_tokens SET revoked=1 WHERE revoked=0 AND receipt_seq IN (
        SELECT seq FROM capability_audit WHERE capability_seq=NEW.seq AND outcome='running'
    );
END;
