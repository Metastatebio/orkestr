# orkestr-v2-server (Core)

## Purpose

Core: the local HTTP API (machine Bearer and browser cookie authentication), owner login, routing and the owned persistent state. It composes the crates into the service binary.

## Entry points

- `src/main.rs` (binary `orkestr-v2-server`)
- `src/lib.rs` (`router_with_google_catalog`, `AppState`)
- `build.rs`

## Depends on / used by

Depends on: `orkestr-runtime`, `orkestr-v2-store-sqlite`, `orkestr-v2-application`, `orkestr-v2-contracts`, `orkestr-v2-mail-reader`, `orkestr-v2-restricted`. Used by: `apps/ui` (HTTP only), `packaging/`, `provider-broker/`, `compat/`.

## Invariants

- Core is the single owner of persistent state and business rules; other components use its versioned API.
- Separate machine and browser authentication stay separate.
- Routes are registered with explicit authorization.

## How to test

`cargo test --locked -p orkestr-v2-server`
