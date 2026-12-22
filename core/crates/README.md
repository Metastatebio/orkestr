# crates

## Purpose

Shared Rust libraries of the workspace: contracts, domain, application ports, SQLite storage, runtime transport, restricted threads and mail reading.

## Entry points

- `contracts/` (types every other crate shares)
- `store-sqlite/` (authoritative storage and migrations)
- `orkestr-runtime/` (provider transport)

## Depends on / used by

Dependency direction: `contracts` and `orkestr-domain` at the bottom, then `application`, then `store-sqlite`, then `orkestr-runtime` and `restricted`. Used by: `apps/`.

## Invariants

- `orkestr-domain`, `contracts` and `application` keep minimal dependencies (enforced by `tests/check_boundaries.py`).
- Dependencies point downward only; no cycles.

## How to test

`cargo test --locked --workspace` and `python3 tests/check_boundaries.py`
