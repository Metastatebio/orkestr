CREATE TABLE capability_events (
    seq INTEGER PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES owners(id),
    event_name TEXT NOT NULL,
    event_key TEXT NOT NULL,
    payload TEXT NOT NULL,
    payload_sha256 TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    UNIQUE(owner_id,event_name,event_key)
);
CREATE INDEX capability_events_by_owner ON capability_events(owner_id,event_name,seq);

CREATE TABLE capability_watch_timers (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    shadow INTEGER NOT NULL CHECK(shadow IN (0,1)),
    generation TEXT NOT NULL,
    next_run_at_ms INTEGER NOT NULL,
    run_id TEXT UNIQUE,
    scheduled_at_ms INTEGER,
    attempt INTEGER NOT NULL DEFAULT 0,
    deadline_at_ms INTEGER,
    retry_at_ms INTEGER,
    queued_at_ms INTEGER,
    PRIMARY KEY(capability_seq,shadow)
);

CREATE TABLE capability_hook_cursors (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    shadow INTEGER NOT NULL CHECK(shadow IN (0,1)),
    generation TEXT NOT NULL,
    last_seq INTEGER NOT NULL,
    event_seq INTEGER REFERENCES capability_events(seq),
    claim_id TEXT UNIQUE,
    lease_until_ms INTEGER,
    attempt INTEGER NOT NULL DEFAULT 0,
    retry_at_ms INTEGER,
    PRIMARY KEY(capability_seq,shadow)
);

CREATE TABLE capability_hook_failures (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    generation TEXT NOT NULL,
    event_seq INTEGER NOT NULL REFERENCES capability_events(seq),
    attempts INTEGER NOT NULL,
    failure_code TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY(capability_seq,generation,event_seq)
);

CREATE TABLE capability_effects (
    effect_key TEXT PRIMARY KEY,
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    shadow INTEGER NOT NULL CHECK(shadow IN (0,1)),
    target_id TEXT,
    prepared_at_ms INTEGER NOT NULL,
    committed_at_ms INTEGER,
    unconfirmed_at_ms INTEGER,
    CHECK(committed_at_ms IS NULL OR unconfirmed_at_ms IS NULL),
    CHECK((shadow=1 AND target_id IS NULL) OR (shadow=0 AND target_id IS NOT NULL))
);

CREATE INDEX capability_pending_effects_by_install ON capability_effects(capability_seq)
    WHERE shadow=0 AND committed_at_ms IS NULL AND unconfirmed_at_ms IS NULL;

CREATE TABLE capability_alert_routes (
    capability_seq INTEGER PRIMARY KEY REFERENCES capability_versions(seq),
    conversation_id TEXT
);

CREATE TABLE capability_shadow_alerts (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    name TEXT NOT NULL,
    event_id TEXT NOT NULL,
    severity TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY(capability_seq,name,event_id)
);

CREATE TABLE capability_thread_alerts (
    delivery_key TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES owners(id),
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    conversation_id TEXT NOT NULL,
    event_name TEXT NOT NULL,
    severity TEXT NOT NULL,
    text TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);
CREATE INDEX capability_thread_alerts_by_owner ON capability_thread_alerts(owner_id,at_ms);
