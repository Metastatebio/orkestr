# WhatsApp transport contract and dependency census

[ADR 0001](0001-repositories-and-boundaries.md) keeps the running V1 server and
connectors in Legacy and host policy in the Host repository.
[ADR 0002](0002-language-policy.md) assigns WhatsApp Web I/O and library sessions
to a thin TypeScript leaf. Core owns binding grants, sender selection, input
admission, queue order, retry decisions, delivery records and all
Orkestr-authored text.

## Version 1 wire contract

[`contracts::whatsapp_transport`](../../crates/contracts/src/whatsapp_transport/)
defines the five envelope kinds. The [generated JSON Schema](../../crates/contracts/schema/whatsapp-transport-v1.json)
and [TypeScript and Python bindings](../../checks/tests/contracts/whatsapp/v1/) travel
with the same synthetic exchange. V1 is a closed contract. Unknown versions,
kinds and fields fail validation. An incompatible contract change gets a new
version and a parallel reader for consumers still on the previous version.

| Kind | Direction | Identity and content |
| --- | --- | --- |
| `inbound_event` | Leaf → Core | Binding scope, sender facts, explicitly scoped provider message ID, stable event ID, stream sequence, observation time, and message, edit, or deletion data |
| `send` | Core → Leaf | Binding scope, stable logical send ID, physical attempt ID, egress sequence, and one message or mark-read operation |
| `receipt` | Leaf → Core | Scope, send and attempt IDs, stable receipt ID and observed outcome. Provider acceptance, delivery and recipient read are separate observations. Mark-read reports its own outcome |
| `session` | Leaf → Core | Physical account, session epoch, within-epoch sequence and observed readiness, disconnect or authentication state |
| `failure` | Leaf → Core | Physical account and epoch, operation correlation, fixed failure code and, for send attempts, whether dispatch was never attempted, conclusively failed, or has an unknown outcome |

- The peer authenticates on the local service boundary. Scope is the Core
  binding ID plus the exact physical account, chat ID and chat kind. Core
  resolves the binding, validates the session epoch and authorizes the sender
  or operation. `sender_id` and `from_me` are provider observations. V1 logical
  account aliases are translated at the migration boundary. Keep aliases,
  provider IDs, V1 public IDs and Core message IDs in their own namespaces.
- `provider_message_id` identifies the message within account and chat.
  Edits and deletions refer to the same message and each has a different
  `event_id`. Reobservation of one event preserves its ID and assigned
  sequence. The bridge needs a stable source key for each mutation. If it has
  no such key, it must surface that gap before using the route in a cutover.
  Quote IDs refer to the same account and chat. An unresolved quote carries
  `state: unavailable` and can be displayed by Core without guessing an ID.
- Sequence numbers, epochs, Unix millisecond observations and byte counts
  are canonical decimal strings of up to 19 digits. Compare them numerically.
  Sequences start at 1 for each binding and direction. Ingress replay keeps the
  event's sequence across reconnects, and Core buffers or reconciles gaps before
  advancing the admitted stream. Send order comes from Core's binding stream.
  Session state sequences restart at 1 within each new epoch. Core assigns the
  account epoch when it grants a session and fences stale attempts. Observation
  timestamps carry evidence, with no ordering authority across streams.
- Repeating a send ID requires identical scope, action, text and attachment
  metadata. Core records the attempt ID before dispatch and answers a duplicate
  attempt from its recorded outcome before calling the leaf. A later attempt uses the same send ID
  only after Core has authoritative evidence of non-delivery. A browser
  timeout or disconnect after dispatch yields `unknown`. Reconcile receipts
  before any retry. A provider ID in an acceptance receipt proves provider
  acceptance. Terminal receipt state never regresses on an older observation.
- One send dispatch carries one provider operation. Core assigns a send ID
  and sequence to each part of a multipart reply. The leaf emits the exact
  supplied text, including whitespace, and reports a refused quote or file as a
  structured result. Core chooses fallback wording, audience and whether to
  issue another request. A mark-read request requires a scoped consumed-message
  proof and an enabled Core grant. Inbound observations alone cannot mark read.
- Attachments keep array order. Each item carries a stable attachment ID,
  opaque scoped content reference, display filename, MIME type, media kind,
  octet count and lowercase SHA-256 digest of the raw bytes. Binary transfer
  runs separately from the envelope over an authenticated scoped channel. A
  reference grants no access on its own. The receiver verifies scope, length
  and digest before accepting a file and handles the filename as display text.
  The boundary must retain the existing payload and per-media limits.
- A failure carries codes and IDs. Provider response bodies, stack traces,
  profile paths, credentials and text for end users stay outside the failure
  envelope. Validate that the outer account matches any nested scope and that
  request and receipt scopes and identities match before settling a send.

A group can carry text, a quote and staged image or document bytes on the
current scoped ingress path. That path skips video, audio, voice notes and
video notes, and applies its MIME policy to the remaining media. The sender
has separate supported outbound file variants. Types describe what the wire
can represent. A binding's grant and supported library operation determine
what it can deliver. Preserve declined classes, unsupported operations and
media refusals in parity fixtures. Scope old formatter notices and progress
behavior separately from provider-observed facts.

Regenerate the schema and bindings from the repository root.

```sh
ORKESTR_GENERATE_WHATSAPP_SCHEMA=1 cargo test --locked -p orkestr-v2-contracts --lib whatsapp_transport
python3 -I -S -B checks/tests/contracts/whatsapp/v1/generate_bindings.py
python3 -I -S -B checks/tests/contracts/whatsapp/v1/check_exchange.py
node checks/tests/contracts/whatsapp/v1/check_exchange.mts
```

## Group commands

[`whatsapp_transport::group`](../../crates/contracts/src/whatsapp_transport/group.rs)
is a separate versioned contract next to the five envelopes, which it leaves
unchanged. Its [JSON Schema](../../crates/contracts/schema/whatsapp-group-v1.json)
generates `group-bindings.mts` and `group-bindings.py`, and the checks above
run them against `group-exchange.json`.

| Kind | Direction | Content |
| --- | --- | --- |
| `group_command` | Core → Leaf | Account, session epoch, command ID and one command: `create_group` with request ID, title, participants and admins, or `group_metadata` with the chat ID |
| `group_result` | Leaf → Core | The same account, epoch and command ID, observation time and one result: `created` with request ID, chat ID, source and members, `metadata` with chat ID, creator and members, or `failed` with a failure code and dispatch state |

- The leaf answers every command with exactly one result. A command for
  another epoch is `failed` with `session_fence_mismatch` and `not_attempted`.
- `create_group` is idempotent per account and request ID. The leaf journals
  the attempt durably before it calls the provider and answers a repeat from
  that journal (`source: journal`). After an attempt whose result was lost, it
  first looks for a group with the exact title that the account itself created
  after the attempt time. Exactly one match is the request's group
  (`source: lookup`). Several matches, or no proof either way, give `failed`
  with dispatch `unknown`, and the leaf never creates a second group for that
  request.
- Core sends titles of 1 to 100 characters without control characters or
  surrounding whitespace, 1 to 16 unique participants, and admins that are
  participants. Members carry the provider's admin flag.

## Source and deployment evidence

The snapshot used Product integration `904095d9b`, Legacy `9ba33a202` and
Host main `1a8609789` on 2026-12-18 UTC. The integration HTTP module was
`apps/server/src/whatsapp_chats_http.rs` with its state and adapter client
beside it. [Product #46](https://github.com/Metastatebio/orkestr/pull/46)
moves it to `apps/server/src/whatsapp/whatsapp_chats_http.rs`. Its existing
routes list, create, provision and archive chats. The versioned leaf envelope
is a separate interface. The live V2 package and adapter both identify
`931e61498c90`. The train recorded a successful deployment with previous Core
source `22e6dd86308c`, and the corresponding Core release and adapter revision
were present. The approved/accepted signed lock files used by the ADR 0005
train path were absent. This deployment's rollback evidence comes from the
train receipt and retained releases.

| Binding or service cohort | Ingress → runtime | Physical sender and bridge | Rollback evidence |
| --- | --- | --- | --- |
| 61 enabled, statically scoped groups | WhatsApp Web scoped journal → primary group relay → V1 server's scoped forwarder → Python V2 adapter `server.py` / `worker.py` → Core | Primary group relay uses `scoped-native-group-reply.mjs` and the single fenced `orkestr-wa-worker@sender` account over its Unix socket. The V1 default mirror is off | Legacy connector and server tags `v1-live-connectors-20261217` / `v1-live-server-20261217`. Previous V2 release and adapter `22e6dd86308c` |
| 15 enabled, dynamically registered groups | Same modules. The relay checks V1 owner/delegation and joins active journal registrations to the exact chat and thread | Same sender and relay. The old bridge's mirrored registrations are secondary evidence for membership | Same paired artifacts, with active registration and route-fence state still under host custody |
| 31 paused and 5 revoked adapter bindings | Paused workers leave intake disabled. One paused binding remains enabled in V1's registry and present in the dynamic sender registry. Revoked adapter routes refuse intake/export | The configured sender and journal still need to be accounted for where those bindings overlap. They do not increase the count of enabled adapter routes | Same retained V2 adapter and state custody |
| Scoped direct route | Native worker's `directChats` dispatch has one route. Its V1 WhatsApp binding is disabled and it has no V2 adapter registration | Direct transport uses the same native worker. No send test was made | Connector tag and the private direct-route configuration |
| Older self-chat and coordinator/operator routes | Older account wrapper, direct self-chat adapter and scoped coordinator hooks. The old group relay service is inactive. The owner-group allowlist still overlaps the native worker's groups | `whatsapp-can-de-person` remains active in transport-only mode. Keep the distinct self-chat/coordinator scope in the census | Installed owner-group bridge release `3bee62dd7` and private router configuration. Protect this release separately from the native connector tag |
| Parent and compute bridge | Parent proxy and compute tunnel expose the parent-scoped allowlist. They are outside the 76 adapter delivery routes | `orkestr-parent-wa-bridge` and compute tunnel remain active | Server tag matches the present proxy file and its lock. The running proxy predates the current release and its original loaded tree is unverified. Keep that provenance gap open for retirement |
| Shared V1 connector MCP and file service | Incoming document journaling and download, mailbox and other connector functions remain usable outside the group relay | Connectors MCP uses the older incoming-documents release. It can reach the sender socket through Worker Client | Separate Legacy incoming-documents snapshot identified in its release README. Keep the shared MCP/file services and their independent rollback through W4 |

The read-only joins used the exact owner, public thread, WhatsApp chat and
remote adapter binding IDs from V1 thread summary and adapter configuration,
plus active static or journal membership and the route fence. The loaded
native worker reported one authenticated and send-ready account. The primary
relay uses the same socket, account and fence. Both started from the current
Legacy connector release. Eleven selected connector files and four selected
server files, including both dependency locks, matched Legacy by SHA-256.
The public and Postfix processes still require their own provenance checks
before V1 retirement.

Four static bindings need a logical-to-physical account
distinction in the contract mapping. A fifth static binding has a different
issue. Its V1 forwarding code chooses the inbound account ahead of the
responder account, while the adapter's pinned scope requires the responder's
account. That path would return `403 input_scope` even though both registries
report enabled and the outbound sender is uniquely identified. Resolve its
ingress scope with the coordinator before counting it toward parity or a
rollout cohort. Keep binding IDs and detailed per-binding evidence in the
private host census.

## Effective selectors and ported changes

| Surface | Effective at the snapshot |
| --- | --- |
| Native sender and group relay | Local bridge, strict single sender account and active delivery fence. Autostart on. Broad unread/recent recovery off. Dynamic enrollment, group creation, timer notifications, debug footers and progress forwarding configured |
| Python adapter | 76 enabled, 31 paused, 5 revoked, 0 refused. All 76 have attachment policy on. Progress updates on for 31. Work notices eligible for 29 through the enabled owner-only gate. Default deep updates on for 55 with no listed participants. Reply-file delivery and release-interruption tracking on. Model-switch tool configured |
| Single-agent runtime | `legacy_companions` absent in adapter and Core config, so delegated input uses the single-agent path. Core's separately configured Fast role and existing Fast lifecycle/qualification consumers remain part of the shared inventory. Per-binding `fast_reply_policy` is 74 owner-only, one disabled and one legacy. This policy does not enable companion mode |
| Read receipts | Per-binding default on. The host-wide receipt config is absent at its active path and the retained file has a disabled suffix. Effective WhatsApp mark-read is off. Reuse this case in parity coverage |
| Core automatic reply | Existing automatic-reply transport is an unregistered reserved dispatch surface. The 76 bindings use Legacy egress. No second WA session or deployment change was exercised |

The P2 decisions kept Host #453 (sender stall/work gate monitoring), #456
(tracked-check status), #458 (Core post versus sender reconciliation), #459
(coordinator model errors/pin handoff), and #460 (model catalog switch guards)
open for follow-up. Those open PRs provide no deployment evidence. P2 closed
#457 with group-icons release 6 retained and read receipts off. The current
connector release is the later Legacy snapshot and its icon modules are
present. The older Host icon provenance receipt matches two of its seven
recorded file hashes in both the current release and the retained release 6
directory. Use the matched Legacy tree for current connector rollback.

R4 ported old Product #848 to
[Product #10](https://github.com/Metastatebio/orkestr/pull/10) as a draft.
It covers seen retry and retention. The removed V1 journal-retention module,
scoped seen module and test stay in the Legacy ownership boundary.
[Product #6](https://github.com/Metastatebio/orkestr/pull/6) landed the
WhatsApp ledger decision path. The R4 ports for a continued input (#19),
window retry (#18) and answered questions (#15) still affect behavior parity
even though they use shared Core state. [Product #39](https://github.com/Metastatebio/orkestr/pull/39)
moved `/caps` responses into Core. Re-sample deployed configuration, running
release selectors and import reachability after the W1-10/W2-10 handoffs and
before the first W3 cutover. The file census below stays pinned to its
inspection commit.

## Compatibility ownership

On the census revision, `git ls-tree -r --name-only HEAD -- compat` yields
179 files. Classify them with the following exhaustive path rules. Static
Python imports, dynamic file loads, installed module invocations and
package/distribution pins all count as dependencies.

| Path rule | Class | Files |
| --- | --- | ---: |
| `packaging/tools/service-client/` outside `packaging/tools/service-client/runtime/`, including all `packaging/tools/service-client/tests/` | Shared retention | 13 |
| `packaging/tools/service-client/runtime/` files `__init__.py`, `instructions.py`, `internal_context.py`, `provision_service_credential.py`, `rust_client.py`, `service_peer.py`, `service_session_cache.py` | Shared retention | 7 |
| `packaging/tools/service-client/tests/` files `test_provision_service_credential.py`, `test_rust_client.py`, `test_service_session_cache.py` | Shared retention | 3 |
| Every other `packaging/tools/service-client/runtime/` implementation, document and test | WA retirement | 156 |

WA retirement means port exercised behavior and remove consumers before
removing the legacy path. It includes the adapter's server, binding registry,
ledger, intake/revisions, delivery/outbound text, read receipts, local-reply
mirror, work notices, Fast companion paths, and its installation and service
wiring. Shared retention keeps the functionality, tests and import pins until
their shared destination has qualified.

| Consumer | Class | Evidence or dependency |
| --- | --- | --- |
| `orkestr-v2-wa-adapter`, connector scoped relay, legacy V1-to-V2 runtime client, sender-scoped seen/picture clients, relay doctor, adapter stall watcher and group probe | WA retirement | Installed module entry points, scoped transport, remote watch, journaling and binding health |
| Host `deploy-wa-adapter.py`, `locked_packages.py`, release-prep adapter staging and source-layout qualification | WA retirement for adapter-specific paths | `v2/compat/v1_runtime` remains the installed namespace. Keep the package/train tooling for other components |
| Legacy `orkestr-wa-worker@sender` and `orkestr-primary-group-relay`, parent proxy/tunnel, dedicated self-chat and older WA group/coordinator transport | WA retirement after route-specific replacements | Each account or proxy needs its own review, runtime provenance, zero-traffic evidence and rollback. Shared coordinator logic and route authorization remain |
| `tools/orkestr-alerts-{push,drain,import-notify}` and operator-alert pins | Shared retention | Import alert clients or the service facade. Protected service imports also pin the runtime namespace and peer files |
| `migration/v2_client.py`, migration tests, desk grant/handoff, Root supervision/requalification, train initial consumers and timer handoff qualification | Shared retention | Use the service facade and trusted loopback peer, directly or through a pinned bootstrap |
| Host service-key renewal and release-control mint | Shared retention | Execute `provision_service_credential.py`, which imports `rust_client.py` and its peer transport |
| Chat-rules capability and Host chat-rules tool, peer-notes capability and Host rules rollouts, Rust house rules | Shared retention | Chat rules dynamically load `instructions.py`. Peer notes writes the `internal_context.py` format. Rules templates and validators share limits and semantics |
| Rust runtime capacity/continuation fixture and adapter Python test harness | Shared retention for the regression | The Rust fixture calls `test_policy_refusal.check_continuation_notice`, which imports `test_worker`. Port that regression before deleting the WA-retirement test files |
| Host coordinator note/resend and post/watch paths, train interruption records | Shared retention for the capability and producer | Adapter-specific retry, export and interruption readers retire after their Core replacements preserve those call paths |
| V1 public/UI, Postfix and Google review, desk login and ELSTER, shared connector MCP/doctor and downloads | Shared retention | Legacy server/connector consumers keep independent release custody. The desk tools directly import `vault-store.js` and `store.js` |

The file list and package namespace are independent of whether a feature is
currently enabled. Keep read-receipt, Fast, provider authentication and
continuation fixtures in the next import audit even where an operational gate
is currently off.
