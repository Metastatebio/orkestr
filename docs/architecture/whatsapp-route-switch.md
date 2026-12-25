# Core WhatsApp route switch

One physical WhatsApp account serves every bound chat. Either Legacy (the
Python adapter and the V1 sender) or Core (the
[Web leaf](../../transports/whatsapp-web/README.md) behind the Core listener)
owns the account and all its bindings.

## Selector

`ORKESTR_V2_WHATSAPP_ROUTE` names a private JSON file that Core reads once at
startup. The selector is active only when this variable is set.

```json
{"format":"orkestr-whatsapp-route-v1","mode":"legacy",
 "manifest":"/abs/route-manifest.json",
 "listener":{"socket":"/abs/leaf.sock","certificate_chain":"/abs/core.pem",
   "private_key":"/abs/core.key","client_ca":"/abs/leaf-ca.pem"}}
```

The manifest lists every enabled binding of the account, with its chat, chat
kind, Core conversation, pending limit, attachment grant and reviewed sender
aliases. Each binding names exactly one owner participant. The manifest's
`peer_id` is the lowercase SHA-256 of the leaf client certificate's DER. The
manifest is private host data. The
[route switch Store module](../../crates/store-sqlite/src/whatsapp/switch.rs)
defines its schema.

- **Core startup.** Enroll the manifest in one transaction. Replays preserve
  matching rows. A differing row refuses enrollment unless it qualifies for
  leaf pin rotation. Enrollment disables the transport under a Legacy owner,
  including an already enabled row. Check configured chat rules are readable
  as Core. Retire the previous process's sender grant
  and bind the listener. Then move ownership to Core, enroll the manifest's
  egress policies in the same transaction (below) and drain held inputs.
- **Legacy startup.** Read the selector's mode and reverse every
  Core-owned account in one transaction, retiring previous sender grants first.
  This step runs before Core reads the manifest and works without listener
  configuration or certificates. Core then enrolls the manifest if readable.
  An enrollment alert after a successful reversal leaves Legacy in charge.

Core retries a Store unavailable error up to three times, with waits of 1, 2
and 4 seconds. It logs the switch and enrollment results on this line:

```text
whatsapp_route owner=… bindings=… created=… unchanged=… drained=… manifest=… listener=on|off cancelled_sends=… unsettled_ingress=…
```

The switch receipt counts cancelled sends and unsettled ingress at the time
ownership moved. `unsettled_ingress` counts reserved and held events before
any drain. A reversal without successful enrollment logs `manifest=none` and
zero enrollment counts. A refusal emits `ALERT whatsapp_route_refused
reason=<code>`. Codes include `config_invalid`, `manifest_invalid`,
`manifest_conflict`, `listener_failed`, `legacy_in_flight`,
`bindings_incomplete`, `peer_connected`, `attempts_in_flight`,
`concurrent_switch`, `disabled` and `store_unavailable`. A drain error emits
`ALERT whatsapp_route_drain_failed binding=<id8>` and the listener stays up.
A failure to list bindings emits the same alert with `binding=unknown`.

## Egress policies

A manifest binding can carry `egress_policy`: the reviewed audience bits and
presentation of its adapter binding and relay group, and the SHA-256 of the
reviewed adapter selector (`ManifestEgressPolicy` in the
[route switch Store module](../../crates/store-sqlite/src/whatsapp/switch/policies.rs)).
All of its fields are required; optional values are `null`. The field
contributes to the manifest digest only when present.

Core enrolls the policies in the transaction that gives it the account, never
under a Legacy owner. The switch point is the conversation's latest message
sequence and the current time; observers adopt nothing at or before it, so
nothing Legacy answered is answered again.

- A binding without a policy for its generation gets revision 1, or the next
  revision after an earlier generation's.
- A new Legacy-to-Core move with a stored policy enrolls the reviewed policy
  again under the next revision with a fresh switch point.
- A restart while Core owns the account keeps the stored policy. A policy
  enrollment wrote that differs from the manifest is kept and alerted as
  drift, never overwritten.
- **An owner's own edit wins.** An edit through the console
  (`update_whatsapp_egress_policy`) stores a different reviewed digest than
  enrollment, which is how Core tells them apart. A restart keeps the edit
  and counts it as `owner_edited`, not as drift. A re-cut keeps the owner's
  settings, advances only the switch point and the revision, and alerts
  `whatsapp_egress_policy_manifest_overridden` for a binding whose manifest
  policy differs. Core keeps no record of the manifest policy an edit
  replaced (that needs a column), so a manifest change under an owner edit is
  reported at the next re-cut and not at every restart. A changed manifest
  also changes the handover fence, which refuses the binding's carried sends.
- **The manifest must agree with itself.** Core cannot read the leaf's
  membership at the switch, so `validate` refuses a policy that contradicts
  its binding: `has_listed_participants=false` with a `member` alias or
  `label_owner`, and `owner_only_verified=true` for a direct chat (an
  owner-only attestation comes from a group membership check). The Host
  emitter must derive both bits from the same facts.
- **A refused policy refuses the move.** A policy the Store refuses rolls the
  whole move back with `whatsapp_route_refused reason=policy_conflict` (or
  `policy_invalid`), not `concurrent_switch`.

The line `whatsapp_egress policies created=… restarted=… kept=…
owner_edited=… drifted=… overridden=… missing=…` follows the route line. Each
missing, differing or overridden binding emits
`ALERT whatsapp_egress_policy_missing|drifted|manifest_overridden
binding=<id8>`. The egress runtime refuses to send for a manifest binding
without a policy.

## Fences and recovery

- **Legacy owner.** The transport is disabled and the Legacy automatic-reply
  reservation path is open.
- **Core owner.** The transport is enabled under a fresh epoch. Legacy
  automatic-reply reservations are fenced for the account.
- **Per input.** Each input keeps the path that reserved its reply first,
  including a Core input whose send is later cancelled.
- **Switch to Core.** The Store waits for any Legacy reservation that can
  still write bytes. Every enabled binding needs an owner alias and matching
  egress binding.
- **Switch to Legacy.** The Store requires the sender peer to retire and
  in-flight attempts to settle or become `terminal_unknown`. It marks
  `queued` and `retry_wait` sends `refused`, so a later cut leaves them
  cancelled. A send with a prior attempt gets `failure` evidence with
  outcome `not_attempted` and observation `{"reason":"route_reversed"}`.
  The switch receipt counts all cancellations, including sends without an
  attempt to link to evidence. Reserved and held ingress events stay in Core
  custody and replay under their original identities after the next cut.
- Concurrent switch attempts serialize on the Store writer. Exactly one
  performs a move. The others return `Unchanged` or `Conflict`.
- **Lost ACKs.** A `terminal_unknown` send holds later sends in the same
  binding for 60 seconds after its last update. A send the leaf took but
  nobody confirmed, for example one WhatsApp keeps as pending, becomes
  `terminal_unknown` after the same 60 seconds. A file holds for three minutes
  from the start of its attempt instead, also across a restart: WhatsApp Web
  may still be uploading it. A file that takes longer is overtaken by later
  replies on purpose; it must not stop the chat. The listener checks the
  deadline every five seconds, records the release, and posts one notice in
  the binding's conversation. The notice is not sent when the confirmation
  came first, and an unconfirmed notice makes no further one. The account's `RouteReport.unknown_released` counts
  these releases. The unresolved send stays
  `terminal_unknown` and is ineligible for dispatch. A late provider ACK
  with the durable binding, send and attempt correlation can still settle it
  under a later authenticated epoch, including a replay from the leaf at
  readiness. A different provider ID for the same attempt is contradictory
  evidence.

## Conversation rules

The reviewed manifest copies each adapter binding's optional
`instructions_path`, exactly as configured. New Core chats use their
provisioned `<rules_dir>/chat-<conversation>.md` from `ORKESTR_V2_WHATSAPP_CHATS_CONFIG`.
The file stays private on the host. A path change for a manifest binding takes
an updated manifest and Core restart. Editing the referenced file takes effect
on the next intake or Core-native launch.

The pinned adapter (`eaeec07cd3e8`) prepends one versioned prompt line and a
blank line at first submission. The line directs the agent to read the file
unless it already read that version in the current session. Core writes the
same line into the admitted WhatsApp message. A replay uses the same durable
input, and Fast and Deep see the same version. Core-native launches read the
configured rules without depending on an earlier WhatsApp message. The
version is the first 12 hex digits of SHA-256 over the raw bytes, with the
adapter's stat-tuple rule above 16 MiB. The existing Fast inline path still
checks the version and its input budget. A file unavailable after startup
leaves the intake without a line and emits `whatsapp_chat_rules_unavailable`.


## Listener and certificates

The listener accepts TLS 1.3 over a Unix socket with mode 0660. It requires a
client certificate from the configured client CA and a private key readable
only by its owner. A stale socket is replaced, and any other file at that
path refuses the bind. At most four leaf connections are served at once. Each
connection runs the [ingress peer](whatsapp-ingress.md) under the client
certificate's fingerprint. The listener serves ingress. Core egress is
separately gated, as described in the [egress guide](whatsapp-egress.md).

Core writes to the leaf over the same connection. Once Core grants a session
epoch, the peer registers the connection's writer for the account in the
shared leaf links
([`leaf_link`](../../apps/server/src/whatsapp/leaf_link.rs)). Any Core
component can write a frame to the account's current session, and frames from
several writers never interleave. Group commands
([contract](whatsapp-contract.md#group-commands)) wait for the leaf's result
with the same command id. A connection that ends removes its link, and its
unanswered commands end without a result. "New WhatsApp chat" uses this path
for `create_group` and `group_metadata`. The egress runtime writes its `send`
envelopes through the same link's non-blocking outbox (see the
[egress guide](whatsapp-egress.md#egress-runtime)).

A chat created while Core owns the account enrolls its single binding with
the same rows and checks as a manifest (`Store::enroll_whatsapp_binding`).
Every enabled binding therefore stays routable, and the manifest replay at the
next start leaves the binding alone. The binding has no adapter route. A reversal parks the chat's WhatsApp
transport while preserving its conversation, binding and ingress evidence. The
host handback records parked chats before starting Legacy and seeds their leaf
recovery cursors on the next cut. See [policy and delivery proof](whatsapp-rollback-delivery.md)
for the remaining schema work.

CA certificates are valid for 10 years. Leaf client certificates and Core
server certificates are valid for 397 days. Rotate 30 days before expiry:

1. Issue replacement leaf and Core certificates and stage the corresponding
   keys, certificate chains and CA trust in their private locations.
2. In the reviewed manifest, set `peer_id` to the new leaf certificate's
   lowercase DER SHA-256 and `peer_rotation_from` to the currently enrolled
   leaf pin. A changed pin without its enrolled predecessor refuses enrollment.
3. Restart the Core pilot once with the staged files and rotation manifest.
   Enrollment replaces the pin, retires the sender grant and advances the
   transport epoch in one transaction. The leaf reconnects with its new
   certificate and receives a fresh session. The rotation manifest can be
   replayed after the replacement has been enrolled.

A reversal uses the Legacy selector without any working certificate. The
optional rotation field contributes to the manifest digest only when present.

## Rehearsal

The Store rehearsal uses a synthetic Store with 76 bindings. It covers atomic
enrollment, concurrent switches, ingress replay, the Legacy reservation
hold, certificate rotation, cancellation at reversal, and a lost ACK that
releases later replies before it settles. The listener rehearsal cuts to
Core, reverses and repeats the cut over mutual TLS. Text and a staged document
replay with identical receipts.

```sh
cargo test -p orkestr-v2-store-sqlite --lib whatsapp::switch
cargo test -p orkestr-v2-server --lib -- whatsapp::listener whatsapp::route
```

The listener tests use `openssl` to issue short-lived synthetic certificates.
