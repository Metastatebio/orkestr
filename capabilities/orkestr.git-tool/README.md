# orkestr.git-tool

Scoped git and pull request helper with per-chat repository allowlist and secret scan.

Moved from the host repository row `ops/git-tool` at `8a1c9e3004b6` (W1-06, ORK-921). Files under `src/` keep the host relative layout. Private routes, rule text, accounts and conversation ids are `@@NAME@@` placeholders that the host fills from its private overlay at install; `PROVENANCE.json` lists the source hash, payload hash and kept-on-host files per file.

Review tier T1 (ADR 0003). The manifest grants no chat: Core decides effective grants.
