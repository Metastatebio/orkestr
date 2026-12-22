# orkestr-v2-store-sqlite

## Purpose

The authoritative SQLite adapter for Core state: conversations, posts, attachments, capability registry, change feed and more. FULL synchronous WAL commits precede receipts. It owns the schema migrations.

## Entry points

- `src/lib.rs` (`Store`)
- `migrations/` (forward) and `migrations-down/` (rollback sources)

| Source directory | Responsibility |
|---|---|
| `src/conversation/`, `src/message/` | Conversations, historical exports, sidebar, messages and attachments |
| `src/source/` | Durable source intake, receipts and continuations |
| `src/ledger/`, `src/tracker/` | Work ledger and tracker persistence |
| `src/runtime/`, `src/production_runtime/`, `src/runtime_support/` | Execution state, production authority, fixtures and rollback |
| `src/access/` | Owner and service credentials, restricted approvals and vault |
| `src/capability/` | Capability registry and memory |
| `src/notification/`, `src/whatsapp/` | Alerts, push subscriptions and WhatsApp conversation identity |
| `src/sqlite/`, `src/history_import/` | Database opening and diagnostics, change feeds and historical import |

`src/ledger/` and `src/production_runtime/` keep their files in topic folders, for
example `ledger/requests/`, `ledger/system_tests/` and `production_runtime/timers/`.
The folders group files only: each module keeps its path, set with `#[path]` in
`src/ledger/mod.rs` and `src/production_runtime.rs`.

`src/sqlite/delivery_evidence.rs` serves fixed read-only queries for the two
delivery watchers over their sealed external evidence mounts.

## Depends on / used by

Depends on: `orkestr-v2-contracts`, `orkestr-v2-domain`, `orkestr-v2-application`, `sqlx` (patched copy in `core/vendor/`). Used by: `core/crates/orkestr-runtime`, `core/crates/restricted`, `core/server`.

## Invariants

- Committed migrations are never edited; add a new one.
- A receipt is issued only after a durable commit.
- The MCP change journal keeps at most 10,000 changes per owner. A cursor behind the retained window requires a reset.
- MCP passive comments preserve V1’s 16,000 UTF-16 code-unit limit, including valid comments over 16,000 UTF-8 bytes. They carry a delegated author and a retry receipt independently of Core conversation posts.
- Only this crate opens the Core database (hygiene rule `sqlite-open`).

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-store-sqlite`
