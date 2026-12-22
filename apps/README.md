# apps

## Purpose

The Rust web app (`ui`). Core and the shared crates live in `core/`.

## Entry points

- `ui/` (binary `orkestr-v2-ui`, WebAssembly bundle)

## Depends on / used by

Depends on: `core/contracts`. Used by: `packaging/`, `acceptance/`, `ci/`.

## Invariants

- Applications compose crates; business rules and storage stay in the crates and Core.
- `ui` is a member of the Core workspace in `core/Cargo.toml` and uses its lock.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-ui`
