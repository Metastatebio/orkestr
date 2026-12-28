# Core WhatsApp egress

Core owns the logical output ID, the physical sender fence, dispatch attempts,
transport evidence and scoped reply files. A logical send is one part of a
durable output event. Redelivery and force-start replay use the original event
ID. Core compares the original audience and action and reuses the recorded send
IDs. The leaf handles the browser connection and reports structured observations.

## Dispatch and recovery

1. Preserve the authorized binding and permission revision with each ordered
   send part. Reserve one physical attempt durably before any transport write.
2. Check the current authenticated peer, shared binding, input and permission
   before handing the frame to the exclusive connection writer. Retire the
   grant on disconnect or an incomplete frame. A stale sender cannot write.
3. Persist correlated v1 receipts and provider ACKs by exact account, chat and
   provider ID. ACKs arriving early can settle the send once that mapping is
   recorded. A new authenticated epoch can settle an older attempt with an
   exact known provider ID.
4. Retry a bounded number of times after a correlated retryable refusal that
   occurred before the provider call. The same logical ID and payload survive
   restart. A timeout, disconnected browser or uncorrelated ACK leaves an
   ambiguous attempt held for reconciliation.

## Reply files

A reply references existing agent attachments by manifest and object ID. Core
checks the owner and conversation and verifies the content-addressed reply
export before recording the file part. The leaf receives the attachment
descriptor and opaque content reference. Each byte response requires the
current sender epoch, exact in-flight attempt and descriptor. Core checks
file length and digest again before releasing the bytes.

WhatsApp Web refuses SVG uploads. Core sends an SVG or SVGZ file (by media
type or extension) as the document `<name>.zip` with the unchanged file
inside. The archive depends only on the file's name and bytes. The send
records the archive's length and digest and the object key of the original.
Core builds the archive again for each read and checks it against that
digest. File limits apply to the archive.

A file refused before its upload is named in the chat at once:
`Not sent on WhatsApp: <name> (could not be sent). It is in the Orkestr app.`
The line is stored together with the refusal, so a crash cannot lose it.
Once WhatsApp Web was called, a failure does not prove that the file is
missing. If the send is still unconfirmed when its hold ends, the
chat the file was sent to gets
`May not have arrived on WhatsApp: <name>. It is in the Orkestr app.`

## Tables

WhatsApp cannot show a Markdown table. Core takes every table outside a code
block out of an answer, timer result or post and sends it as files after the text:
one PNG picture per table (more for a long or wide one) and one Excel workbook
with a sheet per table. The text keeps a short line in its place, and lists the
table's web links, because a link in a picture cannot be tapped. The web chat
still shows the table.

- **Where.** `Binding::reply_files` is the one step all these outputs pass
  before their text is split. Progress lines, chat commands and the mirror of a
  web message do not pass it. A digest does, but its items are one-line summaries.
  The table text has gone through the reply settings, and local paths are hidden
  in it exactly as in the text.
- **How.** `whatsapp::tables` computes the files without a model, network or
  browser. Letters and emoji come from a prebuilt set
  (`apps/server/src/whatsapp/tables/glyphs`).
- **Excel.** A clear number is a number. "1.234" is one only when other cells
  show how the table writes numbers. Dates, long digit strings and leading zeros
  stay text, and nothing becomes a formula.
- **Limits.** At most six pictures per reply, inside the limit of eight files.
  A table that needs more, or whose script has no glyphs, goes only into the
  workbook, and the line says so. The reply's own files come first. When they leave no
  place, the table stays text.
- **Custody.** The files are stored like the document of a long reply. Their IDs
  derive from the conversation and the files' names and bytes, so a retry names the
  same files. Text and files are queued in one transaction.
- **Failure.** When a file cannot be made or stored within three seconds of
  computing, the reply goes with its text as written, and Core logs
  `ALERT whatsapp_table_files_failed`. A chat that takes no files also keeps
  the text. When the queue step refuses the files, the text goes with the tables
  as written after it. A file WhatsApp refuses later is named in the chat, like
  every reply file.
- **Switch.** `ORKESTR_V2_WHATSAPP_TABLE_FILES=0` turns it off. The default is on.

## Activation gate

The leaf can lose its correlated send result after the provider has accepted
a message. It records the provider message ID with the binding, send and
attempt IDs before it reports the result. A later provider ACK carries those
IDs, even under a new epoch. Core binds the provider ID to that exact attempt
once and then settles the send by provider ID. A different provider ID for
the same attempt is contradictory evidence and holds the send. Without the
correlation, an ACK settles a send only when Core already recorded the mapping
or knew the exact provider ID before invocation. An unresolved ambiguous send
holds the binding's later sends for 60 seconds after its last update, or for
three minutes while a file may still be uploading. The
listener checks expiry every five seconds and commits a release with a notice
in the binding's conversation. The authenticated leaf can still settle the
original send through a correlated ACK.

The [route switch](whatsapp-route-switch.md) gives the account to exactly one
of Legacy and Core.

## Egress runtime

Only a Core owner starts the account's egress runtime
(`whatsapp::egress::runtime`), after the switch to Core succeeded. Under a
Legacy owner nothing starts and nothing is enrolled.

- **Authority.** The runtime authenticates a reserved supervisor context
  (`orkestr:whatsapp-egress`) with its own machine credential. The credential
  comes from `ORKESTR_V2_WHATSAPP_EGRESS_CONFIG`
  (`{"schema_version":1,"machine_token_file":"/abs"}`), which gets the same
  private-file checks as the timer configuration. Core refuses it when it
  names the timer credential. A live predecessor lease is waited out. A
  lost lease drops the authority. The execution window dispatcher uses the
  same credential from the start of the runtime, without waiting for the
  lease: opening a window sends nothing.
- **Routes.** The runtime binds one automatic reply route per manifest
  binding under the handover's fence: the owner, the account and the
  reviewed manifest digest. The cut grants each route under that fence. Every
  start re-binds the routes to the new incarnation.
  - While the fence is unchanged, the route is still granted and Core still
    owns the account, the grant carries over to the new route generation.
    Every live input of the route moves with it, and queued and
    retry-waiting sends take the carried revision. They are delivered after
    the restart.
  - Otherwise the route stays disabled. Its queued and retry-waiting sends
    are refused, with `route_rebound` evidence where an attempt exists.
  - A send that was in flight at the restart is already `terminal_unknown`
    and is never written again.
- **Producer.** It is driven by work, not by polling every binding. Once a
  second it checks whether anything may have changed: a counted commit on the
  store's change feed, a binding that is due, or 30 seconds without a read.
  Only then does it run one autocommit statement
  (`Store::whatsapp_egress_work`). That statement fingerprints each binding's
  sources: conversation events, pending posts and timer digests, ledger
  events, ingress sequences, the policy revision and the route state.
  Only a binding whose fingerprint changed, or that is due, gets a pass. A
  pass runs the observer slices (command answers, run replies, in-run
  updates, notices, work notices, acknowledgements), then the binding's
  conversation posts and timer digests. A binding is due on the next tick
  after it queued an output or applied a Core decision, and every two
  seconds while it has clock-driven work: a running Deep run, a proposal
  awaiting acceptance, an unresolved window or a queued input. The route
  check and every read use read transactions, so an idle producer opens no
  transaction and a write transaction only enqueues an output or applies a
  Core decision.
  - A refused route is logged as `ALERT whatsapp_egress_core_route_fenced`
    with the failing check. A binding without a route, egress binding or
    policy is logged as `ALERT whatsapp_egress_producer_<reason>`.
  - After every binding had a pass, and whenever the counts change, the
    producer logs `whatsapp_egress producer=ready bindings=N open=N
    skipped=N`. A binding counts as open only when no stage (observer,
    posts, digests) was refused.
  - A queued send that still waits for its delivery state brings its
    binding back every 30 seconds.
  - A post or digest whose send committed but whose delivery mark did not
    is adopted on the next pass by its source identity (the send's effect),
    never rendered and queued again.
  - A panic in one binding's pass is caught and logged as
    `ALERT whatsapp_egress_producer_panicked`. That binding is skipped for a
    growing back-off and counts as skipped, while the others keep running.
    A supervisor restarts a producer task that ends while the runtime runs.
    It logs `ALERT whatsapp_egress_producer_exited` and
    `whatsapp_egress producer=down`, so no earlier ready line stands for it.
  - Native hold intervals are recorded only when they change.
  - The debug footer carries the same lines as the Legacy relay. The writer
    line comes from the output's run or post identity. The quota lines come
    from the provider quota files the broker writes
    (`ORKESTR_V2_PROVIDER_QUOTA_SOURCES`; "no data" without a reading). The queue
    line counts the conversation's queued inputs, the host load and Core's
    own CPU use.
  - With the routine footer on, a final, post or digest carries the goals
    line (`Goal 1: <title> · +N goals · Open: N tasks · N decisions`). It is
    composed from the ledger's goals summary like the adapter's
    `goals_footer.compose`, read at most once per binding pass and only when
    such an output is rendered.
- **Dispatcher.** Every 250 ms it lists at most one due send per binding of
  the account. It skips sends of a binding outside the manifest, and sends of
  a manifest binding without an enrolled egress policy, so those stay queued.
  `ReplyTransport::send` then reserves the attempt and hands one frame to the
  current leaf session's outbox inside the Store transaction. An outbox write
  that fails ends the connection. The disconnect retires the grant, and the
  attempt becomes `terminal_unknown`, which is never dispatched again.
- **Leaf reports.** The ingress peer records `receipt`, send `failure` and
  `session` reports against the connection's sender grant. It drops a report
  that the grant can no longer settle and closes the connection on a
  malformed one. `read_attachment` releases a reply file through the
  runtime.

`orkestr-v2-server --whatsapp-egress-blockers` prints the number of output
kinds Core does not produce yet plus the runtime pieces still missing
(`RUNTIME_BLOCKERS`). It writes the names to stderr. The hard-switch prep
refuses a cut release with a nonzero count.

Apply 0141, 0142 and 0143 in separate release steps in order. The 0143 inverse
requires all six egress tables to be empty. The migration enrolls no sender.
