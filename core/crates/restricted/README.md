# orkestr-v2-restricted

## Purpose

Restricted threads for a self-hosted OpenAI-compatible model: the model emits structured action requests; the broker decides, audits and executes them.

## Entry points

- `src/lib.rs`
- `src/broker.rs`, `src/policy.rs`, `src/sandbox.rs`, `src/exec.rs`, `src/web.rs`

## Depends on / used by

Depends on: `orkestr-v2-contracts`, `orkestr-v2-store-sqlite`, `orkestr-v2-application`. Used by: `core/server`.

## Invariants

- The model never executes anything itself; every action goes through broker policy and is audited.
- Network and path checks fail closed.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-restricted`
