# core

## Purpose

The Rust Core workspace: the Core server, the shared contracts, the storage, runtime and application crates, and the vendored SQLite driver patch.

## Entry points

- `Cargo.toml` and `Cargo.lock` (workspace root and locked dependency graph)
- `server/` (binary `orkestr-v2-server`)
- `contracts/` (wire types, capability manifest validator and generated JSON Schemas in `contracts/schema/`)
- `crates/` (domain, application, SQLite store and migrations, runtime, restricted threads, mail reader)
- `vendor/` (patched `sqlx-sqlite`, selected by `[patch.crates-io]`)

## Depends on / used by

Depends on: locked crates.io dependencies and `vendor/`. The web app in `apps/ui` is a workspace member through its `package.workspace` pointer. Used by: `packaging/`, `acceptance/`, `ci/`, `tests/`, `provider-broker/` and `compat/` (over HTTP and the built binary).

## Invariants

- `Cargo.lock` is the single lock for every member; builds use `--locked`.
- Store migrations in `crates/store-sqlite/migrations/` keep their file names and bytes.
- `rust-toolchain.toml` stays at the repository root, so the pinned toolchain applies inside and outside `core/`.

## How to test

`cargo test --locked --workspace --manifest-path core/Cargo.toml`, `cargo clippy --locked --workspace --all-targets --manifest-path core/Cargo.toml -- -D warnings` and `python3 tests/check_boundaries.py`
