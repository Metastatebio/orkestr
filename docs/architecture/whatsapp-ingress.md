# Core WhatsApp ingress

Core assigns a durable source sequence when an authenticated transport
observes a message. The account grant identifies the transport certificate
by the lowercase SHA-256 of its DER bytes. The session epoch fences an earlier
connection. An enabled binding fixes the account, chat, chat kind, Core
conversation and owner. Each raw sender must match an active, reviewed alias
for that binding. An alias identifies a participant and the participant's
role. Multiple aliases may represent the same participant. A missing author
cannot acquire a sequence. An edit or deletion needs the same verified owner
participant as the original input.

The inbound peer consumes requests defined in
[the Rust ingress contract](../../crates/contracts/src/whatsapp_transport/ingress.rs)
and the existing [V1 envelopes](whatsapp-contract.md). The [companion JSON Schema](../../crates/contracts/schema/whatsapp-ingress-v1.json) generates the ingress bindings. A listener that requires
client certificates can hand its authenticated TLS stream to
`serve_whatsapp_ingress_peer`. The peer uses the W3-02 frame format and handles
`grant_session`, `observe_inbound`, `stage_attachment` and inbound reports.
It also accepts `provider_ack` sideband frames for the granted account and
epoch. A frame may carry all three Core correlation IDs or omit them. The
ingress peer discards these observations without allocating an intake sequence
or writing a receipt. Outbound settlement belongs to the egress attempt join.
The optional `complete_inbound` request accepts the existing inbound envelope
and returns the durable receipt. An older leaf can recover the same receipt
through `observe_inbound` after losing a completion response. For pending
media, Core records a terminal refusal on an invalid attachment report or
after five distinct timeout or transport unavailable attempts. The source
event and the failure's `observed_at_ms` identify an attempt. A replay keeps
that timestamp when submitted under a new session epoch. Core records the
attempt with the held receipt so duplicates cannot spend the budget across
reconnects or restarts. The leaf can reobserve, stage and complete a pending
event using its original identity.

A group message without a route is followed by `match_sender`. It names the
sender and, once the leaf asked WhatsApp, the phone number behind the sender's
private ID. Core grants an unknown private ID to the participant whose active
alias in the same enabled binding is that number, with the same role and
label. It adds no participant and never restores a revoked sender. A Core
without this request answers `ok: false`, and the leaf offers the
message again in a later session.

At the binding's pending limit, a fresh observation receives `ok: true`
with `state: backpressure`, the affected scope and a positive
`retry_after_ms`. Core assigns a sequence when a later attempt can reserve
the input. The leaf keeps the original observation for that session and
retries the oldest deferred input for the chat after Core's delay.
During the wait, `replay_only: true` returns the existing route or `null`.
This lets a provider replay complete an earlier reservation and free capacity
while other bindings continue independently. A deferred observation lives
in the leaf until Core grants a reservation. Replaying it after a disconnect
requires the original provider event.

## Custody and settlement

- The binding and original provider message ID identify an initial message.
  The event ID identifies the immutable observation, including individual
  edits or deletes. The receipt belongs to one source sequence throughout
  reservation, hold, refusal or admission.
- Core holds completed input behind an earlier reservation, a paused hold or a
  full execution queue. It drains in sequence and commits the message, author,
  quote, attachment link, queue intent and source receipt together. Resuming
  held work calls `drain_whatsapp_ingress` with the binding owner. Core applies
  the ordinary execution-window and source-run fences. A full queue holds
  owner edits with their original body so Core can apply them after capacity
  becomes available.
- A message also waits while Core cannot read its chat's rules file; a command
  with nothing ahead of it is still answered. An unreadable file never stops the
  route or another chat. Every 30 seconds, first at the start, Core checks the
  files of all linked chats. It raises one action alert per outage in the
  owner's inbox and resolves it itself. If a message waits, it also says so in the
  chat, but only if every link of the conversation reaches the owner alone. When
  the file is readable the messages are taken in order; while the queue is full,
  the later checks try again. Timers, app messages and posts do not wait; they run
  without the rules. Before going back to a release that refuses the start for an
  unreadable rules file, make all files readable.
- The peer accepts control frames up to the leaf's 256 KiB frame limit. Core
  limits the stored change to 64 KiB and rendered text to 32 KiB. A completion
  beyond the frame limit requires a bounded inbound
  `unsupported_message_class` failure with the reserved scope and event ID.
  Core limits media to eight attachments and 16 MiB per event, staged media
  to 64 MiB per binding, and scoped images to 10 MiB. The allowlist covers scoped image,
  PDF and plain-text inputs. Staging applies Core's existing attachment
  encryption policy and hides the objects from attachment list/read/export
  until admission links them. A failed download cannot admit the caption by
  itself. Core validates the reserved source identity before recording a
  terminal refusal for an invalid completion. A terminal refusal lets FIFO
  intake advance and releases any staged attachment bytes. Completed or
  refused source rows clear their staged body.
- The first recorded quote is retained. Core resolves it only against a
  previously admitted message in the same binding or one Core sent there, and
  preserves unavailable quotes. The original source row retains its participant even if the display
  label or alias grant later changes.
  When Core has neither, for example for a message from before it sent to the
  chat itself, it shows the text the reply carries, as "an earlier message, as
  WhatsApp quotes it". Nothing vouches for that text, so the stored quote stays
  unavailable and no "yes", "stop" or undo can refer to it. A message that has
  to wait is stored without the text, so an older Core can read the row; the
  chat then sees an unavailable message. The leaf sends it only when the route
  says `quote_text: true`, so Core and leaf can be changed in either order.
- Ingress emits no mark-read command. The leaf asks for `chat_signals` and
  marks exactly the messages Core has admitted; see
  [WhatsApp read receipts](../whatsapp-read-receipts.md).
- Ledger recognizes a native owner task input from the admitted source row
  and exact Core destination. Legacy service credentials retain their
  existing authorization. Native footer-backed answer authority depends on
  the reviewed output delivery join.

## Commands and refusals

- A message without attachments or quote whose body is a chat command
  (`/help`, `/status`, `/model`, `/switch`, `/caps`, `/goal`, `/task`,
  `/tasks`, and `/lanes` in a chat granted `orkestr.coordinator-lanes`) is
  committed with its author and receipt, and its inbox row is retired with
  reason `whatsapp_command` in the same transaction. It gets no queue intent
  and no task intake. The capture is the adapter's intake rule
  (`egress/ingress.json` pins it); member access changes are refused first.
- `Store::whatsapp_ingress_commands` lists the captured commands in binding
  sequence. The in-process status, caps, goals and tasks entry points accept
  only a command the binding's verified owner sent.
- `Store::whatsapp_ingress_refusals` lists refused messages. The egress
  refusal answerer maps each Core refusal point to the adapter's intake code
  and queues the relay's refusal text.

## Rollout review

Release 0141, then 0142, then 0143 in separate steps. Migration 0142 provisions
empty tables. Its guarded rollback is available only before any new row is
written. The ingress peer serves each connection of the mutual-TLS leaf
listener. The [route switch](whatsapp-route-switch.md) enrolls every binding of
the account at once and binds the listener only while Core owns the account.
Without the route selector, Core startup binds and enrolls nothing.

Before enabling a route, review the following differences against its V1
policy and verify the corresponding data and transport support.

- W3-02 can report null group authors. Review the binding's phone and LID
  aliases. An input without matching evidence stays outside Core. The
  account mismatch identified by the compatibility census stays outside the
  cohort.
- Replaying a transient download failure requires the leaf to fetch the
  original provider message and resubmit it using the same event identity.
  W3-02 still needs that recovery driver. Self-originated callbacks also
  need the outbound correlation implemented with W3-04 so an echo cannot
  claim owner authority.
- Before enrollment, pair this handler with a leaf that honors binding
  backpressure and reports the bounded failure above when a completion
  exceeds its frame limit.
- Core records each event separately and uses the ordinary Core queue.
  Review the Legacy same-author three-second burst policy, hold/backlog
  capacity and expiry, participant refusal replies, coordinator attachment,
  chat-specific rules and command handling before enrollment. Native
  provider observation also lacks V1-only quote snapshots and agent-output
  quote evidence. Use the existing V1 route until the cohort decisions and
  output joins are reviewed.

Synthetic server and store fixtures exercise the framed peer, scope rejection,
canonical ordering, exact receipt replay, both group and direct chat, staged
and changed media retries, scoped quotes, mutations, hold/drain after restart,
and the disabled global read gate.
