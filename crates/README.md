# crates

## Purpose

Shared Rust libraries of the workspace: contracts, application ports, SQLite storage, runtime transport and mail reading.

## Entry points

- `contracts/` (types every other crate shares)
- `store-sqlite/` (authoritative storage and migrations)
- `orkestr-runtime/` (provider transport)

## Depends on / used by

Dependency direction: `contracts` at the bottom, then `application`, then `store-sqlite`, then `orkestr-runtime`. Used by: `apps/`.

## Invariants

- `contracts` and `application` keep minimal dependencies (enforced by `checks/tests/check_boundaries.py`).
- Dependencies point downward only; no cycles.

## How to test

`cargo test --locked --workspace` and `python3 checks/tests/check_boundaries.py`
