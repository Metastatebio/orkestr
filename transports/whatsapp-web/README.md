# WhatsApp Web transport

## Purpose

Forward WhatsApp Web observations to Core and dispatch Core's supplied text and attachment bytes through the pinned browser library.

## Entry points

The package exports `openWhatsAppWeb` for the local service launcher. It connects to a configured Unix socket using mutual TLS, verifies the Core hostname and exact certificate fingerprint, and asks Core for a session epoch before opening Chrome. The launcher supplies the physical account and expected provider WID, the existing LocalAuth root and client ID, the Chrome executable, the I/O deadline, and the certificate material from outside the checkout. Core requires the corresponding leaf client certificate. Install and launch wiring belongs to the rollout work.

One connection carries one Core grant. The public handle's `signal` aborts when Core closes the socket, the browser disconnects or authentication fails. On termination, the supervisor awaits `handle.close()` to close the old grant and complete browser cleanup before opening a connection under Core's next epoch. The launcher must grant exclusive ownership of the physical account and its existing profile across Legacy and the leaf. The leaf uses Chromium's profile lock, keeps provider session takeover disabled and treats pairing as authentication failure. It checks the provider WID before reporting readiness and preserves the profile on logout.

## Depends on / used by

The runtime validates inbound commands using the generated [JSON Schema](../../crates/contracts/schema/whatsapp-transport-v1.json) and uses the generated [TypeScript bindings](../../tests/contracts/whatsapp/v1/bindings.mts). The local stream frames an unsigned big-endian 32-bit JSON length and 32-bit binary length, followed by UTF-8 JSON and the binary segment. The JSON ceiling is 256 KiB and the binary ceiling is 64 MiB per frame. Attachment bytes travel in their own scoped requests, outside the five v1 envelopes.

Core sends the v1 `send` envelope on that stream and receives the leaf's v1 reports. Leaf calls use `{"kind":"request","id":…, "method":…, "value":…}` and Core replies with `{"kind":"response","id":…, "ok":…, "value":…}`.

| Method | Input | Successful response value |
| --- | --- | --- |
| `grant_session` | Physical `account_id` | `account_id` and positive decimal `session_epoch` |
| `observe_inbound` | Session epoch, stable event ID, chat and sender facts, provider message ID, observation time, change and provider media class. Set `replay_only: true` to look up an existing reservation | `null` for no route, a reservation with the exact `scope`, stable decimal `sequence` and `media_limits`, or `{state: "backpressure", scope, retry_after_ms}` for a full binding. `media_limits` is `null` to decline media, or `{max_bytes, mime_types}` |
| `stage_attachment` | Scope, epoch, event ID, attachment metadata and a binary segment | Opaque content reference |
| `read_attachment` | Scope, epoch, attempt ID and attachment metadata | Exact opaque content reference, with bytes in the binary segment |

`provider_ack` is a raw local observation alongside the closed v1 envelopes. It includes the account, chat, current session epoch, provider message ID, observation time and library ACK integer. The leaf records the send request's binding, send and attempt IDs against the exact account, chat and provider message ID before reporting the result. A later provider ACK for that tuple includes those original Core IDs even under a new epoch, including when Core lost the whole send result. ACKs for unknown provider IDs carry only provider facts.

The launcher supplies the same existing private `ackCorrelationDirectory` across reconnects. It must be an absolute directory outside the checkout with owner-only permissions. Records hold transport IDs and the dispatch epoch. A provider result with `ACK_PENDING` (0) produces raw evidence and leaves acceptance unresolved. A positive ACK from the dispatch epoch also produces the v1 acceptance receipt. Across epochs, Core consumes the correlated raw ACK to reconcile the earlier attempt. Missing results and interruptions after dispatch have an unknown outcome. Errors use fixed failure codes.

While a provider send is unresolved, the leaf buffers positive ACKs for up to
256 provider message identities in memory. An ACK can still reach Core with
only provider facts at the dispatch deadline. If the result arrives later,
the leaf persists the exact join and forwards any buffered matching evidence
with the original observation time and Core IDs. This uses the original
provider call and remains subject to the live session fence.

## Invariants

Core assigns ingress sequences and decides which messages or media to admit. Every duplicate is forwarded with the same provider-derived event ID and the sequence Core assigns to that ID. A completion that exceeds the JSON frame ceiling produces a bounded `unsupported_message_class` failure with the same scope and event ID. A provider edit without a stable revision key produces a structured unsupported result. Global deletions carry the original provider message ID. Unresolvable quotes carry `state: unavailable`.

The leaf keeps the session open on backpressure and retries the oldest deferred
observation for that chat after the delay supplied by Core. Replay lookups and
other chats continue while it waits. The leaf preserves the observation and its
original timestamp across retries. Deferred observations live in the current
session. Recovery across sessions requires provider replay.

The leaf verifies attachment byte counts and SHA-256 digests and forwards the text or caption unchanged. Core supplies permitted MIME types and media limits. To preserve scoped Legacy ingress, its grants use the existing 10 MiB image and 16 MiB document limits and deny audio, video and voice notes. The leaf reports an attachment refusal separately from the original caption. It attempts each requested provider operation once. The browser library's read call marks an entire chat, so the leaf reports a scoped mark-read request as unsupported. Sticker egress requires byte conversion by the library and is also unsupported.

## How to test

Use Node 22.23.1 and OpenSSL. Run the following in `transports/whatsapp-web`. The tests use a mock WhatsApp library and short-lived synthetic TLS identities.

```sh
npm ci --no-audit
npm run check
npm run build
npm test
```
