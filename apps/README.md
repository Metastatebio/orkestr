# apps

## Purpose

The programs of Orkestr. Shared Rust libraries live in `crates/`.

## Entry points

- `server/` (binary `orkestr-v2-server`)
- `ui/` (binary `orkestr-v2-ui`, WebAssembly bundle)
- `provider-broker/` (Python, starts Codex and Claude in isolation)
- `whatsapp/` (Node, connects WhatsApp to Core)

## Depends on / used by

Depends on: `crates/*`. Used by: `packaging/`, `checks/`.

## Invariants

- Applications compose crates; business rules and storage stay in the crates and Core.
- Workspace membership is declared in the root `Cargo.toml`.

## How to test

`cargo test --locked -p orkestr-v2-server -p orkestr-v2-ui`; the other two name their tests in their README
