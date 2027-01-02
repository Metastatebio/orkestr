# WhatsApp Web transport

## Purpose

Forward WhatsApp Web observations to Core and dispatch Core's supplied text and attachment bytes through the pinned browser library. On Core's request, create a WhatsApp group or read a group's members.

## Entry points

The service runs `node dist/transports/whatsapp-web/src/main.mjs` (`npm start`). It reads the configuration path from `ORKESTR_WA_LEAF_CONFIG`. The only argument is `pair`, see [Linking the account again](#linking-the-account-again). The package also exports `openWhatsAppWeb`, which opens one session. It connects to a configured Unix socket using mutual TLS, verifies the Core hostname and exact certificate fingerprint, and asks Core for a session epoch before opening Chrome. Core requires the corresponding leaf client certificate.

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
| `recovery.state_directory` | Owner-only directory for inbound cursors and the `group-journal` subdirectory |
| `recovery.cut_cursor` | Handover cursor file, or `null` |
| `recovery.max_messages_per_chat` | Messages fetched per chat after each ready, from 1 to 500. Use 100 for the WhatsApp hard switch |

| Exit code | Meaning |
| --- | --- |
| 0 | Clean stop after SIGTERM or SIGINT |
| 78 | Invalid configuration, or authentication required: the LocalAuth session is missing, the provider asks for pairing, reports an authentication failure or logout, or presents another WID. The unit sets `RestartPreventExitStatus=78`, so the leaf never restarts into pairing |
| 75 | Any other failure, including a session that does not close within twice the deadline plus 10 seconds |

Logs are single lines on standard error, such as `whatsapp_leaf state=ready epoch=7`, `whatsapp_leaf state=reconnecting delay_ms=1000 reason=core_closed` and `ALERT whatsapp_leaf authentication_required`. They carry no message bodies, chat or phone identifiers, or key material.
When the browser library fails to start a session for any reason other than a missing profile, or the session reports neither ready nor authentication required within `timeout_ms`, the leaf logs `ALERT whatsapp_leaf provider_failed epoch=<n> code=<session_unavailable|transport_timeout> detail="<error>"` before it reconnects. The detail is the error's name and message on one JSON-quoted line of at most 1000 characters, without the stack. WhatsApp IDs and runs of seven or more digits are replaced.

One connection carries one Core grant. The public handle's `signal` aborts when Core closes the socket, the browser disconnects or authentication fails. The supervisor holds one session at a time. It awaits `handle.close()`, which closes the old grant, gives an in-flight provider send up to one deadline to return its message ID and then completes browser cleanup, before it opens a connection under Core's next epoch. It reconnects after 1, 2, 5 and 10 seconds and then every 30 seconds, and restarts that sequence after a session that stayed open for 5 minutes. While Core itself does not answer on its local socket, as during a release, it keeps to 1 and 2 seconds for up to 10 minutes; those attempts end before any browser starts. The launcher must grant exclusive ownership of the physical account and its existing profile across Legacy and the leaf. Chrome refuses its own sandbox when it runs as root, so a root leaf starts Chrome with `--no-sandbox` and relies on the service unit's sandbox. Other users keep Chrome's sandbox. The leaf controls Chrome through a pipe, because any local user could control the account through a debugging port. The leaf uses Chromium's profile lock, keeps provider session takeover disabled and treats pairing as authentication failure. It checks the provider WID before reporting readiness and preserves the profile on logout.

### Linking the account again

When WhatsApp has signed the account out, `main.mjs pair` links the same profile again. Stop the leaf first: both use one profile. It uses the leaf's configuration, never connects to Core and never deletes the profile. `ORKESTR_WA_PAIR_DIRECTORY` names an existing owner-only directory. There it keeps these files with mode 0600 while it runs:

- `qr.svg`: the current QR. The file's time is renewed every 10 seconds while the QR is valid. The file goes away once a phone has linked.
- `bridge.sock`: HTTP for the host's re-link helper. `GET /health` answers `{ok, authenticated, ready, hasQr}`. `authenticated` and `ready` turn true only after the number is checked. `POST /api/accounts/main/pair-code` answers `{ok, code}` with a pairing code for the number in `own_id`, whatever number the request names.
- `pair.lock`: lets only one process use the directory. A lock left by a crash does not block the next start.

Another number than `own_id` is signed out again. The log says `wrong_number_signed_out` when WhatsApp Web confirms that. Otherwise it says `wrong_phone_still_linked`, and the link must be removed on that phone. The process ends by itself 10 seconds after a health request has seen `ready`, or after 60 seconds without one. Then start the leaf. Exit codes: 0 after the link or a SIGTERM or SIGINT, 78 for invalid configuration, a missing profile or another number, and 75 for any other failure. Logs never contain the QR, the code or a number.

## Depends on / used by

The runtime validates inbound commands using the generated [JSON Schema](../../crates/contracts/schema/whatsapp-transport-v1.json) and uses the generated [TypeScript bindings](../../checks/tests/contracts/whatsapp/v1/bindings.mts). The local stream frames an unsigned big-endian 32-bit JSON length and 32-bit binary length, followed by UTF-8 JSON and the binary segment. The JSON ceiling is 256 KiB and the binary ceiling is 64 MiB per frame. Attachment bytes travel in their own scoped requests, outside the five v1 envelopes.

Core sends the v1 `send` envelope on that stream and receives the leaf's v1 reports. It also sends `group_command` frames from the separate group contract, validated against its [JSON Schema](../../crates/contracts/schema/whatsapp-group-v1.json) and typed by the [group bindings](../../checks/tests/contracts/whatsapp/v1/group-bindings.mts). The leaf answers each command with exactly one `group_result` frame carrying the same `command_id`, account and session epoch, written like a report with no response expected. Both directions use the same framing with an empty binary segment. A `create_group` command also needs a title of 1 to 100 characters without control characters or surrounding whitespace, 1 to 16 unique participants and admins that are participants. A frame that breaks the schema or these rules closes the connection like any other invalid frame. Leaf calls use `{"kind":"request","id":…, "method":…, "value":…}` and Core replies with `{"kind":"response","id":…, "ok":…, "value":…}`.

| Method | Input | Successful response value |
| --- | --- | --- |
| `grant_session` | Physical `account_id` | `account_id` and positive decimal `session_epoch` |
| `observe_inbound` | Session epoch, stable event ID, chat and sender facts, provider message ID, observation time, change and provider media class. Set `replay_only: true` to look up an existing reservation | `null` for no route, a reservation with the exact `scope`, stable decimal `sequence`, `media_limits` and the event's `receipt` once Core recorded one, `quote_text: true` when Core takes the text of a quoted message, or `{state: "backpressure", scope, retry_after_ms}` for a full binding. `media_limits` is `null` to decline media, or `{max_bytes, mime_types}` |
| `match_sender` | `account_id`, `session_epoch`, `chat_id`, `sender_id` and `phone_id` or `null`. Asked when `observe_inbound` had no route for a group message | `null` when Core does not serve the group or the sender was revoked, or `{state: "known" \| "unknown", binding_id}` |
| `stage_attachment` | Scope, epoch, event ID, attachment metadata and a binary segment | Opaque content reference |
| `read_attachment` | Scope, epoch, attempt ID and attachment metadata | Exact opaque content reference, with bytes in the binary segment |
| `chat_signals` | `account_id` and `session_epoch` | `{chats: [{chat_id, chat_kind, accepted, working}]}`, the source of [read receipts and "typing…"](../../docs/whatsapp/read-receipts.md) |

WhatsApp names a group sender by a private `@lid` ID. When Core does not know it, the leaf asks WhatsApp for the phone number behind that ID and sends it with `match_sender`. Core adds the private ID only to the participant whose active sender ID in the same binding is exactly that number, and the leaf then observes the message again. Without a match the message is dropped and the leaf logs `ALERT whatsapp_leaf recovery_sender_unknown chat=<binding prefix> sender=<ref>`, once per chat and sender while the process runs. When the lookup fails three times the log says `recovery_sender_lookup_failed`, the leaf stores the message ID as pending, the chat goes on, and the next ready session offers the message again, for up to 7 days. A reference is the start of the ID's SHA-256.

Contact cards, locations and polls reach Core as text messages, for example `[Contact card] "Name", +10 000 000 0001`, `[Location] "Name", "Address", 1.5/2.5` and `[Poll] "Question", options: "A", "B"`. They follow the rules of a typed message: the same senders, limits and order. Names, addresses and options stand in quotation marks, on one line and without brackets, so that they cannot pass for text of Orkestr. So does a phone number or email address that does not look like one. A card gives its name, phone numbers and email addresses and nothing else. A live location gives only the place where it started.

Every other type that a person can send and nobody passes on leaves `whatsapp_leaf message_dropped type=<type> chat=<ref>`, for example `order`, `groups_v4_invite`, `scheduled_event_creation` or `view_once_unavailable_fanout` for a view-once photo that WhatsApp shows on the phone only. `ciphertext` is a message that this device could not read within 15 seconds; it can still arrive later. `poll_vote` is logged once per chat and session. Notices of WhatsApp itself are not logged, nor is `album`, whose pictures come as messages of their own. A sticker or file that cannot be fetched is not dropped: Core gets its name.

`provider_ack` is a raw local observation alongside the closed v1 envelopes. It includes the account, chat, current session epoch, provider message ID, observation time and library ACK integer. The leaf records the send request's binding, send and attempt IDs against the exact account, chat and provider message ID before reporting the result. A later provider ACK for that tuple includes those original Core IDs even under a new epoch, including when Core lost the whole send result. ACKs for unknown provider IDs carry only provider facts.

The launcher supplies the same existing private `ackCorrelationDirectory` across reconnects. It must be an absolute directory outside the checkout with owner-only permissions. Records hold transport IDs, the dispatch epoch and the provider identity. A provider result with `ACK_PENDING` (0) produces raw evidence and leaves acceptance unresolved. A positive ACK from the dispatch epoch also produces the v1 acceptance receipt. Across epochs, Core consumes the correlated raw ACK to reconcile the earlier attempt. Missing results and interruptions after dispatch have an unknown outcome. Errors use fixed failure codes.

When the provider's send call ends without a usable message, the leaf logs `whatsapp_leaf send_unclear epoch=<n> reason=<no_message|unusable_message|error class>`, without the error text. A failed page call adds a fixed code to the class, such as `ProtocolError:internal_error`: `internal_error`, `promise_collected`, `context_destroyed` or `protocol_timeout`, and `other` for any other `ProtocolError`. WhatsApp may still have taken the message. For 60 seconds, a positive ACK for an own message in that chat settles a text send if it is the chat's only unclear send, the text is identical and the message is not older than the call. The leaf then stores the correlation and reports the ACK with the send's Core IDs. Anything else, including files, stays unknown.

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

If a chat's history cannot be read, the leaf tries once more, two seconds after
all other chats are done. Live messages of that chat wait until then.
A second failure logs `ALERT whatsapp_leaf recovery_history_unread chats=<n>`:
Core gets the messages those chats missed only at the next ready session.
`failed` in the pass line counts these chats and every pending message ID that
could not be looked up or that WhatsApp does not have. A message WhatsApp has not
had for seven days since the first miss is forgotten and logged once as `ALERT
whatsapp_leaf recovery_message_gone chat=<ref> message=<ref>`; a failed lookup
does not count as a miss. A pending message found when it is more than seven days
old is logged as `recovery_message_old` and not handed to Core. A reference is the
first 12 digits of the SHA-256 of the WhatsApp ID. The time of the first miss is in
`pending-missing.json` beside the state file. Older leaf versions ignore that file.

The leaf verifies attachment byte counts and SHA-256 digests and forwards the text or caption unchanged. Core supplies permitted MIME types and media limits. `*/*` in the MIME types means any type. The leaf handles at most three files at a time over all chats and tries a failed download up to three times. A file takes at most twice the provider timeout from the start of its own download. A provider call that timed out counts as one of the three until it returns. An edit changes the caption only, so its file is not downloaded again. A file that is too large or cannot be delivered is named in the completion's `skipped` list (file name, type, size and reason), so the message still reaches the agent with its caption. A Core without `*/*` gets an attachment refusal instead, separately from the caption. Each requested send is attempted once. The browser library's read call marks an entire chat, so the leaf reports a scoped mark-read request as unsupported. Sticker egress requires byte conversion by the library and is also unsupported.

### Group commands

The leaf refuses a command for another account or session epoch with `session_fence_mismatch` and a command before the session is ready with `session_unavailable`, both with dispatch `not_attempted` and without a provider call. `group_metadata` reads one group and reports its members with the provider's admin flag (admin or super admin) and its creator, or `null` when the provider does not report one. A chat that is unknown or not a group gives `provider_rejected` with `not_attempted`.

`create_group` commands and changes of a group run one at a time; metadata reads run alongside them. Each create request is idempotent per account and request ID through the journal in `<recovery.state_directory>/group-journal`. The leaf creates that directory with mode 0700 when it is missing and refuses to start when it is not an owner-only directory owned by the service user. Each request has one file, named by the SHA-256 of the account and request ID, holding the format `orkestr-whatsapp-group-journal-v1`, the request ID, the SHA-256 of the title and sorted participants, the admins, the state `creating` or `created`, the attempt start time in milliseconds, the chat ID, the reported members and the setup outcome. The leaf writes it to a temporary file with mode 0600, syncs it, links or renames it into place and syncs the directory.

A request is never created twice:

- The leaf records `creating` durably before it calls the provider.
- A repeat of a `created` request is answered from the journal (`source: journal`).
- The same request ID with another title or participants gives `provider_rejected` with `not_attempted`.
- A request whose earlier attempt has no recorded result is never created again. The leaf reads the account's groups back up to four times, 2 seconds apart. Exactly one group with ID `<digits>[-<digits>]@g.us` must have the exact title, a creation time at most 5 seconds before the attempt started, every requested participant as a member and the account's own WID as creator, and must not be recorded for another request. That group is recorded as `created` and answered with `source: lookup`. Zero or several matches, or failed reads, give `failed` with dispatch `unknown`, and the record stays for a later retry.
- A new attempt runs the group create job in the page. A failure in its `prepared` stage, before anything is sent to WhatsApp, removes the record and gives `provider_rejected` with `not_attempted`. Any other failure, an unrecognized result or a call that outlasts the deadline leads to one read-back, and without a match to `failed` with dispatch `unknown` (`transport_timeout` after the deadline). A result that arrives after the deadline is not used.

The page job creates the group with ephemeral messages off, announcements on and no restriction, approval or member-add mode. After `created` is recorded, the leaf promotes the requested admins and lets every member post. It tries each step once, stops at the first failure, records the outcome in the journal and never retries a create because of it. The reported members come from a read of the group after that setup. If the read fails, the requested participants stand in, with the promoted admins and the account itself marked as admins. The provider reports group creators as phone-number WIDs; the account's own LID maps to its own WID.

`set_group_subject` and `set_group_picture` read the group first. An unknown group gives `provider_rejected` with `not_attempted`, and a name the group already has is answered without a call. Otherwise the leaf calls the library's `setSubject` or `setPicture` once and never repeats it. When WhatsApp refuses, the result is `provider_rejected` with `not_attempted`. A call that fails or outlasts the deadline is `unknown`, unless the group then has the new name. A call that outlasted the deadline still runs in the page, so it can take effect after a later change. The page draws the SVG or PNG, answers an image it cannot draw with `provider_rejected`, and sends WhatsApp a 640-pixel and a 96-pixel JPEG. Nothing is journaled.

## Library patch

`npm run build` runs `patch-library.mjs`. It changes three places in the installed `whatsapp-web.js` 1.34.8. The first is the start of a signed-out profile. WhatsApp sends some visitors to a light login page, `/login/`, on which the library waits for ever, and keeps that choice in the cookie `wa_ul`. The library now removes that cookie and loads the page again, up to ten times. The other two keep a sent message from being reported as failed. The page's send call uses the message that WhatsApp Web's own send call already resolves to and looks it up by key only when that is empty. `Client.sendMessage` then returns only the ID, chat, `fromMe` and ACK as plain values. The library returned the whole message model, which Chrome copies only after the page function has returned; one field that fails while it is copied fails the call although the message is out. This is the likely, not proven, cause of the unclear sends on 24 December 2026. The chat is the message's `to`, which its ACKs name too; its ID can name the same chat differently (phone number or `@lid`). Neither sends again. The script accepts only the reviewed files, by SHA-256, and stops the build on any other content, so a library update needs a new review. Running the build again changes nothing. `tests/library-send.test.mts` runs the installed files, also in a real Chrome without network. That test needs the Chrome that `npm ci` installs or `/usr/bin/google-chrome`.

## How to test

Use Node 22.23.1 and OpenSSL. Run the following in `apps/whatsapp`. The tests use a mock WhatsApp library and short-lived synthetic TLS identities. The launcher tests run a synthetic Core over mutual TLS. They cover reconnects, ACK correlation and re-reports across epochs, inbound recovery with live ordering and cut generations, gap change reports, exit codes and configuration validation. The group tests drive the command handler with a mock provider through lost results, crashes after the journal write, ambiguous read-backs and failures before dispatch, and check that no request is created twice.

```sh
npm ci --no-audit
npm run check
npm run build
npm test
```
