# Goals and tasks in WhatsApp

Core answers these commands from the verified WhatsApp owner of a bound
conversation, without an AI run. The code is in
`apps/server/src/whatsapp/egress/commands/commands.rs`. It took over the rules and replies of
the earlier Python adapter; where this page says "adapter", the rule now applies to
Core. [What is planned](../roadmap.md) for goals: a target, a date and a weekly overview.

| Command | Result |
| --- | --- |
| `/tasks` | List this conversation's open tasks with their goal and due weekday (UTC) or state. |
| `/task N done` | Mark task T-N done. |
| `/task N drop` | Drop task T-N. |
| `/goal` | List this conversation's goals in priority order: at most three active ones, then paused and done ones. |
| `/goal add <title> [\| target <text>] [\| by <date>] [\| done when <text>]` | Add a goal and report its new number. Without `done when`, the done condition is `Complete: <title>`. |
| `/goal N edit <title>` | Change the title of goal N and preserve its done condition. |
| `/goal N target <text>`, `/goal N by <date>` | Set what is reached and by when. `none` clears it. |
| `/goal N pause`, `/goal N resume`, `/goal N done`, `/goal N first` | Pause, resume, complete, or move goal N to priority 1. |

Plain words work too: the chat takes target and date from what you say, chooses realistic
ones where you said nothing, records them without asking, and changes them when you say
so. It also gives its tasks a goal.

A date is written `31.01.2027` or `2027-01-31` and is the last day of the goal. The
list says for each active goal "on time", "late" (the last day is over, Europe/Berlin)
or "no date". A chat can have three active goals; a fourth is refused. A chat that
already has more keeps them, and the list shows the first three.

T-numbers identify tasks across the owner's conversations. Use the number after
`T-` as N. Core checks that the task belongs to the posting conversation and
existed when the source was accepted.

The adapter recognizes ASCII command verbs case-insensitively and caps input
at 1,000 characters. The list shows up to ten tasks and adds `+K more` when
there are additional tasks. Members, V1-local senders and timer-origin
commands receive a one-line refusal. The adapter stores a completed input,
exports the answer through the usual reply path, and uses the committed answer
as read-receipt proof. Successful commands include an adapter note. A reply
that says the change could not be confirmed means neither attempt returned a
usable receipt. Check the current state with `/tasks` or `/goal`.

`Task:` messages and the phrase `not a task` continue through ordinary input.
Core handles task registration and reversal.

## Weekly overview

Once a week Core writes one short message from its records, without an AI run: how
many goals were reached, are late, on time or without a date, the late and the
changed goals by name, how many questions need you, and a link to the list. It has
at most 12 lines.

The setting is one file, `<ORKESTR_V2_HOME>/weekly-overview.json`:

```json
{"conversation": "<conversation id>", "timezone": "Europe/Berlin", "weekday": 1, "minute_of_day": 480}
```

Weekday 1 is Monday and minute 480 is 08:00. The message names goals and chats of the
whole owner, so choose a chat that only you are in. An edit counts within a minute,
without a restart. Without the file, or with an empty one, nothing is sent.

There is one overview per week, also after a restart or when the setting changes to
another chat. If WhatsApp is down, the message waits. 28 hours after its time (Tuesday
noon) it is no longer sent and stays only in the app.

## Daily list of what waits for you

At 18:00 in the zone of the same setting, Core writes a second short list into the same
chat, also without an AI run: every open question with the name of its chat, the oldest
first, then the blockers on you in chats without a question. After 12 lines it gives only
the number of the others. A question has its number in front: answer with it in the chat of
the list (`12 - …`, one line for each question) and the chat that asked goes on with the
answer (or gets your question back), or answer in that chat in your own words. A reply that quotes the list works too.
A chat name is shown without the reply prefix of the assistant (`name-garden` as
`garden`), unless another chat would have the same name.

It is sent at most once a day, when it says something the last list did not, and every
third day while a question is open. In a list of more than 12, a changed number of the
others counts as new. Nothing open means no
message. An answered or closed question is not listed; a goal that waits for a later date
comes back on that date. If WhatsApp is down until 22:00, the list stays only in the app.
If Core is down from 18:00 to 18:30, there is none that day.

## Final reply footer

Routine goal and task summaries are off by default. An opted-in final group
answer can end with a line such as `Open: 4 tasks`. The Goals
API can also supply the main goal, additional goals and open decisions. When
the Goals route is missing or the conversation is unenrolled, the adapter
uses the task count. Empty summaries omit the line. The scoped relay keeps it
visible on the final message in a numbered reply or on the text preview when
it attaches the full reply.
Existing Needs you questions retain their delivery receipt. Progress, initial
web mirrors and adapter command answers omit the count.

Set `"goal_footer": true` in the adapter binding JSON to enable routine
summaries for one conversation. This also enables the `This thread` work
block on ordinary answers, web/local reply mirrors, and coordinator posts.
Existing explicit `true` settings are preserved. Set it to `false` or omit it
to keep those summaries off. The registry reloads the boolean with other
mutable settings.

When enabled, each binding caches successful reads for 45 seconds. The optional background
refresh has a 1.5-second budget and uses the existing verified Core session.
Replies omit the line while the cache is cold or expired and after a failed
refresh. Disabled summaries do not warm or refresh that cache. Explicit
`/tasks` and `/goal` commands still work, and necessary Needs you questions
keep their text, exact request references, and delivery receipts regardless
of this setting. The existing footer request is still read for those questions.
Replies already journaled retain their original text and binding on replay.

## Tasks API

Paths below are relative to `/api/v2/conversations/{id}/ledger/whatsapp/tasks`.
The adapter uses its conversation-pinned `service_browser` cookie session.
POST requests require Core's normal origin and CSRF checks. Core requires an
active general-purpose adapter credential and an owned conversation.

| Request | Contract |
| --- | --- |
| `GET` | Returns 200 with `{tasks: [{t_number, title, goal_n, state, due_ms}], open_count}`. Tasks are ordered by T-number and include planned and active tasks in the conversation. States are `planned`, `waiting`, `stalled`, and `due`. Goal number and due time can be null. |
| `POST /sources` | Registers `{command_id, kind, task_n}`. The command ID is a non-nil UUID. Core records the canonical `done T-N` or `drop T-N` as an owner-authored adapter message and retires it in the same transaction. Returns `{message_id}` with 201 on creation or 200 on exact replay. |
| `POST /commands` | Takes `{command_id, source_message_id, kind, task_n}` with kind `done` or `drop`. Returns a LedgerReceipt with the task reference and lifecycle. Returns 201 on first execution and 200 with `duplicate: true` on replay. |

The adapter derives the same UUIDv5 command ID from the binding ID, adapter
input UUID and normalized action on every attempt. It sends the Core
`message_id` from registration as `source_message_id`. The command route looks
up the stored owner message, checks that the conversation, credential and
canonical action match, and consumes the proof and stores the command receipt
atomically. A raw adapter input UUID fails that proof. Registration and the
mutation can each retry once with the same payload. A crash before reply
export can replay both with the same IDs.

Invalid payloads return 400 (`ledger_invalid`). Authentication may return 401,
or 403 for a failed CSRF check or missing or mismatched adapter credential
(`adapter_required` for the latter). An unknown conversation or task returns
404 (`ledger_not_found`). The adapter distinguishes that JSON error from a
missing HTTP route. A mismatched or consumed source and conflicting command-ID
replays return 409 with a ledger conflict code. Core uses 503
(`ledger_unavailable`) for store unavailability.

The existing `POST /api/v2/conversations/{id}/ledger/whatsapp-footer` authenticates
the adapter and renders the conversation's enabled Needs you footer from
`{text}`. It is read-only and supplies no mutation source proof.

## Goals API

Paths below are relative to `/api/v2/conversations/{id}/ledger/whatsapp/goals`.
The adapter uses the same conversation-pinned session as Tasks. Core
requires an active general-purpose adapter credential, an owned conversation and
ledger enrollment. A `403 adapter_required` tells the owner that this chat
requires a verified adapter connection. A `409 ledger_not_enrolled` replies
“Goals are off for this chat.”

| Request | Contract |
| --- | --- |
| `GET` | Returns 200 with `goals`, `footer`, its `summary` alias, and `goals_enabled`. The adapter uses each goal's `n`, `title`, `status` and `next_step`, plus the summary's `main_goal`, `extra_goals`, `open_tasks` and `open_decisions`. |
| `POST /sources` | Registers the flat `{command_id, kind, goal_n, fields}` command without `source_message_id`; `goal_id` and `order` are accepted as in `/commands`. The command ID is a non-nil UUID and the command follows the `/commands` rules. Core records the command's canonical words, such as `goal 2 pause` or `goal add title "Sample" done when "Public sample"`, as an owner-authored adapter message and retires it in the same transaction. Returns `{message_id}` with 201 on creation or 200 on exact replay. A changed body for a registered command ID returns 409 `ledger_source_key_conflict`. |
| `POST /commands` | Accepts the flat `{command_id, source_message_id, kind, goal_n, fields}` envelope. Add sends a null `goal_n` and both `title` and `done_when`. Edit sends a goal number and any of `title`, `target` and `due` (YYYY-MM-DD; an empty text clears it). Pause, resume, done and `make_main` send a goal number and empty `fields`. Titles use Core's 200 UTF-8 byte limit. A `goal.set` receipt contains `command_id`, `applied`, `duplicate`, `n`, and the matching `goal.n`, with 201 on first execution and 200 on replay. |

The adapter registers each goal change with `/sources` and sends the returned
`message_id` as `source_message_id` to `/commands`, with the same command ID and
body. Both requests can retry once with the same payload. The command route
checks that the source belongs to the same adapter credential (otherwise 403
`adapter_required`) and that a registered goal source carries the command's ID
and canonical words. A different command, or a Tasks source, returns 409
`ledger_source_not_goal_command`. An ordinary admitted owner message of the
same adapter stays a valid source. The retired row never reaches a provider
turn, and the request binder skips it, so a title that names `R-1` never
answers that request.

## Route contract

[`adapter-core-routes.json`](../../checks/tests/contracts/whatsapp/v1/adapter-core-routes.json)
lists the conversation routes the adapter could call and its goal command
sequence. Core's tests check that Core routes every entry and applies the same
sequence.

```sh
cargo test --locked -p orkestr-v2-server -- adapter_routes whatsapp_goals
```
