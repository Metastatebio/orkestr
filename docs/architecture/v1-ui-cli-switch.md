# Public app, V1 UI and V1 CLI: inventory and hard switch

Snapshot taken on 2026-12-19 UTC. The [route and operation inventory](v1-ui-cli-switch.tsv) has one row per live URL family, internal consumer and CLI operation. Each row gives its observed use, the V2 or static equivalent, and the probes that cover it. [The V1 service map](v1-service-map.md) lists the processes. This page covers the public app, the V1 UI's public routes and the `orkestr` CLI.

## Evidence

- **HTTP.** The orkestr.de and app.orkestr.de sites have no Caddy access log. Both V1 servers write a per-request performance log with the method, a redacted route template, status, auth kind and time. Paths, queries, addresses and bodies are not recorded. The log covers 15 days. Counts were aggregated per route template and auth kind. No user data was read.
- **CLI.** Usage comes from the CLI's own API routes in the V1 UI log, `sudo` command records since 2026-12-01 (aggregated per subcommand), and a scan of host units, wrappers, skills and chat rules for invocations.
- **Windows.** Public app: 2026-12-05 to 2026-12-19, 37,762 requests. V1 UI: 2026-12-04 to 2026-12-19, 4,686,665 requests, 99.4% machine-authenticated loopback clients.

## Findings

| Surface | Observed use | Decision |
| --- | --- | --- |
| Public app (`:19812`) | 0 authenticated requests. 29,514 anonymous `GET /api/health` probes, about one every 41 s. All other 8,248 requests were anonymous scanners: 8 succeeded and every app shell asset failed with 5xx. Invite, setup, thread, timer, Codex and waitlist routes had **0** requests. | Retire. orkestr.de becomes the static site, the site backend and an edge liveness answer for `/api/health`. |
| WhatsApp forward to the public app | The V1 UI forwards one group, one direct chat and security approvals to the public app. That endpoint received 0 requests. The public profile's last thread event was an internal watcher alert on 2026-12-03. | Remove the forward with the switch. Inbound WhatsApp belongs to the V2 adapter. |
| V1 UI pages | 32 authenticated requests, all for `favicon.ico`. No authenticated request reached the shell, thread pages or `/auth/login`. Pairing has been 404 on app, next and legacy since the V2 cutover. Two anonymous pairing hits came through the connect host. The ops aliases sit behind the ops sign-in gate, whose log (2026-12-12 to 2026-12-19) shows 5 challenges for the UI alias, none approved, and none for the other aliases. | Retire. The app.orkestr.de fallback and the connect hosts' V1 fallback stop forwarding to V1. Pairing returns 404 on every host. |
| Desk share proxy | 149 authenticated requests (user and share), last 2026-12-15. | Keep pinned to V1 for W4-04. |
| MCP with OAuth on the V1 UI | 10,586 requests, last 2026-12-19. It includes dynamic client registration, authorize, 319 token exchanges and 9,925 `POST /mcp`. It reaches V1 through the app.orkestr.de fallback. Without a V1 session, authorize redirects to the V1 sign-in (`/auth/login`, then `/auth/callback`). | **Stop gate.** This client auth flow is missing from the V1 service map and has no V2 equivalent. Keep it pinned to V1 together with its sign-in leg (`/auth/login`, `/auth/callback`, `/auth/backchannel-logout`), so new connections and re-consent keep working. Give it an owner (W4-06 or a new ticket) before the V1 UI unit can go. |
| Google connect | 0 requests in the window. | W4-03 switches it to Core first: Core answers starts and Core-state callbacks, and V1-state callbacks stay on V1 until W4-03 retires them. This switch runs after W4-03. On its connect host, it replaces only W4-03's final V1 catch-all with an explicit closure: Google connect, MCP and its sign-in leg, and 404 for everything else. |
| Machine API (V2 adapter, relay, mailbox, desks) | 4.66 M machine requests. They reach `:18912` directly, not through Caddy. That includes the compute node's reverse tunnel (its loopback 19013 to the V1 UI). | Out of scope. W3-09, W3-10, W4-02, W4-04 and W4-08 retire them. The tunnel leaves with the V1 UI unit. |
| `orkestr attach --conversation` | 19 `sudo` runs, plus 5 bare `attach`, last 2026-12-12 | Thin CLI: `orkestr attach`, through `tools/native_attach.py` to Core native-attach. |
| `orkestr whereiam` | 229 calls, last 2026-12-17. Two agent skills still name it. | Thin CLI: `orkestr whereiam --v2-url --conversation`, which uses the chat's desktop grant. |
| `orkestr api-session` | 7 bind and status calls. `message` had 0 calls. The coordinator wrappers still name it. | Thin CLI: `orkestr post --conversation`, through Core conversation posts. |
| `orkestr sanitizer check` | 1 call, 2026-12-08 | **Stop gate.** It has no Core equivalent. The thin CLI fails closed with exit 2 (`sanitizer_unavailable`). The owner decides whether to accept that or add a Core check before the switch. |
| `orkestr whatsapp bind-thread` / `create` | 11 calls, 2026-12-09 | Replaced by **New WhatsApp chat** in the web app (`POST /api/v2/whatsapp-chats`). |
| Every other V1 command, `orkestr-de`, `orkestr-deploy`, `orkestr-update`, `orkestr-reset-state` | 0 | Retire. The thin CLI exits 64 with `v1_cli_retired` and names the replacement. |

`orkestr-attach` attaches tmux sockets directly and does not depend on V1.

## Thin CLI and probes

- [`tools/orkestr_cli.py`](../../tools/orkestr_cli.py) is the replacement for the V1 `orkestr` entry point. Each switch maps to one V2 surface. `attach`, `desk`, `timer` and `ask` delegate to the grant-scoped tools. `whereiam` and `post` call Core directly. `orkestr routes` prints the full legacy command map.
- [`tools/v1_surface_probe.py`](../../tools/v1_surface_probe.py) runs the HTTP and CLI contract probes. HTTP probes send a Host header to a loopback edge without following redirects. With `--check-upstream`, they also check which stand-in upstream answered. CLI probes compare the exit code and the refusal code.
- [The CLI contract fixture](../../tools/tests/fixtures/v1_surface/cli_contract.json) holds rejected legacy commands (`legacy-*`) and the invocations that host wrappers, skills and helper comments still contain (`ref-*`). Each one must fail closed with a named replacement.
- The host repository holds the edge contract (the staged Caddy configuration and its HTTP probe manifest). It runs against a throwaway local Caddy with stand-in upstreams.

## Hard switch

The owner chose a hard switch with no shadow period. It runs as one coordinated change set during an approved train. Nothing switches outside that train.

1. **Gates.** Each stop gate needs an owner decision: the MCP OAuth owner and the sanitizer outcome. The W4-04 desk pin and the MCP pin with its sign-in leg stay on V1. The W4-03 Google connect switch must be applied first; the staged rewrite refuses a file without it. All HTTP and CLI probes must pass on the staged configuration. Every HTTP probe states the statuses it accepts.
2. **Edge.** Install the staged Caddy configuration in a single reload. orkestr.de stops using the public app, and its `/api/health` answers at the edge. app.orkestr.de, next.orkestr.de and the connect hosts keep only the explicit V1 pins, and everything else returns 404. The legacy host and the ops aliases return 410. Run the HTTP probes against the live edge.
3. **CLI.** Point `/usr/local/bin/orkestr` at the thin CLI in the pinned Product release. Rewrite the `ref-*` references in host wrappers and skills in the same change. Run the CLI probes.
4. **Units.** Stop and disable `orkestr-public`. Remove the forward drop-ins from the V1 UI unit at its next train restart. The V1 UI unit stays up for the pinned routes until W4-09.
5. **Rollback.** Restore the archived Caddyfile and wrapper, then re-enable `orkestr-public` from its retained release. Section "Selected bytes and recovery" in the service map covers that release. No database changes, so rollback restores files and units only.
6. **Deletion.** After 7 days with no requests to the retired routes and no rollback, archive and verify, then delete. That covers the public unit and its profile directory (encrypted backup first), the public routes in Caddy, the V1 CLI wrapper, `apps/cli` and `apps/web` in the legacy repository, and the retired host wrappers. Delete the V1 UI server once its pinned owners finish (W4-09).
