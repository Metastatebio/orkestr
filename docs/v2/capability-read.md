# Capability reads

Every request under `/api/v2/capability-read/` carries a single
`x-orkestr-capability-token` header. Core refuses mixed authentication
and responds with `Cache-Control: no-store`. The start transaction
derives domains from the reviewed operation and mints a credential only
for a newly authorized invocation. Receipt replay returns no credential.
Core rechecks the receipt, active install, effective chat grant, agent
grant generation, and Deep run fence. It keeps only the token hash and
audits the route class and outcome against the invocation receipt.

The trusted gateway will deliver the credential via
`LoadCredential=core-read:…` after the dispatch binding is implemented.
Watcher minting depends on the durable watcher firing and runner binding.
Capabilities keep the value in runner credential custody.

Lists return `items` and an opaque integer `next_after`. Pass that value
as `after` with the same filters, or as `after_position` on window queue
reads. A null cursor ends the scan. The default and maximum page size is
100, or 8 for human inputs. The pages reflect current Core state.
Timestamp filters use Unix milliseconds. Inputs are limited to seven
days, and the post and deadline/run lookbacks to 30 days.

- `conversations` and `conversations/{id}` project settings and the display
  name. Only `all-conversations` can read another chat's directory record.
- `bindings`, `run-health`, `deadline-cuts`, `windows`, `window-queue`,
  `activity`, `timers`, and `timer-pauses` require their corresponding
  owner-wide domain. Restricted conversations are excluded. Deadline
  excerpts require the invocation's own chat and the separate `inputs`
  permission. A handback whose callback proof is held outside Core gets
  an unverified warning. Consumers can use that result in shadow.
- `conversations/{id}/inputs` and `conversations/{id}/messages/by-key/{key}`
  require `inputs` for the invocation chat. Inputs use Core-recorded author
  attribution and exclude automatic inputs. The message lookup emits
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
