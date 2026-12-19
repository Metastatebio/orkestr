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
    reviewed_selector_digest TEXT NOT NULL
        CHECK(length(reviewed_selector_digest) = 64 AND reviewed_selector_digest NOT GLOB '*[^0-9a-f]*'),
    FOREIGN KEY(conversation_id,owner_id) REFERENCES conversations(id,owner_id)
) STRICT;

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
