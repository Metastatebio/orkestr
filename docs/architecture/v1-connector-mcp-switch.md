# V1 MCP surfaces: inventory, capability routes and hard switch

Snapshot taken on 2026-12-19 UTC for W4-06. Two V1 processes serve MCP. The
[operation inventory](v1-connector-mcp-switch.tsv) has one row per tool,
protocol method, OAuth endpoint, bearer class and non-tool route, with its
count, evidence and disposition. Counts only: no ids, arguments, content,
tokens or addresses were read into this page.

| Surface | Process | Clients | Observed use (window) |
| --- | --- | --- | --- |
| Thread bridge MCP with OAuth | V1 UI on `:18912`, reached as `app.orkestr.de/mcp` through the V1 fallback | One connected assistant does all tool calls. Three consented grants and three clients exist (one registered by DCR, two by Client ID Metadata Document). | 22,622 `POST /mcp` records, 2026-11-12 to 2026-12-19. 22,079 tool calls over 9 of 12 tools. |
| Connector MCP | `orkestr-connectors-mcp` on `:18914` (loopback), parent bridge `:18913` and the compute tunnel in front of it | V1 UI (operator bearer), 122 WhatsApp scoped bearers, 1 expired env bearer | No per-request log exists. The send ledger has 0 MCP sends since 2026-10-22. A 5 minute census saw 0 client connections to `:18914` or `:18913`. |

## Evidence

- **Thread bridge.** V1 writes one `mcp_request` event per `POST /mcp`
  with protocol era, method, tool name, outcome and duration, never arguments.
  The live `events.jsonl` and its two archives cover 2026-11-12 to 2026-12-19.
  OAuth endpoint counts come from the V1 request log already aggregated for
  W4-07 (2026-12-04 to 2026-12-19). Grant and token state was read for shape
  only: counts, scopes, permission shapes and expiry dates.
- **Connector MCP.** The gateway writes nothing per request and the unit's
  journal is empty for the 7 days journald keeps. Evidence comes from ledgers:
  `connector-outbox.sqlite` (an `mcp_send_text` row is written before every
  send attempt), the V1 OAuth state files and events (W4-03), the scoped
  bearer file and env drop-in (shape only), and a 600-sample read-only
  connection census of established TCP sessions to `:18912`, `:18913` and
  `:18914`, which kept only the client process name and port.
- **Schemas.** `threadBridgeToolDefinitions()` of Legacy tag
  `v1-live-server-20261217` was run in an empty scratch home. Its output is
  [the V1 schema snapshot](../../capabilities/connector.thread-bridge/fixtures/v1-tool-schemas.json);
  [v1-source.json](../../capabilities/connector.thread-bridge/v1-source.json)
  pins the source file digests. The running connector MCP is Legacy commit
  `86c8ecd9`; its contract files are byte-equal to tag
  `v1-live-connectors-20261217`.

## Dispositions

| Group | Count | Disposition |
| --- | --- | --- |
| Thread bridge tools `read_thread` 11,970, `get_thread_status` 3,103, `wait_for_reply` 2,610, `send_message` 1,728, `comment_on_thread` 1,609, `list_threads` 966, `get_provider_quotas` 43, `read_changes` 36, `list_incoming_whatsapp_messages` 14 | 22,079 | **Port** as operations of capability `connector.thread-bridge`, same names and input schemas. |
| Thread bridge file tools `send_file_to_thread`, `list_thread_files`, `get_thread_file` | 0 while listed since 2026-12-06 | **Port.** They are recent and backed by `connector.files`, which is already a capability. |
| MCP protocol: SDK era `initialize` (122) and `notifications/initialized` (72), stateless era `server/discover` (90), `tools/list` (161), `resources/*` (66, all method-not-found), unparsed or unauthenticated (5) | 516 | **Port** both protocol eras with the same answers. |
| MCP Events `events/list`, `events/subscribe`, `events/unsubscribe` | 3 / 12 / 12 | **Retire.** Every subscribe failed, no subscription is stored and nothing was delivered. |
| OAuth: token 319, AS metadata 120, resource metadata 109, browser page 108, authorize 2, register 1, revoke 0, connection revoke 0, sign-in leg 38 | 697 | **Port** to the Core-owned flow below. `GET /mcp/sse` (2) is not an MCP route on V1 either and retires. |
| Connector `orkestr_messaging.send_text` | 0 since 2026-10-22 | **Retire** (send ledger is complete). |
| Connector `orkestr_auth` Gmail connect and reconnect | 0 starts since 2026-11-26 | **Port** to Core Google connect (W4-03), which owns the same flow. |
| Connector tools without a ledger: `set_typing`, `orkestr_conversation.*`, `orkestr_routing.*`, `orkestr_runtime.*`, other `orkestr_auth` actions, resources | not provable | **Keep** until the bearer switch below. Each has a V2 owner: W3 adapter (typing, pairing, ingress), the host new-chat tool (create), Core bindings (routing), Core run lifecycle (runtime), Core Google connect (status). |
| Expired env bearer (scoped MCP drop-in) | 0 possible since 2026-10-18 | **Retire** the drop-in. |
| Connector non-tool routes: WhatsApp inbound, inbound media, replay, legacy REST, `/health` | — | **Keep.** WhatsApp transport, owned by W3-10. |
| Tenant API agent Google Workspace tools, all 17: Gmail search, read, read latest, modify, create draft, send draft, send message; Gmail notifications list, create, update, delete, run now; Calendar list, create, update, delete events; Drive get file | 0 (`api_agent_*` events) | **Retire.** The V1 API agent engine is switched off by its guard. |

No Gmail or Workspace operation was used through MCP in the window, so there
is no Gmail or Workspace tool to port. The only Google path that remains, the
connect flow, already has a Core equivalent with OpenBao-referenced grants.

## Capability routes

`capabilities/connector.thread-bridge` declares the 12 thread bridge tools as
host-tool operations with `grants.default: deny` and lifecycle `proposed`.
Each schema equals the V1 snapshot and uses only the gateway's schema
keywords. Every operation maps to exactly one V1 OAuth scope:
`threads:read` for the nine reads, `threads:comment` for
`comment_on_thread` and `threads:message` for `send_message` and
`send_file_to_thread`. Its health probe fails until Core serves the
operations, so a grant alone never makes the package callable.

`provider-broker/test_codex_service_managed_connector_mcp.py` installs the
package into the W1-04 gateway lab and proves for both providers:

- An ungranted chat lists nothing, `describe` refuses and every call refuses
  with `capability_not_found`. Core authorization and the runner are never
  reached.
- After a revoke, a revoke during Core authorization, a disable or a failed
  health, the same holds on the next request. No cache survives.
- Three authorized non-owner probes (`list_threads`, `read_thread`,
  `get_thread_status`) pass the grant, version, operation and schema checks
  and Core authorization, then reach the runner. The audit keeps the argument
  digest only.
- Fourteen invalid argument fixtures, and a chat named in the arguments,
  refuse before Core authorization.

The same test records two limits of the W1 runner. It refuses
`core:write:*` and has no mapping for the connector file store, so
`comment_on_thread`, `send_message` and the three file tools fail closed. It
caps a call at 25 s, and `wait_for_reply` waits up to 45 s. These operations,
and the external OAuth client, need the Core-owned route below. The runner
route remains the path for an in-chat agent that is granted the capability.

## Core-owned MCP OAuth flow

Core serves the same public contract at the same issuer and resource URL
(`https://app.orkestr.de` and `https://app.orkestr.de/mcp`), so existing
connections keep working after an edge route flip.

- **Endpoints.** `GET /.well-known/oauth-protected-resource` and
  `.../mcp`, `GET /.well-known/oauth-authorization-server`,
  `POST /mcp-oauth/register`, `GET /mcp-oauth/authorize`,
  `POST /mcp-oauth/token`, `POST /mcp-oauth/revoke`,
  `GET /api/v2/mcp-oauth/authorize`, `POST /api/v2/mcp-oauth/decide`,
  `GET /api/v2/mcp-oauth/connections`,
  `POST /api/v2/mcp-oauth/connections/{grant}/revoke`, and the pending
  `/mcp` endpoint (`POST` tools,
  `GET` setup page with connections and revoke, `DELETE` 405).
- **Rules carried over.** PKCE S256 only. Codes are single use for 5 minutes,
  access tokens last 1 hour, refresh tokens rotate on use and can be repeated by
  the same client for one minute, consent ids last 10 minutes and are bound to
  the owner session. Unlike V1, neither a grant nor its refresh token has an end
  date: a connection stays until it is revoked. The consent id
  and the owner session are stored only as SHA-256 hashes.
  DCR accepts 1 to 5 HTTPS redirect URIs on the allowed hosts (default
  `chatgpt.com`, `chat.openai.com`; loopback only when enabled). Client ID
  Metadata Documents are fetched without redirects from public addresses,
  cached 1 hour and must be public PKCE clients. Token endpoint auth is
  `none`, `client_secret_basic` or `client_secret_post`, negotiated as V1
  does. Authorization responses carry `iss`; a `resource` must equal the
  resource URL. Only SHA-256 hashes of codes, tokens and secrets are stored;
  at most 200 registered clients.
- **Identity.** The public authorize route serves a same-site continuation.
  The consent page and decision POST require Core's existing owner session.
  The consent page names the client and the requested access. Its form carries
  a single-use CSRF token bound to the owner session.
- **Principal and grant.** A bearer resolves to a delegated-agent principal:
  owner, agent id (client id, or `mcpdoc_` plus 24 hex of the SHA-256 of a
  metadata-document client id), grant id and scopes. As in V1, the grant must
  carry issuer `orkestr`, auth method `orkestr-oauth`, the principal's agent
  id and client id, be enabled and unexpired, and belong to an existing
  owner; anything else resolves to no principal. The grant holds `observe`,
  `reply` and `message` (V1 consent writes `all`), the consented WhatsApp
  read accounts and the expiry. Revoking removes every token and code of the
  grant, effective on the next request.
- **What `all` covers.** The grant owner's own conversations that are not
  hidden or archived in Core, including ones created in Core later (owner's
  decision of 2026-12-25; before, only those that came from a V1 thread).
  Canary and test conversations stay out by being hidden. So does the
  leftover of a chat whose WhatsApp group now belongs to another conversation.
  A named list covers only listed threads within that same set. The set is
  evaluated on every call, so hiding or archiving a conversation removes it at
  once.
- **Gate per call.** Resolve the token; re-read the grant and the capability
  row (lifecycle active, health healthy); validate arguments against the
  operation schema before any effect; check the operation's scope; resolve
  `thread_id` (the V1 thread id of a conversation that has one, else its
  conversation id; both are accepted) and check it against the grant; then run
  the Core handler. Writes keep
  V1's idempotency (`request_id`), the 30 per hour message budget, passive
  source labelling and no command parsing. Each request records operation,
  outcome class, era and duration, never arguments.
- **Storage: migration 0144, shipped alone as release R-I.** The reviewed
  down step requires eight empty tables:
  `mcp_oauth_clients` (client id, name, redirect URIs, auth method, secret
  hash, origin, created), `delegated_agent_grants` (id, owner, agent, client,
  name, issuer, auth method, observe, reply, message, files, WhatsApp read
  accounts, origin, created, expiry, revoked), `mcp_oauth_codes` (code hash,
  client, grant, redirect URI, code challenge, resource, scopes, expiry),
  `mcp_oauth_tokens` (token hash, kind, client, grant, resource, scopes,
  origin, expiry, family, status), `mcp_oauth_consents` (consent hash, owner,
  session hash, request, offered WhatsApp accounts, expiry),
  `mcp_bridge_journal` (owner, epoch, cursor, retention floor, import digest),
  `mcp_bridge_changes` (bounded invalidations, including deletion records and
  originating agents), and `mcp_bridge_comments` (passive delegated comments
  and retry receipts). Per-capability grants stay in the
  existing registry tables. The OAuth handlers ship in a later release on top
  of R-I.
- **Handlers Core lacks today.** Visible history of a conversation paged by
  message id with `actor.kind`; a change feed by cursor; a passive delegated
  comment with idempotency receipt; delegated input submission (no command
  parsing, no steer, WhatsApp delivery opt-out); input-scoped reply wait with
  SSE keep-alive; status from native execution; quota readings; incoming
  WhatsApp from the W3 ingress journal per consented account.
- **State handoff.** V1 stores SHA-256 token hashes with fixed prefixes, so
  Core imports the registered client, the live refresh and access token
  hashes and the enabled, unexpired `orkestr-oauth` grants of the owner. Each
  token keeps its exact scopes, stays bound to its grant and client, and
  expires no later than its grant; nothing is widened. The connected assistant
  keeps its connection. One grant expires 2026-12-31 and still does after the
  import.

## Hard switch and rollback

One switch, no shadow or observation window. Order:

0. **Release R-I.** Ship migration 0144 alone with its Host rollback pin.
   It adds empty tables only; no route, handler or behaviour changes. Its
   rollback is the reviewed down step, refused once any of the eight tables
   holds a row.
1. **Parity and rehearsal.** Core route merged on top of R-I. The
   gateway tests in this PR plus Core tests run the same probe fixtures
   (`capabilities/connector.thread-bridge/fixtures/probes.json`). An isolated
   rehearsal imports a synthetic copy of V1 OAuth state into a scratch Core and
   refreshes a synthetic token.
2. **Test chat check.** In the dedicated test chat, a synthetic
   non-owner client registers, consents, refreshes and runs the three
   authorized probes and one `send_message` with `deliver_to_whatsapp=false`.
   An ungranted and a revoked client discover and execute nothing.
3. **Switch everything in one release.** Import the V1 OAuth state, then
   flip the edge routes `/mcp`, `/mcp/*`, `/mcp-oauth/*`,
   `/.well-known/oauth-*` and the sign-in leg from `:18912` to Core on
   `app.orkestr.de` and on the W4-07 connect closure. In the same release
   retire the expired env bearer drop-in and move the 122 WhatsApp scoped
   bearer records out of the connector MCP's token file. The same release
   disables `ensureWhatsAppScopedTokens` (tenant routing and broker
   migration call it), otherwise it mints the bearers again. The operator
   bearer stays: only V1 UI typing uses it, and it leaves with the V1 UI
   unit.
4. **Verify with counters.** Old route: the count of V1 `mcp_request`
   events must stop growing. New route: Core's per-operation counters must show
   the connected assistant's refresh and tool calls. A tool error rate above
   V1's 1.0% (226 of 22,079 tool calls) or any refused imported token triggers
   rollback. In Core, the error rate is the share of
   `orkestr_mcp_tool_calls_total` with outcome `tool_error` among `ok` and
   `tool_error`. For the connector MCP, the switch release adds one value-free
   `connector_mcp_request` event per `/mcp` request (tool, action, bearer class,
   status) to the Legacy gateway. Any 401 from a removed bearer is a
   previously unseen user and triggers rollback of that step.
5. **Delete the old path** right after verification: the V1 MCP controller,
   OAuth module and MCP Events; the connector MCP tool registration (the
   WhatsApp ingress routes stay with W3-10).

**Rollback.** Reverse the edge route to `:18912` and restore the bearer
file, the drop-in and `ensureWhatsAppScopedTokens` from the copies kept by
step 3. The import does not change V1's OAuth state, so a token Core has not
rotated works on V1 again. A client whose refresh token Core rotated holds
only Core-issued tokens, which V1 does not know: that client must reconnect.
Before the route reversal, remove from V1's OAuth state every imported token
hash that Core no longer holds (rotated or revoked in Core), so a consumed
token never becomes valid again on V1. Rolling back R-I itself needs the eight
tables empty.

## Open gates

- Connector MCP tools without a ledger can only be proven unused by the
  switch-time counter in step 4.
- Thread ids: the connected assistant may hold V1 thread ids. Core must keep
  accepting them through the V1 link table after the switch.
