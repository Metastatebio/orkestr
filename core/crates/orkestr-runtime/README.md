# orkestr-runtime

## Purpose

Runtime protocols and capability-consuming process transport: Codex and Claude RPC, execution supervision, containment and the provider broker client. Fake providers produce synthetic output that is never acceptance evidence.

## Entry points

- `src/lib.rs`
- `src/supervisor.rs`, `src/execution/`, `src/codex_rpc/`, `src/claude_rpc/`, `src/broker/`

## Depends on / used by

Depends on: `orkestr-v2-store-sqlite`, `orkestr-v2-application`, `orkestr-v2-contracts`. Used by: `core/server`. Talks to `provider-broker/` over its protocol.

## Invariants

- Fake output is never counted as acceptance evidence.
- Worker sandbox and containment checks fail closed.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-runtime`
