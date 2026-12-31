# orkestr-v2-ui

## Purpose

The web app: a Dioxus UI compiled to WebAssembly and served by Core. It is client presentation only; accepted input is not model completion.

## Entry points

- `src/main.rs` (binary `orkestr-v2-ui`)
- `src/lib.rs` (rules and data without a browser, tested as plain Rust)
- `scripts/bundle.sh` (WASM bundle; needs `V2_CARGO`, `CARGO_TARGET_DIR`, `UI_BUNDLE_DIR`, wasm-bindgen 0.2.129)
- `release_requirements.json`
- `assets/owner/` (the WhatsApp device-link page, embedded and served by Core)
- `assets/preview/` (the [file viewer](../../docs/use/file-viewer.md); `bundle.mjs` writes it into the UI bundle)

## Where things are

`tests/` has the same topic folders as `src/`. The folders only group files: the module names are in `src/main.rs` and `src/lib.rs`.

| Folder in `src/` | What is in it |
|---|---|
| `page/`, `style/` | Page frame, build notice, install and push hints; the style sheets |
| `client/` | Requests to Core, live updates, routes and the page memory |
| `chats/`, `messages/`, `composer/` | Chat list and settings, the message view, writing and sending |
| `runs/`, `results/` | Running work, steering and stopping; results and their acceptance |
| `tasks/`, `timers/` | Task center, ledger and Today; timers |
| `files/`, `sites/`, `desks/` | Attachments and workspace files, sites and apps, virtual desks |
| `host/`, `settings/` | Host overview and alerts; settings, providers, credentials and devices |

## Depends on / used by

Depends on: `orkestr-v2-contracts`. Talks to `apps/server` over HTTP. Rendered by the headless suites in `checks/ci/`.

## Invariants

- No business rules or persistent state in the client.
- The release bundle matches `release_requirements.json`.

## How to test

`cargo test --locked -p orkestr-v2-ui` and `node --test apps/ui/tests/*/*.test.mjs`
