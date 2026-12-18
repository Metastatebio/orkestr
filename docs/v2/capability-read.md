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

Lists return `items` and an opaque integer `next_after`. Pass that value
as `after` with the same filters, or as `after_position` on window queue
reads. Posts also return `next_after_ms`, which callers pass as
`after_ms` together with `after`. The pair orders posts by creation time
and breaks timestamp ties by row ID. A null cursor ends the scan. A page
can have no items when every source row on that page is filtered out.
The default and maximum page size is 100, or 8 for human inputs. Run health
returns up to 20 conversations per page and accepts requested limits up to 100.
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
  counts as partial. Deadline cuts examine
  up to 100 result sources per cut. Activity checks the latest 256
  accepted inputs and 100 inbox entries per chat. Individual backlog
  counts saturate at 1,000 per source. A handback whose callback proof is held outside Core gets
  an unverified warning. Consumers can use that result in shadow.
- `conversations/{id}/inputs` and `conversations/{id}/messages/by-key/{key}`
  require `inputs` for the invocation chat. Inputs use Core-recorded author
  attribution and only return current visible text. They omit generated
  revision notices, removals, retired inputs and unresolved edits to
  parts of merged messages. The message lookup emits
  admission and run states.
- `posts` requires `all-posts` for metadata. Operator text additionally
  requires `operator-posts`, `author=operator`, and an explicit
  `conversation` matching the invocation chat.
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
