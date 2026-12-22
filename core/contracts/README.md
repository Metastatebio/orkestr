# orkestr-v2-contracts

## Purpose

Version 0 HTTP and capability contracts shared by Core, the web app and tools: request and response types, the capability manifest (`orkestr.yaml`) validator and the generated JSON Schemas. It has no storage or provider dependencies.

## Entry points

- `src/lib.rs` (types)
- `src/capability/` (manifest contract)
- `examples/capability_contract.rs` (validate a manifest)
- `examples/capability_session.rs`

## Depends on / used by

Depends on: `serde`, `uuid` only. Used by: every other crate, `core/server`, `apps/ui`; `capabilities/` manifests are validated against it.

## Invariants

- No storage, provider or privileged dependencies (enforced by `tests/check_boundaries.py`).
- Wire shapes stay compatible with the committed JSON Schemas; the generation test fails when they drift.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-contracts`
