# Capability reads

Core replies with `capability_read_dispatch_not_enabled` to token requests
until W1-04b supplies an attested local dispatch socket and selects the
matching dispatch version in Core and the gateway. The regular HTTP
listener refuses token requests. Capability reads use a single
`x-orkestr-capability-token` header and return `Cache-Control: no-store`.
The start transaction
derives domains from the reviewed operation and mints a credential only
for a newly authorized invocation. Receipt replay returns no credential.
Core rechecks the receipt, active install, effective chat grant, agent
grant generation, and Deep run fence. Same-run lease renewal preserves
the token until its receipt or current lease expires. Core keeps only the
token hash. It samples aggregate outcomes from fixed in-memory counters.
The two-connection read-only pool bounds SQLite VM work and interrupts
queries on cancellation or deadline.

The trusted gateway will deliver the credential via
`LoadCredential=core-read:…` after the dispatch binding is implemented.
Watcher minting depends on the durable watcher firing and runner binding.
Capabilities keep the value in runner credential custody.

Lists return `items` and an integer `next_after`. Pass that value as
`after` with the same options, or as `after_position` on window queue
reads. Posts also return `next_after_ms`, which callers pass as
`after_ms` together with `after`. The pair orders posts by creation time
and breaks timestamp ties by row ID. Input and accepted-result pages may
return a null `next_after` and an opaque `resume_cursor` when the scan
reaches its work limit, even on a page with no items. Pass
`resume_cursor` as `resume` in place of `after` on the same route and
chat, with the original query options. The scan ends when neither
continuation is present.
The default and maximum page size is 100, with maxima of 8 for human
inputs and 50 for accepted results. Run health and activity return up
to 20 conversations per page. Deadline cuts return up to 10 cuts per page.
These three routes accept requested limits up to 100.
Timestamp filters use Unix milliseconds. Inputs are limited to seven
days, and the post and deadline/run lookbacks to 30 days.

- `conversations` and `conversations/{id}` project settings and the display
  name. Only `all-conversations` can read another chat's directory record.
- `bindings`, `run-health`, `deadline-cuts`, `windows`, `window-queue`,
  `activity`, `timers`, and `timer-pauses` require their corresponding
  owner-wide domain. Restricted conversations are excluded. Deadline
  excerpts require the invocation's own chat and the separate `inputs`
  permission and use the current visible text. Run health counts runs in
  the requested window among the 256 most recent runs and sets
  `history_truncated` if more run history exists. It looks up the latest
  success independently and classifies up to 256 newer failed or cancelled
  runs. If more candidates exist, `streak_truncated` marks the streak
  counts as partial. The latest success run ID and latest qualifying
  failure input event use the same run scope ordering as the streak.
  Deadline cuts include the source input acceptance time and examine
  up to 100 result sources per cut. `result_evidence` reports pending,
  Stop-held and retired dispositions for same-run results and flags
  a truncated source history. Excerpts omit the chat-rules prefix and
  are normalized to at most 140 characters. Activity checks the latest 256
  accepted inputs and 100 inbox entries per chat. Individual backlog
  counts saturate at 1,000 per source. The fresh-session input view
  reports a separate last qualifying timestamp and a history truncation
  flag. `window-queue/{event_id}` uses the queue's exact event key with
  `all-windows` and the same visibility predicate. Queue reads expose
  the authenticated internal source run and retained terminal kind when
  present. External callback and delivery proof remain unverified.
- `conversations/{id}/inputs` and `conversations/{id}/messages/by-key/{key}`
  require `inputs` for the invocation chat. Inputs use Core-recorded author
  attribution and only return current visible text. They omit generated
  revision notices, removals, retired inputs and unresolved edits to
  parts of merged messages. The message lookup emits
  admission and run states. Set `newest=true` to seek backward in
  accepted sequence and use the returned cursor with the same option.
- `posts` requires `all-posts` for metadata. Operator text additionally
  requires `operator-posts`, `author=operator`, and an explicit
  `conversation` matching the invocation chat.
  For `author=coordinator`, `include_parent=true` requires the additional
  owner-wide `all-post-parents` permission. A historical post reports
  the nearest inbox entry at or below its sequence anchor. An explicit
  `coordinator-input:` key reports `explicit_unverified` until the public
  intake mapping can be verified.
- `POST conversations/{id}/grant-check` requires `grant-state` for the
  invocation chat. It compares the lower-case SHA-256 digest in
  `file_sha256` using the grant kind's existing issuance prefix. The
  supported kinds and prefixes are `agent-timer`
  (`orkestr-v2-agent-timer-grant:`) and `local-files`
  (`orkestr-v2-local-files-grant:`). The response contains only
  `matches`, `issued`, and `generation`.
- `conversations/{id}/provider-policy` requires `conversation` for the
  invocation chat. It returns remembered rule IDs as `rule_ids`, the
  current routing settings, and `next_after`.
- `conversations/{id}/execution` requires `execution` for the
  invocation chat. It returns the canonical Deep phase, run and control
  revision. An optional `run_id` selects an exact Deep or worker run
  in that chat. When the canonical run search reaches its work limit
  without a match, `incomplete` is true and the run ID, phase, control
  revision and input eligibility are null.
- `conversations/{id}/held-inputs` requires `held-inputs` for the
  invocation chat. It gives Stop boundary metadata and reports whether
  an eligible input is currently available.
- `conversations/{id}/accepted-results` requires `accepted-results`
  for the invocation chat. It pages canonical acceptance metadata.
  `conversations/{id}/payloads/{payload_id}` requires `result-text`
  and returns only the canonical payload of an accepted run in that
  chat, up to 32 KiB. The first seek uses the caller's owner and chat.
  Missing, out-of-chat and budget-limited exact lookups with unproven
  canonicality return 404. In a scaled fixture, missing and out-of-chat
  IDs cost the same. A same-chat ID with unproven canonicality can still
  take about 145,000 SQLite VM steps to refuse, compared with about 700
  for a miss. Equalize same-chat refusal work before enabling dispatch
  for external capabilities. The acceptance item reports
  `payload_incomplete` when its evidence search reaches its work limit.
  Core checks that the payload is still present when it revalidates
  the token.
- `timers/{namespace}` requires `timer` and the timer's current or
  retained target must be the invocation chat. It includes disabled
  state, revision, persisted controller authority and hold, and a
  boolean for instruction presence. Scheduler liveness is outside
  this Store snapshot.
- `conversations/{id}/handoff-status` requires `handoff-status`
  for the invocation chat. It reports the latest window with expiry,
  recorded Fast settings, and the Core continuity checks for an
  ordinary provider handoff. A handoff request still checks its own
  target, current revisions and authority.
