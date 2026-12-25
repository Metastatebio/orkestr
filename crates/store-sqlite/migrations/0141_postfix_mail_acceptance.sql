CREATE TABLE postfix_mail_acceptance (
    dedupe_key TEXT NOT NULL PRIMARY KEY,
    delivery_key TEXT NOT NULL UNIQUE,
    queue_id TEXT NOT NULL,
    smtp_sender TEXT NOT NULL,
    recipient TEXT NOT NULL,
    original_recipient TEXT NOT NULL,
    route TEXT NOT NULL,
    mailbox_id TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    attachment_count INTEGER NOT NULL CHECK (attachment_count BETWEEN 0 AND 100),
    attachment_policy TEXT NOT NULL CHECK (
        (attachment_count = 0 AND attachment_policy = 'none') OR
        (attachment_count > 0 AND attachment_policy = 'quarantined')
    ),
    consumer TEXT NOT NULL CHECK (consumer IN ('legacy', 'rust')),
    state TEXT NOT NULL CHECK (state IN ('pending', 'accepted')),
    reader_message TEXT,
    CHECK (
        (reader_message IS NULL AND (state = 'pending' OR consumer = 'legacy')) OR
        (reader_message IS NOT NULL AND state = 'accepted' AND consumer = 'rust'
         AND length(CAST(reader_message AS BLOB)) BETWEEN 1 AND 65536 AND json_valid(reader_message))
    )
) STRICT;

CREATE INDEX postfix_mail_pending_route
    ON postfix_mail_acceptance (route) WHERE state = 'pending';
