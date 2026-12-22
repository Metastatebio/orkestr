# vendor

## Purpose

Vendored third-party source. Today: `sqlx-sqlite` 0.8.6 with the `libsqlite3-sys` pin changed for a SQLite security fix.

## Entry points

- `sqlx-sqlite-0.8.6/` (selected by `[patch.crates-io]` in `core/Cargo.toml`)
- `sqlx-sqlite-0.8.6/UPSTREAM.md` (provenance)

## Depends on / used by

Depends on: nothing local. Used by: `core/crates/store-sqlite` through the workspace patch.

## Invariants

- Only the documented dependency pin differs from upstream; licenses stay.
- Remove when upstream releases the fix.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-store-sqlite`
