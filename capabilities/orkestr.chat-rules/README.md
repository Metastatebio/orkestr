# orkestr.chat-rules

Generate and install per-chat rules files from the shared rules and section registry.

Moved from the host repository row `ops/chat-rules` at `fa843c7cf0c7` (W1-06, ORK-921). Files under `src/` keep the host relative layout. Private routes, rule text, accounts and conversation ids are `@@NAME@@` placeholders that the host fills from its private overlay at install; `PROVENANCE.json` lists the source hash, payload hash and kept-on-host files per file.

Review tier T1 (ADR 0003). The manifest grants no chat: Core decides effective grants.
