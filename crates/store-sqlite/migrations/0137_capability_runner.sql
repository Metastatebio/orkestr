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
CREATE INDEX capability_events_by_owner ON capability_events(owner_id,seq);

CREATE TABLE capability_watch_timers (
    capability_seq INTEGER PRIMARY KEY REFERENCES capability_versions(seq),
    next_run_at_ms INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'idle' CHECK(state IN ('idle','running','retry')),
    run_id TEXT,
    scheduled_at_ms INTEGER,
    attempt INTEGER NOT NULL DEFAULT 0,
    deadline_at_ms INTEGER,
    retry_at_ms INTEGER,
    queued INTEGER NOT NULL DEFAULT 0 CHECK(queued IN (0,1)),
    skipped INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX capability_watch_timer_run ON capability_watch_timers(run_id) WHERE run_id IS NOT NULL;

CREATE TABLE capability_hook_cursors (
    capability_seq INTEGER PRIMARY KEY REFERENCES capability_versions(seq),
    last_seq INTEGER NOT NULL,
    lease_until_ms INTEGER
);

CREATE TABLE capability_hook_failures (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    event_seq INTEGER NOT NULL REFERENCES capability_events(seq),
    state TEXT NOT NULL CHECK(state IN ('retry','dead')),
    attempts INTEGER NOT NULL,
    retry_at_ms INTEGER,
    last_error TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY(capability_seq,event_seq)
);

CREATE TABLE capability_effects (
    effect_key TEXT PRIMARY KEY,
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    kind TEXT NOT NULL CHECK(kind IN ('watch','hook')),
    shadow INTEGER NOT NULL DEFAULT 1 CHECK(shadow IN (0,1)),
    at_ms INTEGER NOT NULL
);
CREATE INDEX capability_effects_by_version ON capability_effects(capability_seq);
