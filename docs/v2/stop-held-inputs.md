# Stop holds prior owner input

Schema 25 records `production_stop_boundaries` and `production_held_inputs`.
A fresh Deep cancellation transaction records the canonical cancellation EventId
and its preceding conversation sequence as the boundary. All unconsumed inbox
rows through that cut become held, including already leased claims. Original
inbox rows/messages/events are retained unchanged. Repeated cancellation returns
its original receipt without extending the cut. Worker/Fast cancellation does
not hold the independent Deep inbox.

Claim and admission exclude held rows. An old leased claim cannot bypass the
hold. New owner input beyond the cut may be claimed in ordinary sequence after
all other readiness/lease/Stop fences permit it. It does not release prior input.
Fresh Fast admission also refuses a held source; historical replay remains
historical. No implicit resume/delete operation is implemented.

The browser `GET /api/v2/conversations/{id}/held-inputs` uses the unbound
`Store::held_owner_inputs_for_browser` projection. Its read transaction derives
the owner from the current, unexpired browser session and checks conversation
ownership. It remains readable after the original window/supervisor retires and
after a fresh server process opens the same ledger. It creates no execution
context, grant, window or hold-release authority. Cookie namespace and Host
checks remain in the browser controller; Bearer credentials are refused there.

`?message_id=<id>` (instead of `after_sequence`/`limit`) returns the hold of that
one message, or none, through `Store::held_owner_input_for_browser`; servers
that support it advertise `held_input_lookup_v1`. The V1 adapter asks this way,
so its answer does not depend on how many other inputs are held (ORK-795). A
hold whose input was retired afterwards is still listed: it never runs.

`Store::held_owner_inputs_authenticated(credential, conversation, after_sequence,
limit)` remains the separate machine-context eligibility read. It requires both
current session auth and the bound supervisor's existing generation/lease fences.
Both paths share the immutable `HeldOwnerInputPage` projection.
Limit is 1..100 and sequence is an exclusive
inbox cursor, not a journal cursor. Rows identify exact message/source event,
reason `stop_boundary`, boundary run/event and through-sequence. The page's
`eligible_input_available` means unheld unconsumed input exists, not native
readiness, safe restart or dispatch authority. Server composition may wait on it
before spending a one-use stopped metadata reservation. Queue age excludes held
input. Auth/revocation and selection-generation fencing remain mandatory.

Upgrade applies historical Deep Stop boundaries to still-unconsumed rows only;
no completed history is undone. Independent process/upgrade qualification is
separate from authored transaction tests. Schema 26 is reserved for the delegated
Worker task ledger and schema 27 for dormant timers.

## Stop from WhatsApp, and messages that join a running task

`ORKESTR_V2_STEER_WAITING_OWNER` (`off`, `all` or conversation IDs; read at start) lets
a WhatsApp message the owner sends while their request runs join that running turn.

- WhatsApp has no forced Stop. `stop` and `/stop` are ordinary text there. Where the
  setting is on, they join the running turn like any other message, and the model ends
  its task because it was asked to. Only a Codex turn that the owner's own WhatsApp
  message started takes them in. During a turn of a timer, a host result or another
  conversation's request, and where the setting is off, they wait until it has ended.
- The forced Stop is the Stop button in the web app. It ends the run whether or not
  messages joined it, and does not depend on the model.
- `steering/waiting.rs` leaves out a bare stop word or a `/` command, but it compares the
  stored text, which starts with the lines Core puts before a WhatsApp message. It
  therefore does not leave them out there. This is intended for now: left out, they would
  wait behind the very task they are meant to stop.

What becomes of a joined message when its turn ends without an answer:

| End of the turn | Joined message |
|---|---|
| Release | goes on in a new turn, with every message the turn took in |
| Time limit or server interruption | the same, once |
| Not yet written to the turn | waits in the queue again |
| The run fails | is not repeated: the chat gets one notice for the whole turn |

A turn goes on only with the same model provider. If the conversation was switched to
another one in between, the chat gets a notice instead.
