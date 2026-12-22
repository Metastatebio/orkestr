# crates

## Purpose

Shared Rust libraries of the Core workspace: domain, application ports, SQLite storage, runtime transport, restricted threads and mail reading. The shared contracts are in `core/contracts/`.

## Entry points

- `store-sqlite/` (authoritative storage and migrations)
- `orkestr-runtime/` (provider transport)

## Depends on / used by

Dependency direction: `core/contracts` and `orkestr-domain` at the bottom, then `application`, then `store-sqlite`, then `orkestr-runtime` and `restricted`. Used by: `core/server`.

## Invariants

- `orkestr-domain`, `contracts` and `application` keep minimal dependencies (enforced by `tests/check_boundaries.py`).
- Dependencies point downward only; no cycles.

## How to test

`cargo test --locked --workspace --manifest-path core/Cargo.toml` and `python3 tests/check_boundaries.py`
