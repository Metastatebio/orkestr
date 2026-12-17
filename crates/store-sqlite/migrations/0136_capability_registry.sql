CREATE TABLE capability_versions (
    seq INTEGER PRIMARY KEY,
    owner_id TEXT NOT NULL REFERENCES owners(id),
    capability_id TEXT NOT NULL,
    version TEXT NOT NULL,
    manifest TEXT NOT NULL,
    manifest_sha256 TEXT NOT NULL,
    proposing_conversation_id TEXT REFERENCES conversations(id),
    required_tier INTEGER NOT NULL CHECK(required_tier BETWEEN 0 AND 2),
    lifecycle TEXT NOT NULL CHECK(lifecycle IN ('proposed','reviewed','installed','active','disabled','retired')),
    review TEXT,
    package TEXT,
    current_install INTEGER NOT NULL DEFAULT 0 CHECK(current_install IN (0,1)),
    installed_at_ms INTEGER,
    rolled_back INTEGER NOT NULL DEFAULT 0 CHECK(rolled_back IN (0,1)),
    previous_install_seq INTEGER REFERENCES capability_versions(seq),
    health_observed_at_ms INTEGER,
    health_valid_until_ms INTEGER,
    health_ok INTEGER CHECK(health_ok IN (0,1)),
    health_failures INTEGER NOT NULL DEFAULT 0,
    retirement_reason TEXT CHECK(retirement_reason IN ('owner_nominated','persistent_failure')),
    finalizer TEXT,
    last_run_at_ms INTEGER,
    UNIQUE(owner_id, capability_id, version)
);
CREATE UNIQUE INDEX capability_current_install
    ON capability_versions(owner_id,capability_id) WHERE current_install=1;
CREATE INDEX capability_owner_directory ON capability_versions(owner_id,seq);

CREATE TABLE capability_chat_grants (
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    conversation_id TEXT NOT NULL REFERENCES conversations(id),
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
    PRIMARY KEY(capability_seq,conversation_id)
);
CREATE INDEX capability_grants_by_chat
    ON capability_chat_grants(conversation_id,capability_seq) WHERE enabled=1;

CREATE TABLE capability_audit (
    seq INTEGER PRIMARY KEY,
    capability_seq INTEGER NOT NULL REFERENCES capability_versions(seq),
    conversation_id TEXT REFERENCES conversations(id),
    event TEXT NOT NULL,
    operation TEXT,
    argument_sha256 TEXT,
    outcome TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    duration_ms INTEGER,
    invocation_id TEXT UNIQUE,
    deadline_at_ms INTEGER,
    invocation_package_sha256 TEXT,
    train_receipt TEXT
);
CREATE INDEX capability_audit_by_version ON capability_audit(capability_seq,seq);
CREATE INDEX capability_running_invocations
    ON capability_audit(deadline_at_ms,capability_seq) WHERE outcome='running';
CREATE INDEX capability_pending_by_version
    ON capability_audit(capability_seq) WHERE outcome='running';
