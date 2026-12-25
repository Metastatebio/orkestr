# Internal tool results and normal task replies

An operator can set the optional adapter service field `internal_context_dir`
to a Root-owned directory with mode `0700`. A trusted producer publishes an
immutable `0400`, single-link JSON record named `<text-sha256>.json` before it
submits the corresponding machine input to Core:

```json
{
  "format": "orkestr-internal-context-v1",
  "conversation_id": "a1000000-0000-4000-8000-000000000008",
  "text_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
  "operation_id": "a1000000-0000-4000-8000-000000000009",
  "artifact_sha256": "1111111111111111111111111111111111111111111111111111111111111111"
}
```

Use actual digests of the admitted UTF-8 text and the Native-readable result
artifact. Publish and fsync both before the Core POST. The input can reference
the artifact instead of embedding tool JSON. This record controls presentation
only; it grants no execution authority and changes no request retry policy.

The adapter checks the record's custody, exact text digest and conversation.
It then awaits the input's ordinary exact-source Deep run without exporting the
machine input. Useful Deep progress keeps the existing settle interval, payload
deduplication and binding policy. Its accepted final answer uses the existing
delivery and acknowledgement path. Both use a synthetic parent with no timer
namespace, so the transport can present them as ordinary task replies rather
than scheduled reminders: the answer carries `timerSourceId: "task-update"`
and a progress note `timerSourceId: "task-update-progress"`, which the
WhatsApp footer marks as an update.

## Answers to host tool results while Core sends

This part works only while WhatsApp runs on Core. Under the Legacy route Core
sends nothing, and the adapter does not deliver these answers.

Core cannot read the Root-only directory and does not need it. It recognises
a host tool result by its own records: the host tool broker's service
credential (`orkestr-service/root-source/...`), the operation Core recorded
for this conversation, the agent author and the fence to a run of the same
conversation. Another service of the same owner does not qualify.

The final answer is sent (`host_result_answer`) when the conversation has one
enabled chat and the result was admitted after the binding's switch point, at
most five hours ago and not before these answers first ran under this Core
home. The last three are checked again right before the send; a queued answer
that no longer qualifies is refused for good. The check ends just before the
send is reserved and written: a second chat enabled in that gap, normally
milliseconds, does not stop that one send. Once the first part of a long
answer has left, the rest follows.

The first time is kept in
`$ORKESTR_V2_HOME/whatsapp-host-result-answers-since`. Core writes it when
the first route is granted, so a start that fails earlier, grants no route or
cannot make the record durable leaves none. It holds
for one cut: a return to Legacy removes it, and the next cut records a new
time. A damaged record, or a path that is not a regular file, turns these
answers off with `ALERT whatsapp_egress_host_result_answers_off` until WhatsApp
returns to Legacy. Do not delete it by hand: the next start records a new,
later time.

### Answers to notes

The answer to a note from another thread or the operator session
(`orkestr-peer-note`) is sent the same way, with its files. The note itself is
never shown, `NO_REPLY` stays silent, and there is no progress. Core recognises
a note by its admission through an owner's own session, not a service's, with the agent author, the
`peer-note-` request key and the note header at the start of the text, and by
the absence of a WhatsApp ingress record. A participant who writes such a header
therefore does not qualify. When the owner replies to a note, a host tool result
or another internal input in the web UI, the group gets the reply without the
excerpt. The start is kept in
`$ORKESTR_V2_HOME/whatsapp-note-answers-since` under the same rules; the alert is
`ALERT whatsapp_egress_note_answers_off`.

### Handing WhatsApp back to Legacy

- An answer Core already sent is sealed as `sent`. The adapter never picks up
  a host result itself (it adopts only messages the owner wrote), so it cannot
  send that answer again.
- An answer still queued at the handback is sealed as suppressed
  (`core_only_answer`) and is **not sent by anyone**. Read it in the web chat.
- An answer with some parts sent, or one whose delivery is unknown, blocks the
  seal like any other output.
- Delivering these answers from the adapter too would break the first point:
  the adapter looks up receipts under its own IDs. Do not add that without
  carrying those IDs into the seal.

Unregistered owner text, JSON and API messages retain their existing behavior.
A malformed or untrusted matching record stops that scan before an echo or
cursor advance. Missing accepted output never becomes a manufactured success.
The existing durable ledger, export IDs and acknowledgements survive adapter
restarts; operators must not replay completed commands to test delivery.
