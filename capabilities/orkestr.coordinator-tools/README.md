# orkestr.coordinator-tools

Owner-API operator helper (status, stop, replies) for the coordinator.

Moved from the host repository row `ops/coordinator-tools` at `fa843c7cf0c7` (W1-06, ORK-921). Files under `src/` keep the host relative layout. Private routes, rule text, accounts and conversation ids are `@@NAME@@` placeholders that the host fills from its private overlay at install; `PROVENANCE.json` lists the source hash, payload hash and kept-on-host files per file.

Review tier T2 (ADR 0003). The manifest grants no chat: Core decides effective grants.
