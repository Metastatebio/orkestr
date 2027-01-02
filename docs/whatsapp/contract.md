# Contract between Core and the WhatsApp service

A small TypeScript service, the leaf, talks to WhatsApp Web and holds the library
session. Core decides everything else: which chats are connected, who may write,
the queue, retries, delivery records and every text Orkestr writes.

## Version 1 wire contract

[`contracts::whatsapp_transport`](../../crates/contracts/src/chats/whatsapp_transport/)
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

[`whatsapp_transport::group`](../../crates/contracts/src/chats/whatsapp_transport/group.rs)
is a separate versioned contract next to the five envelopes, which it leaves
unchanged. Its [JSON Schema](../../crates/contracts/schema/whatsapp-group-v1.json)
generates `group-bindings.mts` and `group-bindings.py`, and the checks above
run them against `group-exchange.json`.

| Kind | Direction | Content |
| --- | --- | --- |
| `group_command` | Core → Leaf | Account, session epoch, command ID and one command: `create_group` with request ID, title, participants and admins, `group_metadata` with the chat ID, `set_group_subject` with chat ID and title, or `set_group_picture` with chat ID and a base64 SVG or PNG |
| `group_result` | Leaf → Core | The same account, epoch and command ID, observation time and one result: `created` with request ID, chat ID, source and members, `metadata` with chat ID, creator and members, `updated` with the chat ID, or `failed` with a failure code and dispatch state |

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
- `set_group_subject` and `set_group_picture` only set a value, so Core may
  repeat one. `provider_rejected` with `not_attempted` means that WhatsApp
  refused it or the account is not in the group, `unknown` that it may be set.
- A leaf closes the connection on a command it does not know. Install a leaf
  that knows a new command before the Core that sends it, and take it back only
  after that Core.
