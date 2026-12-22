# orkestr-v2-ui

## Purpose

The web app: a Dioxus UI compiled to WebAssembly and served by Core. It is client presentation only; accepted input is not model completion.

## Entry points

- `src/main.rs` (binary `orkestr-v2-ui`)
- `scripts/bundle.sh` (WASM bundle; needs `V2_CARGO`, `CARGO_TARGET_DIR`, `UI_BUNDLE_DIR`, wasm-bindgen 0.2.129)
- `release_requirements.json`

## Depends on / used by

Depends on: `orkestr-v2-contracts`. Talks to `core/server` over HTTP. Rendered by the headless suites in `ci/` and `acceptance/browser/`.

## Invariants

- No business rules or persistent state in the client.
- The release bundle matches `release_requirements.json`.
- `ui` is a member of the Core workspace in `core/Cargo.toml` and uses its lock.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-ui` and `node --test ui/tests/*.test.mjs`
