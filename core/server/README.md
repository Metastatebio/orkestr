# orkestr-v2-server (Core)

## Purpose

Core: the local HTTP API (machine Bearer and browser cookie authentication), owner login, routing and the owned persistent state. It composes the crates into the service binary.

## Entry points

- `src/main.rs` (binary `orkestr-v2-server`)
- `src/lib.rs` (`router_with_google_catalog`, `AppState`)
- `build.rs`

| Source directory | Responsibility |
|---|---|
| `src/http/` | Router assembly, authentication, credentials and static UI |
| `src/conversation/`, `src/message/` | Conversation resources, sidebar, history, messages and attachments |
| `src/runtime/`, `src/native/` | Run admission, steering, source receipts and native execution |
| `src/owned_execution/`, `src/window_runtime/` | Owned process and execution window lifecycle |
| `src/ledger/`, `src/task/` | Ledger routes, task center, thread asks and worker tasks |
| `src/desktop/`, `src/provider/` | Browser and desktop sessions, provider routing and quota |
| `src/capability/` | Capability reads, registration, catalogs, local file access and Google connect (start, callback, vault grant) |
| `src/timer/`, `src/tracker/` | Agent timers, scheduler lifecycle and mail tracker |
| `src/push/`, `src/whatsapp/` | Browser push and WhatsApp chat integration |
| `src/deploy/`, `src/status/`, `src/legacy/` | Startup, release control, live status and V1 links |

`src/owned_execution/` keeps its files in role folders (`runs/`, `setup/`, `fast_runs/`,
`claude_runs/`, `deep/`, `managed/`, `supervision/`, `windows/`, `workers/`). The
folders group files only: each module keeps its path under `owned_execution`, set
with `#[path]` in `src/owned_execution.rs`. In `src/window_runtime/`, a module's
child files live in the folder named after it.

## Depends on / used by

Depends on: `orkestr-runtime`, `orkestr-v2-store-sqlite`, `orkestr-v2-application`, `orkestr-v2-contracts`, `orkestr-v2-mail-reader`, `orkestr-v2-restricted`. Used by: `apps/ui` (HTTP only), `packaging/`, `provider-broker/`, `compat/`.

## Invariants

- Core is the single owner of persistent state and business rules; other components use its versioned API.
- Separate machine and browser authentication stay separate.
- Routes are registered with explicit authorization.

## How to test

`cargo test --locked --manifest-path core/Cargo.toml -p orkestr-v2-server`
