CREATE TABLE mcp_oauth_clients (
    client_id TEXT NOT NULL PRIMARY KEY CHECK (length(client_id) BETWEEN 1 AND 100),
    client_name TEXT NOT NULL CHECK (length(client_name) BETWEEN 1 AND 80),
    redirect_uris TEXT NOT NULL CHECK (
        json_valid(redirect_uris) AND json_type(redirect_uris) = 'array'
        AND json_array_length(redirect_uris) BETWEEN 1 AND 5
    ),
    auth_method TEXT NOT NULL CHECK (auth_method IN ('none', 'client_secret_basic', 'client_secret_post')),
    secret_hash TEXT CHECK (
        secret_hash IS NULL OR (length(secret_hash) = 64 AND secret_hash NOT GLOB '*[^0-9a-f]*')
    ),
    origin TEXT NOT NULL CHECK (origin IN ('registered', 'v1_import')),
    created_at_ms INTEGER NOT NULL,
    CHECK ((auth_method = 'none') = (secret_hash IS NULL))
) STRICT;

CREATE TABLE delegated_agent_grants (
    grant_id TEXT NOT NULL PRIMARY KEY CHECK (length(grant_id) BETWEEN 1 AND 160),
    owner_id TEXT NOT NULL REFERENCES owners(id),
    agent_id TEXT NOT NULL CHECK (length(agent_id) BETWEEN 1 AND 100),
    client_id TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 2048),
    client_name TEXT NOT NULL CHECK (length(client_name) BETWEEN 1 AND 80),
    issuer TEXT NOT NULL CHECK (issuer = 'orkestr'),
    auth_method TEXT NOT NULL CHECK (auth_method = 'orkestr-oauth'),
    observe TEXT NOT NULL CHECK (observe = '"all"' OR (json_valid(observe) AND json_type(observe) = 'array')),
    reply TEXT NOT NULL CHECK (reply = '"all"' OR (json_valid(reply) AND json_type(reply) = 'array')),
    message TEXT NOT NULL CHECK (message = '"all"' OR (json_valid(message) AND json_type(message) = 'array')),
    whatsapp_read TEXT NOT NULL CHECK (json_valid(whatsapp_read) AND json_type(whatsapp_read) = 'array'),
    -- "all" permits every otherwise authorized thread, [] denies all.
    -- Nonempty lists are written as sorted, unique V1 thread ids.
    files TEXT NOT NULL DEFAULT '[]' CHECK (
        files = '"all"' OR (json_valid(files) AND json_type(files) = 'array')
    ),
    origin TEXT NOT NULL CHECK (origin IN ('consent', 'v1_import')),
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms > created_at_ms),
    revoked_at_ms INTEGER,
    UNIQUE (owner_id, agent_id)
) STRICT;

CREATE TABLE mcp_oauth_codes (
    code_hash TEXT NOT NULL PRIMARY KEY CHECK (length(code_hash) = 64 AND code_hash NOT GLOB '*[^0-9a-f]*'),
    client_id TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 2048),
    grant_id TEXT NOT NULL REFERENCES delegated_agent_grants(grant_id),
    redirect_uri TEXT NOT NULL CHECK (length(redirect_uri) BETWEEN 1 AND 2048),
    code_challenge TEXT NOT NULL CHECK (length(code_challenge) BETWEEN 43 AND 128),
    resource TEXT NOT NULL CHECK (length(resource) BETWEEN 1 AND 2048),
    scopes TEXT NOT NULL CHECK (json_valid(scopes) AND json_type(scopes) = 'array'),
    expires_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE mcp_oauth_tokens (
    token_hash TEXT NOT NULL PRIMARY KEY CHECK (length(token_hash) = 64 AND token_hash NOT GLOB '*[^0-9a-f]*'),
    kind TEXT NOT NULL CHECK (kind IN ('access', 'refresh')),
    client_id TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 2048),
    grant_id TEXT NOT NULL REFERENCES delegated_agent_grants(grant_id),
    resource TEXT NOT NULL CHECK (length(resource) BETWEEN 1 AND 2048),
    scopes TEXT NOT NULL CHECK (json_valid(scopes) AND json_type(scopes) = 'array'),
    origin TEXT NOT NULL CHECK (origin IN ('issued', 'v1_import')),
    expires_at_ms INTEGER NOT NULL,
    family_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'spent', 'revoked')),
    CHECK (status <> 'spent' OR kind = 'refresh')
) STRICT;

CREATE INDEX mcp_oauth_tokens_family ON mcp_oauth_tokens (family_id);
CREATE INDEX mcp_oauth_tokens_grant ON mcp_oauth_tokens (grant_id);

CREATE TABLE mcp_oauth_consents (
    consent_hash TEXT NOT NULL PRIMARY KEY CHECK (length(consent_hash) = 64 AND consent_hash NOT GLOB '*[^0-9a-f]*'),
    owner_id TEXT NOT NULL REFERENCES owners(id),
    session_hash TEXT NOT NULL CHECK (length(session_hash) = 64 AND session_hash NOT GLOB '*[^0-9a-f]*'),
    request TEXT NOT NULL CHECK (json_valid(request) AND length(CAST(request AS BLOB)) <= 8192),
    whatsapp_read TEXT NOT NULL CHECK (json_valid(whatsapp_read) AND json_type(whatsapp_read) = 'array'),
    expires_at_ms INTEGER NOT NULL
) STRICT;
