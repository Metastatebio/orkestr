-- Core-owned grants and source receipts. No grants are enrolled by migration.
CREATE TABLE whatsapp_transport_accounts (
    account_id TEXT PRIMARY KEY CHECK (length(account_id) BETWEEN 1 AND 256),
    peer_id TEXT NOT NULL CHECK (length(peer_id) BETWEEN 1 AND 256),
    session_epoch TEXT NOT NULL DEFAULT '0000000000000000000'
        CHECK (length(session_epoch) = 19 AND session_epoch NOT GLOB '*[^0-9]*'),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0,1)),
    session_active INTEGER NOT NULL DEFAULT 0 CHECK (session_active IN (0,1) AND session_active <= enabled)
) STRICT;

CREATE TABLE whatsapp_ingress_bindings (
    binding_id TEXT PRIMARY KEY CHECK (length(binding_id) BETWEEN 1 AND 256),
    account_id TEXT NOT NULL REFERENCES whatsapp_transport_accounts(account_id),
    chat_id TEXT NOT NULL CHECK (length(chat_id) BETWEEN 1 AND 256),
    chat_kind TEXT NOT NULL CHECK (chat_kind IN ('group','direct')),
    owner_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'paused' CHECK (state IN ('enabled','paused','revoked')),
    intake_held INTEGER NOT NULL DEFAULT 0 CHECK (intake_held IN (0,1)),
    grant_generation INTEGER NOT NULL DEFAULT 1 CHECK (grant_generation > 0),
    attachments_enabled INTEGER NOT NULL DEFAULT 0 CHECK (attachments_enabled IN (0,1)),
    read_receipts_enabled INTEGER NOT NULL DEFAULT 0 CHECK (read_receipts_enabled IN (0,1)),
    pending_limit INTEGER NOT NULL CHECK (pending_limit BETWEEN 1 AND 256),
    allocated_sequence TEXT NOT NULL DEFAULT '0000000000000000000'
        CHECK (length(allocated_sequence) = 19 AND allocated_sequence NOT GLOB '*[^0-9]*'),
    settled_through TEXT NOT NULL DEFAULT '0000000000000000000'
        CHECK (length(settled_through) = 19 AND settled_through NOT GLOB '*[^0-9]*'
               AND settled_through <= allocated_sequence),
    FOREIGN KEY (conversation_id,owner_id) REFERENCES conversations(id,owner_id),
    UNIQUE (account_id,chat_id)
) STRICT;

CREATE TABLE whatsapp_ingress_aliases (
    binding_id TEXT NOT NULL REFERENCES whatsapp_ingress_bindings(binding_id),
    sender_id TEXT NOT NULL CHECK (length(sender_id) BETWEEN 1 AND 256),
    participant_id TEXT NOT NULL CHECK (length(participant_id) BETWEEN 1 AND 256),
    role TEXT NOT NULL CHECK (role IN ('owner','member')),
    label TEXT NOT NULL CHECK (length(CAST(label AS BLOB)) BETWEEN 1 AND 256),
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
    PRIMARY KEY (binding_id,sender_id)
) STRICT;

CREATE TABLE whatsapp_ingress_events (
    binding_id TEXT NOT NULL REFERENCES whatsapp_ingress_bindings(binding_id),
    event_id TEXT NOT NULL CHECK (length(event_id) BETWEEN 1 AND 256),
    provider_message_id TEXT NOT NULL CHECK (length(provider_message_id) BETWEEN 1 AND 256),
    sequence TEXT NOT NULL CHECK (length(sequence) = 19 AND sequence NOT GLOB '*[^0-9]*'
                                   AND sequence > '0000000000000000000'),
    kind TEXT NOT NULL CHECK (kind IN ('message','edit','delete')),
    sender_id TEXT NOT NULL,
    participant_id TEXT NOT NULL,
    author_role TEXT NOT NULL CHECK (author_role IN ('owner','member')),
    author_label TEXT NOT NULL CHECK (length(CAST(author_label AS BLOB)) BETWEEN 1 AND 256),
    from_me INTEGER NOT NULL CHECK (from_me IN (0,1)),
    expects_media INTEGER NOT NULL CHECK (expects_media IN (0,1)),
    accepted_epoch TEXT NOT NULL CHECK (length(accepted_epoch) = 19 AND accepted_epoch NOT GLOB '*[^0-9]*'
                                         AND accepted_epoch > '0000000000000000000'),
    grant_generation INTEGER NOT NULL CHECK (grant_generation > 0),
    observed_at_ms TEXT NOT NULL CHECK (length(observed_at_ms) = 19 AND observed_at_ms NOT GLOB '*[^0-9]*'),
    state TEXT NOT NULL DEFAULT 'reserved' CHECK (state IN ('reserved','held','admitted','refused')),
    reason TEXT CHECK (length(reason) BETWEEN 1 AND 64),
    metadata_sha256 TEXT NOT NULL CHECK (length(metadata_sha256) = 64 AND metadata_sha256 NOT GLOB '*[^0-9a-f]*'),
    content_sha256 TEXT CHECK (length(content_sha256) = 64 AND content_sha256 NOT GLOB '*[^0-9a-f]*'),
    payload_json TEXT CHECK (length(CAST(payload_json AS BLOB)) BETWEEN 1 AND 65536 AND json_valid(payload_json)),
    receipt_json TEXT CHECK (length(CAST(receipt_json AS BLOB)) BETWEEN 1 AND 4096 AND json_valid(receipt_json)),
    message_id TEXT UNIQUE REFERENCES messages(id),
    accepted_event_id TEXT UNIQUE REFERENCES events(id),
    revision_id TEXT UNIQUE REFERENCES message_revisions(id),
    PRIMARY KEY (binding_id,event_id),
    UNIQUE (binding_id,sequence),
    FOREIGN KEY (binding_id,sender_id) REFERENCES whatsapp_ingress_aliases(binding_id,sender_id),
    CHECK (
        (state = 'admitted' AND reason IS NULL AND content_sha256 IS NOT NULL AND (
            (kind = 'message' AND message_id IS NOT NULL AND accepted_event_id IS NOT NULL AND revision_id IS NULL) OR
            (kind <> 'message' AND message_id IS NULL AND accepted_event_id IS NULL AND revision_id IS NOT NULL)
        )) OR
        (state <> 'admitted' AND message_id IS NULL AND accepted_event_id IS NULL AND revision_id IS NULL)
    ),
    CHECK ((state = 'reserved') = (receipt_json IS NULL)),
    CHECK ((state IN ('held','refused')) = (reason IS NOT NULL)),
    CHECK (payload_json IS NULL OR (state = 'held' AND content_sha256 IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX whatsapp_ingress_initial_message
    ON whatsapp_ingress_events(binding_id,provider_message_id) WHERE kind = 'message';

CREATE TABLE whatsapp_ingress_media (
    binding_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    attachment_id TEXT NOT NULL CHECK (length(attachment_id) BETWEEN 1 AND 256),
    content_ref TEXT NOT NULL CHECK (length(content_ref) BETWEEN 1 AND 256),
    filename TEXT NOT NULL CHECK (length(CAST(filename AS BLOB)) BETWEEN 1 AND 512),
    media_type TEXT NOT NULL CHECK (length(media_type) BETWEEN 1 AND 128),
    media_kind TEXT NOT NULL CHECK (media_kind IN ('document','image','audio','voice_note','video','sticker')),
    size_bytes INTEGER NOT NULL CHECK (size_bytes BETWEEN 0 AND 16777216),
    sha256 TEXT NOT NULL CHECK (length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    reference_id TEXT UNIQUE REFERENCES attachment_objects(reference_id),
    state TEXT NOT NULL CHECK (state IN ('staged','linked','discarded')),
    PRIMARY KEY (binding_id,event_id,attachment_id),
    FOREIGN KEY (binding_id,event_id) REFERENCES whatsapp_ingress_events(binding_id,event_id),
    UNIQUE (binding_id,event_id,content_ref),
    CHECK ((state = 'discarded') = (reference_id IS NULL))
) STRICT;

CREATE INDEX whatsapp_ingress_media_staged
    ON whatsapp_ingress_media(binding_id) WHERE state = 'staged';
