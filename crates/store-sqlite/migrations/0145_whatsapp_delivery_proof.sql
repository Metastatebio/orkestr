-- Binding presentation and reviewed audience.
CREATE TABLE whatsapp_egress_policies (
    binding_id TEXT PRIMARY KEY NOT NULL REFERENCES whatsapp_egress_bindings(binding_id),
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    binding_generation INTEGER NOT NULL CHECK(binding_generation > 0),
    revision INTEGER NOT NULL CHECK(revision > 0),
    owner_only_verified INTEGER NOT NULL DEFAULT 0 CHECK(owner_only_verified IN (0,1)),
    has_listed_participants INTEGER NOT NULL DEFAULT 0 CHECK(has_listed_participants IN (0,1)),
    progress_updates INTEGER NOT NULL DEFAULT 0 CHECK(progress_updates IN (0,1)),
    deep_heartbeat INTEGER NOT NULL DEFAULT 1 CHECK(deep_heartbeat IN (0,1)),
    work_notices INTEGER NOT NULL DEFAULT 0 CHECK(work_notices IN (0,1)),
    deep_updates INTEGER CHECK(deep_updates IN (0,1)),
    local_reply_mirror INTEGER NOT NULL DEFAULT 1 CHECK(local_reply_mirror IN (0,1)),
    connected_assistant_label TEXT CHECK(length(connected_assistant_label) BETWEEN 1 AND 40),
    goal_footer_default INTEGER NOT NULL DEFAULT 0 CHECK(goal_footer_default IN (0,1)),
    reply_prefix TEXT CHECK(length(CAST(reply_prefix AS BLOB)) <= 64),
    max_reply_chars INTEGER CHECK(max_reply_chars BETWEEN 1000 AND 60000),
    append_debug_footer INTEGER NOT NULL DEFAULT 1 CHECK(append_debug_footer IN (0,1)),
    footer_suppressed INTEGER NOT NULL DEFAULT 0 CHECK(footer_suppressed IN (0,1)),
    acknowledgement_json TEXT CHECK(acknowledgement_json IS NULL OR (json_valid(acknowledgement_json)
        AND length(CAST(acknowledgement_json AS BLOB)) <= 4096)),
    switched_sequence INTEGER NOT NULL DEFAULT 0 CHECK(switched_sequence >= 0),
    switched_ms INTEGER NOT NULL DEFAULT 0 CHECK(switched_ms >= 0),
    updated_ms INTEGER NOT NULL DEFAULT 0 CHECK(updated_ms >= switched_ms),
    reviewed_selector_digest TEXT NOT NULL
        CHECK(length(reviewed_selector_digest) = 64 AND reviewed_selector_digest NOT GLOB '*[^0-9a-f]*'),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id)
) STRICT;

-- Complete export plans and sealed reversal inventories.
CREATE TABLE whatsapp_export_cuts (
    account_id TEXT NOT NULL REFERENCES whatsapp_sender_accounts(account_id),
    cut_generation INTEGER NOT NULL CHECK(cut_generation > 0),
    manifest_digest TEXT NOT NULL CHECK(length(manifest_digest) = 64 AND manifest_digest NOT GLOB '*[^0-9a-f]*'),
    cohort_json TEXT NOT NULL CHECK(json_valid(cohort_json)),
    PRIMARY KEY(account_id,cut_generation)
) STRICT;

CREATE TABLE whatsapp_export_plans (
    plan_id TEXT PRIMARY KEY NOT NULL,
    account_id TEXT NOT NULL,
    binding_id TEXT NOT NULL REFERENCES whatsapp_egress_bindings(binding_id),
    cut_generation INTEGER NOT NULL,
    producer TEXT NOT NULL,
    export_id TEXT NOT NULL,
    binding_generation INTEGER NOT NULL CHECK(binding_generation > 0),
    policy_revision INTEGER NOT NULL CHECK(policy_revision >= 0),
    plan_json TEXT NOT NULL CHECK(json_valid(plan_json)),
    FOREIGN KEY(account_id,cut_generation) REFERENCES whatsapp_export_cuts(account_id,cut_generation),
    UNIQUE(account_id,binding_id,producer,export_id)
) STRICT;
CREATE INDEX whatsapp_export_plans_cut ON whatsapp_export_plans(account_id,cut_generation);

CREATE TABLE whatsapp_export_parts (
    plan_id TEXT NOT NULL REFERENCES whatsapp_export_plans(plan_id),
    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
    send_id TEXT NOT NULL UNIQUE,
    account_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    FOREIGN KEY(send_id,account_id,chat_id) REFERENCES whatsapp_sends(send_id,account_id,chat_id),
    PRIMARY KEY(plan_id,ordinal)
) STRICT;

CREATE TABLE whatsapp_reversal_inventories (
    account_id TEXT NOT NULL,
    cut_generation INTEGER NOT NULL,
    fenced_epoch INTEGER NOT NULL CHECK(fenced_epoch > 0),
    inventory_digest TEXT NOT NULL
        CHECK(length(inventory_digest) = 64 AND inventory_digest NOT GLOB '*[^0-9a-f]*'),
    inventory_json TEXT NOT NULL CHECK(json_valid(inventory_json)),
    PRIMARY KEY(account_id,cut_generation),
    FOREIGN KEY(account_id,cut_generation) REFERENCES whatsapp_export_cuts(account_id,cut_generation)
) STRICT;

-- Origin of an authenticated V1-local input, pinned with its message author.
CREATE TABLE message_local_origins (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES message_authors(message_id),
    binding_id TEXT REFERENCES whatsapp_egress_bindings(binding_id),
    label TEXT NOT NULL CHECK(length(label) BETWEEN 1 AND 64),
    source TEXT NOT NULL CHECK(length(source) BETWEEN 1 AND 64),
    sender_ref TEXT CHECK(length(sender_ref) BETWEEN 1 AND 256),
    request_spans TEXT CHECK(json_valid(request_spans) AND json_type(request_spans)='array'
        AND json_array_length(request_spans) BETWEEN 1 AND 2),
    group_mirror INTEGER NOT NULL CHECK(group_mirror IN (0,1)),
    connected_assistant_label TEXT CHECK(length(connected_assistant_label) BETWEEN 1 AND 40),
    CHECK(group_mirror=0 OR binding_id IS NOT NULL)
) STRICT;

-- Run-less Core dispatch and its immutable broker result.
CREATE TABLE capability_core_calls (
    call_id TEXT PRIMARY KEY NOT NULL,
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    operation TEXT NOT NULL CHECK(length(operation) BETWEEN 1 AND 64),
    source_kind TEXT NOT NULL CHECK(source_kind IN ('whatsapp_command','whatsapp_model_recovery')),
    source_message_id TEXT NOT NULL REFERENCES messages(id),
    argument_json TEXT NOT NULL CHECK(json_valid(argument_json)
        AND length(CAST(argument_json AS BLOB)) <= 65536),
    argument_sha256 TEXT NOT NULL
        CHECK(length(argument_sha256) = 64 AND argument_sha256 NOT GLOB '*[^0-9a-f]*'),
    deadline_at_ms INTEGER NOT NULL CHECK(deadline_at_ms > 0),
    state TEXT NOT NULL CHECK(state IN ('requested','claimed','settled','abandoned')),
    claim_token_hash TEXT CHECK(length(claim_token_hash) = 64 AND claim_token_hash NOT GLOB '*[^0-9a-f]*'),
    claimed_at_ms INTEGER CHECK(claimed_at_ms > 0 AND claimed_at_ms < deadline_at_ms),
    audit_seq INTEGER NOT NULL UNIQUE REFERENCES capability_audit(seq),
    CHECK((claim_token_hash IS NULL) = (claimed_at_ms IS NULL)),
    CHECK(state <> 'requested' OR claim_token_hash IS NULL),
    CHECK(state NOT IN ('claimed','settled') OR claim_token_hash IS NOT NULL),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id),
    UNIQUE(source_message_id,source_kind,capability_seq,operation,argument_sha256)
) STRICT;
CREATE INDEX capability_core_calls_pending ON capability_core_calls(deadline_at_ms, call_id)
    WHERE state IN ('requested','claimed');

CREATE TABLE capability_core_call_results (
    call_id TEXT PRIMARY KEY NOT NULL REFERENCES capability_core_calls(call_id),
    outcome TEXT NOT NULL CHECK(outcome IN ('succeeded','failed','timed_out','cancelled')),
    result_json TEXT CHECK(result_json IS NULL OR (json_valid(result_json)
        AND length(CAST(result_json AS BLOB)) <= 4194304)),
    result_sha256 TEXT
        CHECK(length(result_sha256) = 64 AND result_sha256 NOT GLOB '*[^0-9a-f]*'),
    settled_at_ms INTEGER NOT NULL CHECK(settled_at_ms > 0),
    CHECK((result_json IS NULL) = (result_sha256 IS NULL)),
    CHECK(outcome <> 'succeeded' OR result_json IS NOT NULL)
) STRICT;

-- Queue-age evidence at the native-attach and Core Stop boundaries.
CREATE TABLE native_attach_hold_intervals (
    hold_id TEXT PRIMARY KEY NOT NULL,
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    started_ms INTEGER NOT NULL CHECK(started_ms > 0),
    expires_ms INTEGER NOT NULL CHECK(expires_ms > started_ms),
    released_ms INTEGER CHECK(released_ms >= started_ms AND released_ms <= expires_ms),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id)
) STRICT;
CREATE INDEX native_attach_hold_intervals_scope
    ON native_attach_hold_intervals(owner_id,conversation_id,started_ms);

CREATE TABLE production_held_input_releases (
    event_id TEXT NOT NULL REFERENCES events(id),
    boundary_event_id TEXT NOT NULL REFERENCES production_stop_boundaries(event_id),
    released_ms INTEGER NOT NULL CHECK(released_ms > 0),
    PRIMARY KEY(event_id,boundary_event_id)
) STRICT;
