# WhatsApp read receipts and "typing…"

Both are on for every enabled chat of an account that Core serves. There is no
switch; the `read_receipts_enabled` column of the ingress bindings is not used.

The leaf asks Core for `chat_signals` every 2 seconds. Core answers from its
ingress and run rows and writes nothing:

- `accepted`: all messages Core durably accepted in the last hour. The leaf
  sends the read receipt for exactly these messages, once per session. A message
  Core did not accept stays unread. In a group, WhatsApp shows the blue ticks
  once every member has read the message.
- `working`: a message of the chat is queued, or the Deep run that took it holds
  a valid lease. The leaf repeats "typing…" every 8 seconds and clears it when
  the work ends, whether by an answer, an error, a stop or `NO_REPLY`. Work with
  no new event in the conversation for 15 minutes no longer counts. Timer and
  internal turns never count.

"typing…" needs the account to be online. When the last chat has ended, the
leaf sets the account back to unavailable.

The leaf picks each step from Core's latest answer, and a chat whose work ended
goes first. Steps are at least 300 ms apart and wait up to 4 seconds. A receipt
or "typing…" call that takes longer stays the only one of its kind until it
returns. After three failures in a row the leaf pauses that kind for a minute.
It logs `whatsapp_leaf chat_signal_failed` once until the operation works again.
A failure never touches the session, a message or an answer. With an older Core
the leaf asks once a minute and shows nothing.

## Accounts served by the V1 bridge

Orkestr's scoped WhatsApp Web bridge enables automatic group read receipts by
default for existing and newly bound groups. Set `"read_receipts": false` in an
individual V2 adapter binding JSON to turn them off for that group. The adapter
reloads the field with the rest of the binding. Omit the field or set it to `true`
to enable receipts. The V1 thread binding uses the same boolean for groups the
primary relay serves locally. Delegated groups use the V2 binding's setting.

The bridge tracks exact incoming WhatsApp IDs for eligible owner and participant
messages. Receipt evidence comes from committed dispatch to a run, acknowledged
steering, a committed answer (including a silent `NO_REPLY`), or an attached
reader's explicit acknowledgement. A message retired after proven processing
qualifies. Arrival, queueing, an unconfirmed run reservation, policy rejection,
expiry, and retirement alone leave the message unread. Direct chats are outside
this group feature.

### Attached coordinators and watchers

After consuming the contents, a trusted local reader calls the installed
`orkestr-wa-seen record CONVERSATION_UUID SEQUENCE [SEQUENCE ...]` client with
1–64 exact Core sequences. Persist the reader cursor after the call succeeds, or
retain failed batches for retry. Before writing an idempotent local record, the
client verifies each sequence against the conversation's Core input, adapter
ledger, and WhatsApp relay route. An unknown or unrelated sequence rejects the
entire batch. Submit only sequences from routed WhatsApp group inputs. The
observer independently checks the route and applies the binding's switch.

### Transport behavior

The adapter's background observer uses committed evidence from the last seven
days. The scoped worker checks that the current unread tail and its pending
store are entirely covered by the proof before issuing WhatsApp's chat-level
read action. Missing history, unsupported WhatsApp Web backends, unread edits,
or a mixture of consumed and unconsumed unread messages can delay receipts. The
worker coalesces already-read chats and limits writes per chat and globally.
Each request has a four-second browser budget. A timed-out dispatch is
uncertain, and the in-page proof guard stays in place until the action settles.

The adapter starts the observer with its normal process. It checks
`/etc/orkestr-wa-seen/read-receipts.json` at startup and every 30 seconds. Set
`ORKESTR_V2_WA_READ_RECEIPTS_CONFIG` to override the path. Install the settings
as a root-owned regular file with mode `0600`. The observer is idle while the
file is missing or invalid and logs one fixed warning per invalid period.
Installing, removing, or correcting the file takes effect at the next check.

The settings declare absolute paths for `core_db`, `transport_db`, `relay_db`,
`watch_db`, `worker_socket`, `worker_env`, and `adapter_config`. Set
`v1_threads_db` when the primary relay also handles V1 threads locally. The
`watch_db` parent must be an existing private directory owned by the adapter
user. The CLI accepts the same settings file via `--config`. Its explicit,
root-only `manual` operation acknowledges the entire scoped group and adds the
worker's `X-Orkestr-Operator: root-cli` signal. Automatic requests carry exact IDs
in a proof header of up to 12,288 bytes.
