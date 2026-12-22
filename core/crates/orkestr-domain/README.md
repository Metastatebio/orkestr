# orkestr-v2-domain

## Purpose

In-memory event-driven domain starter: records and validation for a replay-safe state machine. It persists nothing and performs no effects.

## Entry points

- `src/lib.rs`
- `src/record.rs`, `src/validation.rs`

## Depends on / used by

Depends on: `serde` only. Used by: `core/crates/store-sqlite`.

## Invariants

- No I/O, persistence or privileged dependencies (enforced by `tests/check_boundaries.py`).
- State transitions stay replay-safe.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-domain`
