-- Durable authority, attempts and transport observations for Core WhatsApp egress.
CREATE TABLE whatsapp_sender_accounts (
    account_id TEXT PRIMARY KEY NOT NULL REFERENCES whatsapp_transport_accounts(account_id),
    epoch INTEGER NOT NULL CHECK(epoch >= 0),
    owner_kind TEXT NOT NULL CHECK(owner_kind IN ('legacy','core','disabled')),
    peer_grant_id TEXT,
    state TEXT NOT NULL CHECK(state IN ('inactive','connecting','ready','disconnected','authentication_required')),
    last_session_sequence INTEGER NOT NULL DEFAULT 0 CHECK(last_session_sequence >= 0),
    CHECK(peer_grant_id IS NULL OR (owner_kind = 'core' AND epoch > 0)),
    CHECK(state NOT IN ('connecting','ready') OR peer_grant_id IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX whatsapp_sender_peer_grant ON whatsapp_sender_accounts(peer_grant_id)
    WHERE peer_grant_id IS NOT NULL;

CREATE TABLE whatsapp_egress_bindings (
    binding_id TEXT PRIMARY KEY NOT NULL REFERENCES whatsapp_ingress_bindings(binding_id),
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES whatsapp_sender_accounts(account_id),
    chat_id TEXT NOT NULL,
    chat_kind TEXT NOT NULL CHECK(chat_kind IN ('group','direct')),
    generation INTEGER NOT NULL CHECK(generation > 0),
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
    last_send_sequence INTEGER NOT NULL DEFAULT 0 CHECK(last_send_sequence >= 0),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id)
) STRICT;
CREATE UNIQUE INDEX whatsapp_egress_enabled_chat ON whatsapp_egress_bindings(account_id,chat_id)
    WHERE enabled = 1;

CREATE TABLE whatsapp_sends (
    send_id TEXT PRIMARY KEY NOT NULL,
    binding_id TEXT NOT NULL REFERENCES whatsapp_egress_bindings(binding_id),
    binding_generation INTEGER NOT NULL CHECK(binding_generation > 0),
    permission_revision INTEGER NOT NULL CHECK(permission_revision >= 0),
    automatic_reply_input_id TEXT NOT NULL REFERENCES automatic_reply_inputs(id),
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    account_id TEXT NOT NULL REFERENCES whatsapp_sender_accounts(account_id),
    chat_id TEXT NOT NULL,
    chat_kind TEXT NOT NULL CHECK(chat_kind IN ('group','direct')),
    source_effect_id TEXT NOT NULL,
    part_index INTEGER NOT NULL CHECK(part_index BETWEEN 0 AND 8),
    sequence INTEGER NOT NULL CHECK(sequence > 0),
    action_json TEXT NOT NULL CHECK(json_valid(action_json) AND length(CAST(action_json AS BLOB)) <= 262144),
    action_sha256 TEXT NOT NULL CHECK(length(action_sha256) = 64 AND action_sha256 NOT GLOB '*[^0-9a-f]*'),
    state TEXT NOT NULL CHECK(state IN ('queued','in_flight','retry_wait','accepted','delivered','read',
                                       'marked_read','refused','terminal_unknown')),
    evidence_conflict INTEGER NOT NULL DEFAULT 0 CHECK(evidence_conflict IN (0,1)),
    retry_at_ms INTEGER CHECK(retry_at_ms >= 0),
    created_ms INTEGER NOT NULL CHECK(created_ms >= 0),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= created_ms),
    CHECK((state = 'retry_wait') = (retry_at_ms IS NOT NULL)),
    CHECK(evidence_conflict = 0 OR state = 'terminal_unknown'),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id),
    UNIQUE(owner_id,conversation_id,source_effect_id,part_index),
    UNIQUE(automatic_reply_input_id,part_index),
    UNIQUE(binding_id,sequence),
    UNIQUE(send_id,account_id,chat_id)
) STRICT;
CREATE INDEX whatsapp_send_pending ON whatsapp_sends(binding_id,sequence)
    WHERE state IN ('queued','in_flight','retry_wait','terminal_unknown');
CREATE INDEX whatsapp_send_retry_due ON whatsapp_sends(retry_at_ms) WHERE state = 'retry_wait';

CREATE TABLE whatsapp_send_files (
    send_id TEXT PRIMARY KEY NOT NULL REFERENCES whatsapp_sends(send_id),
    source_reference_id TEXT NOT NULL REFERENCES attachment_objects(reference_id),
    content_ref TEXT NOT NULL UNIQUE,
    object_key TEXT NOT NULL,
    byte_length INTEGER NOT NULL CHECK(byte_length BETWEEN 1 AND 67108864),
    sha256 TEXT NOT NULL CHECK(length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*')
) STRICT;

CREATE TABLE whatsapp_send_attempts (
    attempt_id TEXT PRIMARY KEY NOT NULL,
    send_id TEXT NOT NULL,
    attempt_number INTEGER NOT NULL CHECK(attempt_number > 0),
    account_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    sender_epoch INTEGER NOT NULL CHECK(sender_epoch > 0),
    provider_message_id TEXT,
    state TEXT NOT NULL CHECK(state IN ('in_flight','unknown','not_attempted','confirmed_not_sent',
                                       'accepted','delivered','read','marked_read')),
    created_ms INTEGER NOT NULL CHECK(created_ms >= 0),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= created_ms),
    FOREIGN KEY(send_id,account_id,chat_id) REFERENCES whatsapp_sends(send_id,account_id,chat_id),
    UNIQUE(send_id,attempt_number),
    UNIQUE(attempt_id,account_id,chat_id),
    CHECK(state NOT IN ('accepted','delivered','read') OR provider_message_id IS NOT NULL),
    CHECK(state != 'marked_read' OR provider_message_id IS NULL)
) STRICT;
CREATE UNIQUE INDEX whatsapp_send_unresolved_attempt ON whatsapp_send_attempts(send_id)
    WHERE state IN ('in_flight','unknown');
CREATE INDEX whatsapp_send_in_flight_epoch ON whatsapp_send_attempts(account_id,sender_epoch,send_id)
    WHERE state = 'in_flight';
CREATE UNIQUE INDEX whatsapp_send_provider_id ON whatsapp_send_attempts(account_id,chat_id,provider_message_id)
    WHERE provider_message_id IS NOT NULL;

CREATE TABLE whatsapp_send_evidence (
    evidence_id TEXT PRIMARY KEY NOT NULL,
    account_id TEXT NOT NULL REFERENCES whatsapp_sender_accounts(account_id),
    chat_id TEXT NOT NULL,
    observed_epoch INTEGER NOT NULL CHECK(observed_epoch > 0),
    provider_message_id TEXT,
    attempt_id TEXT,
    kind TEXT NOT NULL CHECK(kind IN ('receipt','failure','provider_ack')),
    outcome TEXT NOT NULL CHECK(outcome IN ('accepted','delivered','read','marked_read','not_attempted',
                                           'confirmed_not_sent','unknown')),
    observation_json TEXT NOT NULL
        CHECK(json_valid(observation_json) AND length(CAST(observation_json AS BLOB)) <= 262144),
    observed_ms INTEGER NOT NULL CHECK(observed_ms >= 0),
    received_ms INTEGER NOT NULL CHECK(received_ms >= 0),
    FOREIGN KEY(attempt_id,account_id,chat_id) REFERENCES whatsapp_send_attempts(attempt_id,account_id,chat_id),
    CHECK(attempt_id IS NOT NULL OR (kind = 'provider_ack' AND provider_message_id IS NOT NULL))
) STRICT;
CREATE INDEX whatsapp_send_matched_evidence ON whatsapp_send_evidence(attempt_id,outcome);
CREATE INDEX whatsapp_send_unmatched_ack ON whatsapp_send_evidence(account_id,chat_id,provider_message_id)
    WHERE attempt_id IS NULL;
