# fixtures

## Purpose

Synthetic JSON fixtures for contract, execution and migration tests. They contain no real accounts or data.

## Entry points

- `*.json` fixture files
- `migration-audit/` (V1 snapshot and registry samples)

## Depends on / used by

Depends on: nothing. Used by: `crates/contracts` tests, `acceptance/`, `migration/`.

## Invariants

- Synthetic only: no customer data, credentials or runtime state.

## How to test

TODO: no standalone command; exercised by `cargo test --locked -p orkestr-v2-contracts`
