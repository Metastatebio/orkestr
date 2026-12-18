-- 0137 is reserved for the durable watcher and hook registry.
CREATE TABLE capability_read_tokens (
    receipt_seq INTEGER PRIMARY KEY REFERENCES capability_audit(seq),
    token_hash TEXT NOT NULL UNIQUE,
    agent_grant_generation INTEGER NOT NULL,
    run_id TEXT NOT NULL REFERENCES production_runs(id),
    dispatch_fence INTEGER NOT NULL,
    lease_generation INTEGER NOT NULL,
    domains TEXT NOT NULL CHECK(json_valid(domains)),
    revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0,1))
);
CREATE TABLE capability_read_audit (
    seq INTEGER PRIMARY KEY,
    receipt_seq INTEGER NOT NULL REFERENCES capability_audit(seq),
    route TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN ('allowed','denied','invalid','unavailable')),
    at_ms INTEGER NOT NULL
);
CREATE INDEX capability_read_audit_by_receipt ON capability_read_audit(receipt_seq,seq);

CREATE TRIGGER capability_read_revoke_chat AFTER UPDATE OF enabled ON capability_chat_grants
WHEN NEW.enabled=0 AND OLD.enabled=1
BEGIN
    UPDATE capability_read_tokens SET revoked=1 WHERE revoked=0 AND receipt_seq IN (
        SELECT seq FROM capability_audit WHERE capability_seq=NEW.capability_seq
          AND conversation_id=NEW.conversation_id AND outcome='running'
    );
END;
CREATE TRIGGER capability_read_revoke_version AFTER UPDATE OF lifecycle,current_install ON capability_versions
WHEN OLD.lifecycle='active' AND (NEW.lifecycle<>'active' OR NEW.current_install=0)
BEGIN
    UPDATE capability_read_tokens SET revoked=1 WHERE revoked=0 AND receipt_seq IN (
        SELECT seq FROM capability_audit WHERE capability_seq=NEW.seq AND outcome='running'
    );
END;
