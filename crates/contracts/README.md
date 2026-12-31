# orkestr-v2-contracts

## Purpose

Version 0 HTTP contracts shared by Core, the web app and tools: request and response types and the generated JSON Schemas. It has no storage or provider dependencies.

## Entry points

- `src/lib.rs` (types; the topic folders beside it only group the files)

## Depends on / used by

Depends on: `serde`, `uuid` only. Used by: every other crate, `apps/server`, `apps/ui`.

## Invariants

- No storage, provider or privileged dependencies (enforced by `checks/tests/check_boundaries.py`).
- Wire shapes stay compatible with the committed JSON Schemas; the generation test fails when they drift.

## How to test

`cargo test --locked -p orkestr-v2-contracts`
