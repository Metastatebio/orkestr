# WhatsApp Web transport

## Purpose

Forward WhatsApp Web observations to Core and dispatch Core's supplied text and attachment bytes through the pinned browser library.

## Entry points

The service runs `node dist/transports/whatsapp-web/src/main.mjs` (`npm start`). It takes no arguments and reads the configuration path from `ORKESTR_WA_LEAF_CONFIG`. The package also exports `openWhatsAppWeb`, which opens one session. It connects to a configured Unix socket using mutual TLS, verifies the Core hostname and exact certificate fingerprint, and asks Core for a session epoch before opening Chrome. Core requires the corresponding leaf client certificate.

The configuration is a JSON file with `"format": "orkestr-whatsapp-leaf-v1"`. Every field is required, unknown fields are refused and paths must be absolute and normalized.

| Field | Use |
| --- | --- |
| `account_id`, `own_id` | Physical account and expected provider WID, `<digits>@c.us` |
| `timeout_ms` | I/O deadline from 1000 to 600000 |
| `core.socket`, `core.server_name` | Core's Unix socket and TLS server name |
| `core.server_certificate_sha256` | SHA-256 of Core's certificate as 64 hex digits or 32 colon-separated pairs, in either case. The launcher converts it to the uppercase colon form of `CoreIdentity.fingerprint256` |
| `core.ca_certificate`, `core.client_certificate`, `core.client_private_key` | PEM files. The key must be a regular file, not a link, owned by the service user, with no group or other permissions. The certificate must match the key |
| `profile.directory`, `profile.client_id`, `profile.chrome_executable` | Existing LocalAuth `dataPath`, client ID and Chrome executable |
| `ack_correlation_directory` | Owner-only directory for ACK correlations |
| `recovery.state_directory` | Owner-only directory for inbound cursors |
| `recovery.cut_cursor` | Handover cursor file, or `null` |
| `recovery.max_messages_per_chat` | Messages fetched per chat after each ready, from 1 to 500. Use 100 for the WhatsApp hard switch |

| Exit code | Meaning |
| --- | --- |
| 0 | Clean stop after SIGTERM or SIGINT |
| 78 | Invalid configuration, or authentication required: the LocalAuth session is missing, the provider asks for pairing, reports an authentication failure or logout, or presents another WID. The unit sets `RestartPreventExitStatus=78`, so the leaf never restarts into pairing |
| 75 | Any other failure, including a session that does not close within twice the deadline plus 10 seconds |

Logs are single lines on standard error, such as `whatsapp_leaf state=ready epoch=7`, `whatsapp_leaf state=reconnecting delay_ms=1000 reason=core_closed` and `ALERT whatsapp_leaf authentication_required`. They carry no message bodies, chat or phone identifiers, or key material.

One connection carries one Core grant. The public handle's `signal` aborts when Core closes the socket, the browser disconnects or authentication fails. The supervisor holds one session at a time. It awaits `handle.close()`, which closes the old grant, gives an in-flight provider send up to one deadline to return its message ID and then completes browser cleanup, before it opens a connection under Core's next epoch. It reconnects after 1, 2, 5 and 10 seconds and then every 30 seconds, and restarts that sequence after a session that stayed open for 5 minutes. The launcher must grant exclusive ownership of the physical account and its existing profile across Legacy and the leaf. The leaf uses Chromium's profile lock, keeps provider session takeover disabled and treats pairing as authentication failure. It checks the provider WID before reporting readiness and preserves the profile on logout.

## Depends on / used by

The runtime validates inbound commands using the generated [JSON Schema](../../crates/contracts/schema/whatsapp-transport-v1.json) and uses the generated [TypeScript bindings](../../tests/contracts/whatsapp/v1/bindings.mts). The local stream frames an unsigned big-endian 32-bit JSON length and 32-bit binary length, followed by UTF-8 JSON and the binary segment. The JSON ceiling is 256 KiB and the binary ceiling is 64 MiB per frame. Attachment bytes travel in their own scoped requests, outside the five v1 envelopes.

Core sends the v1 `send` envelope on that stream and receives the leaf's v1 reports. Leaf calls use `{"kind":"request","id":…, "method":…, "value":…}` and Core replies with `{"kind":"response","id":…, "ok":…, "value":…}`.

| Method | Input | Successful response value |
| --- | --- | --- |
| `grant_session` | Physical `account_id` | `account_id` and positive decimal `session_epoch` |
| `observe_inbound` | Session epoch, stable event ID, chat and sender facts, provider message ID, observation time, change and provider media class. Set `replay_only: true` to look up an existing reservation | `null` for no route, a reservation with the exact `scope`, stable decimal `sequence`, `media_limits` and the event's `receipt` once Core recorded one, or `{state: "backpressure", scope, retry_after_ms}` for a full binding. `media_limits` is `null` to decline media, or `{max_bytes, mime_types}` |
| `stage_attachment` | Scope, epoch, event ID, attachment metadata and a binary segment | Opaque content reference |
| `read_attachment` | Scope, epoch, attempt ID and attachment metadata | Exact opaque content reference, with bytes in the binary segment |

`provider_ack` is a raw local observation alongside the closed v1 envelopes. It includes the account, chat, current session epoch, provider message ID, observation time and library ACK integer. The leaf records the send request's binding, send and attempt IDs against the exact account, chat and provider message ID before reporting the result. A later provider ACK for that tuple includes those original Core IDs even under a new epoch, including when Core lost the whole send result. ACKs for unknown provider IDs carry only provider facts.

The launcher supplies the same existing private `ackCorrelationDirectory` across reconnects. It must be an absolute directory outside the checkout with owner-only permissions. Records hold transport IDs, the dispatch epoch and the provider identity. A provider result with `ACK_PENDING` (0) produces raw evidence and leaves acceptance unresolved. A positive ACK from the dispatch epoch also produces the v1 acceptance receipt. Across epochs, Core consumes the correlated raw ACK to reconcile the earlier attempt. Missing results and interruptions after dispatch have an unknown outcome. Errors use fixed failure codes.

An ACK lost with an earlier connection must not leave Core's attempt open. Each ready session therefore asks the browser for the current ACK of every stored correlation from an earlier epoch and reports it as `provider_ack` with the original Core IDs. A record is removed after two sessions reported it at server acceptance or higher, or after 7 days.

While a provider send is unresolved, the leaf buffers positive ACKs for up to
256 provider message identities in memory. An ACK can still reach Core with
only provider facts at the dispatch deadline. If the result arrives later,
the leaf persists the exact join and forwards any buffered matching evidence
with the original observation time and Core IDs. This uses the original
provider call and remains subject to the live session fence.

## Invariants

Core assigns ingress sequences and decides which messages or media to admit. Every duplicate is forwarded with the same provider-derived event ID and the sequence Core assigns to that ID. When Core's route carries a final receipt, the leaf skips the completion. A final receipt is admitted, revised or refused, or held with its completed payload. An event held for media is not final. A completion that exceeds the JSON frame ceiling produces a bounded `unsupported_message_class` failure with the same scope and event ID. A provider edit without a stable revision key produces a structured unsupported result. Global deletions carry the original provider message ID. Unresolvable quotes carry `state: unavailable`.

The leaf keeps the session open on backpressure and retries the oldest deferred
observation for that chat after the delay supplied by Core. Replay lookups and
other chats continue while it waits. The leaf preserves the observation and its
original timestamp across retries. Deferred observations live in the current
session. Recovery across sessions uses the provider replay below.

After each ready session, the leaf fetches up to `max_messages_per_chat` recent
messages for every tracked chat. It feeds the messages after the chat's cursor
through the live inbound path in provider timestamp order, so each keeps its
live event ID and Core deduplicates it. Self-sent messages are never replayed.
Live callbacks for a tracked chat wait until that chat's history has been
fetched and queued, so Core reserves history before newer live input.
The state directory holds `inbound-cursor.json` with format
`orkestr-whatsapp-recovery-v1`. For each chat it stores `after_ms` and the
`boundary_ids`, which are provider `id._serialized` values carrying exactly
that timestamp. It also records the cut `generation` it was seeded from. The
leaf writes it to a temporary file, syncs and renames it with mode 0600, and
flushes pending writes before it exits.

The cut cursor has format `orkestr-whatsapp-cut-cursor-v1`, the same `chats`
shape and a `generation`, the host's cut time in milliseconds. Messages at or
before `after_ms` belong to the previous transport unless they carry exactly
`after_ms` and are missing from `boundary_ids`. A cut cursor can also list up
to 200 `recent_ids`: the newest provider IDs the previous transport received.
The state keeps them, and adds `edits_checked_ms` once an edit has been
reported. Without stored state, the cut cursor seeds it. Over stored state, a cut with a higher generation replaces the
chats it lists, for example after a rollback and a second cut. A lower or equal
generation is ignored, and a cut without a generation is refused. A chat is
tracked from the cut cursor or from the first message for which Core returns a
binding scope.

The cursor advances across consecutive replayed and live messages with a final
Core result: no route or a final receipt. After each initial message's
completion, the leaf looks up its receipt with `replay_only: true`, so long
uptime keeps the cursor current. A reservation without a final receipt,
including an event held for media, is fed again after the next ready. Recovery
does not create history for chats without a cursor. It replays initial
messages that still carry their original text.

Edits and deletions made while the leaf was away are reported, not replayed.
Core cannot apply an edit or deletion to a message it never admitted, so the
leaf never sends them. In each fetched window it reports these changes:

- `edited`: a message at or before the cursor whose sender edit time,
  `latestEditSenderTimestampMs` in whatsapp-web.js, is newer than the cursor.
- `deleted`: a revoked message listed in `recent_ids`. The previous transport
  saw it, so the revoke came later. A revoke of an older message has no known
  time and is not reported.
- `edited_before_replay`: a new message whose original text was replaced
  before replay. The leaf records it in the report.

Each pass logs `whatsapp_leaf recovery_changes chats=<n> edited=<n> deleted=<n> edited_before_replay=<n>`.
The counts carry no identifiers. When a pass finds a change, the leaf writes
`gap-changes-<epoch>.json` (`orkestr-whatsapp-gap-changes-v1`) to the state
directory with mode 0600. For each chat, the file lists the provider message ID,
kind, sender flag, provider time and edit time for operator reconciliation.
A reported deletion leaves `recent_ids`. For messages already settled, later
passes report only edits newer than `edits_checked_ms`. The leaf tracks each
unsettled message's reported edit version separately from that watermark. An
earlier unconfirmed replay can hold the cursor while the leaf records a later
edit as reported. Edit times come from the sender's clock.

For the hard switch, set `max_messages_per_chat` to 100. This caps the first
pass after the cut. Over two months and 68 chats, the sender journal shows at
most 10 inbound messages per chat in 10 minutes, 11 in 15 minutes, 15 in 30
minutes and 19 in 60 minutes. The cut is expected to take 6 to 8 minutes, and
100 is five times the 60-minute peak. If a full window does not reach before the
cursor, the leaf stops replay for that chat, logs `ALERT whatsapp_leaf
recovery_window_exceeded` and keeps the cursor fixed even as live input arrives.
After the cut, that alert is a rollback trigger.

The leaf verifies attachment byte counts and SHA-256 digests and forwards the text or caption unchanged. Core supplies permitted MIME types and media limits. To preserve scoped Legacy ingress, its grants use the existing 10 MiB image and 16 MiB document limits and deny audio, video and voice notes. The leaf reports an attachment refusal separately from the original caption. It attempts each requested provider operation once. The browser library's read call marks an entire chat, so the leaf reports a scoped mark-read request as unsupported. Sticker egress requires byte conversion by the library and is also unsupported.

## How to test

Use Node 22.23.1 and OpenSSL. Run the following in `transports/whatsapp-web`. The tests use a mock WhatsApp library and short-lived synthetic TLS identities. The launcher tests run a synthetic Core over mutual TLS. They cover reconnects, ACK correlation and re-reports across epochs, inbound recovery with live ordering and cut generations, gap change reports, exit codes and configuration validation.

```sh
npm ci --no-audit
npm run check
npm run build
npm test
```
