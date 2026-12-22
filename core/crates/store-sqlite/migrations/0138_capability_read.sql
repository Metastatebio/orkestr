-- 0137 is reserved for the durable watcher and hook registry.
CREATE TABLE capability_read_tokens (
    receipt_seq INTEGER PRIMARY KEY REFERENCES capability_audit(seq),
    token_hash TEXT NOT NULL UNIQUE,
    agent_grant_generation INTEGER NOT NULL,
    run_id TEXT NOT NULL REFERENCES production_runs(id),
    dispatch_fence INTEGER NOT NULL,
    domains TEXT NOT NULL CHECK(json_valid(domains)),
    revoked INTEGER NOT NULL DEFAULT 0 CHECK(revoked IN (0,1))
);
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

-- Keysets and bounded lookups used by the read-only projection pool.
CREATE INDEX capability_read_directory ON conversation_directory(owner_id,row_sequence);
CREATE INDEX capability_read_bindings ON session_bindings(owner_id);
CREATE INDEX capability_read_runs_history ON production_runs(owner_id,conversation_id,scope_sequence);
CREATE INDEX capability_read_runs_success ON production_runs(owner_id,conversation_id,scope_sequence) WHERE state='succeeded';
CREATE INDEX capability_read_runs_streak ON production_runs(owner_id,conversation_id,scope_sequence) WHERE state IN ('failed','cancelled');
CREATE INDEX capability_read_runs_active ON production_runs(owner_id,conversation_id) WHERE role='deep' AND state IN ('starting','running');
CREATE INDEX capability_read_runs_message ON production_runs(message_id);
CREATE INDEX capability_read_runs_event ON production_runs(event_id);
CREATE INDEX capability_read_cuts ON events(owner_id) WHERE kind='cancellation_requested';
CREATE INDEX capability_read_sources ON source_admission_fences(source_run_id);
CREATE INDEX capability_read_queue ON execution_window_queue(owner_id,position);
CREATE INDEX capability_read_posts ON conversation_posts(owner_id,created_ms);
CREATE INDEX capability_read_posts_chat ON conversation_posts(owner_id,conversation_id,author,created_ms);
CREATE INDEX capability_read_timers ON dormant_timers(owner_id) WHERE state='enabled';
CREATE INDEX capability_read_timer_chat ON dormant_timers(owner_id,conversation_id) WHERE state='enabled';
CREATE INDEX capability_read_policy ON conversation_provider_policy_matches(owner_id,conversation_id);
CREATE INDEX capability_read_revision ON message_revisions(target_message_id,revision) WHERE part=0;
CREATE INDEX capability_read_inputs ON events(conversation_id,sequence) WHERE kind='message_accepted';
CREATE INDEX capability_read_retirements ON owner_input_retirements(owner_id,conversation_id);
CREATE INDEX capability_read_tool_delegation ON worker_tool_delegations(owner_id,conversation_id) WHERE state IN ('delegated','delivery_unknown');
CREATE INDEX capability_read_provider_delegation ON worker_provider_delegations(owner_id,conversation_id) WHERE state='delegated';
CREATE INDEX capability_read_unsafe_bindings ON session_bindings(owner_id,conversation_id)
    WHERE state IN ('starting','busy','blocked','lost');
CREATE INDEX capability_read_stop_boundaries ON production_stop_boundaries(owner_id,conversation_id,through_scope_sequence);
