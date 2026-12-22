# orkestr-v2-application

## Purpose

Application storage port: the traits Core uses to admit and read work. Adapters own transactions; no provider is awaited on admission.

## Entry points

- `src/lib.rs`
- `src/runtime.rs`, `src/runtime/`

## Depends on / used by

Depends on: `orkestr-v2-contracts`, `async-trait`. Used by: `crates/store-sqlite`, `crates/orkestr-runtime`, `crates/restricted`, `apps/server`.

## Invariants

- Only contracts and `async-trait` as dependencies (enforced by `tests/check_boundaries.py`).
- Admission never waits on a provider.

## How to test

`cargo test --locked -p orkestr-v2-application`
