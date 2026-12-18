# orkestr-v2-store-sqlite

## Purpose

The authoritative SQLite adapter for Core state: conversations, posts, attachments, capability registry, change feed and more. FULL synchronous WAL commits precede receipts. It owns the schema migrations.

## Entry points

- `src/lib.rs` (`Store`)
- `migrations/` (forward) and `migrations-down/` (rollback sources)

## Depends on / used by

Depends on: `orkestr-v2-contracts`, `orkestr-v2-domain`, `orkestr-v2-application`, `sqlx` (patched copy in `vendor/`). Used by: `crates/orkestr-runtime`, `crates/restricted`, `apps/server`.

## Invariants

- Committed migrations are never edited; add a new one.
- A receipt is issued only after a durable commit.
- Only this crate opens the Core database (hygiene rule `sqlite-open`).

## How to test

`cargo test --locked -p orkestr-v2-store-sqlite`
