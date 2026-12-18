# apps

## Purpose

Deployable Rust applications: Core (`server`) and the web app (`ui`). Shared libraries live in `crates/`.

## Entry points

- `server/` (binary `orkestr-v2-server`)
- `ui/` (binary `orkestr-v2-ui`, WebAssembly bundle)

## Depends on / used by

Depends on: `crates/*`. Used by: `packaging/`, `acceptance/`, `ci/`.

## Invariants

- Applications compose crates; business rules and storage stay in the crates and Core.
- Workspace membership is declared in the root `Cargo.toml`.

## How to test

`cargo test --locked -p orkestr-v2-server -p orkestr-v2-ui`
