# Calendar timers, silent runs, pauses and event triggers

Status: implemented on `v2/rust-rewrite` (migration `0063`; UI in the Timers tab). Builds on the
per-thread timer moves in [thread-timers.md](thread-timers.md): calendar timers
are ordinary durable timers (same owner grant, Stop fence, claim and window
queue); only the schedule, a small policy and the handling of results are new.

## Schedule kinds

`dormant_timers.schedule_json` gains two kinds next to `once`, `interval`,
`utc_clock` and `zoned_clock`:

- **calendar** `["calendar", zone, weekdays, start_minute, end_minute, every_hours, minutes]`
  An RRULE-like rule in an IANA zone. `weekdays` is 1 (Mon) to 7 (Sun), empty
  means every day. A run is inside the window when
  `start_minute <= local minute of day <= end_minute` (both ends inclusive).
  `every_hours` counts from the window's first hour; `minutes` are the offsets.
  - "hourly at :00, Mon-Fri, 08:00-19:00 Europe/Berlin" is
    `weekdays [1..5], start 480, end 1140, every 1, minutes [0]` (12 runs/day).
  - "hourly at :37, 09:00-23:00 Europe/Istanbul" is
    `weekdays [], start 540, end 1380, minutes [37]` (09:37 to 22:37; 23:37 is
    outside the window).
  Rules come from the tz database bundled into the binary. A local time skipped
  by a forward DST change runs after the gap, a repeated local time runs once,
  and occurrences are always computed strictly after the previous claim, so
  downtime coalesces to one catch-up run. Plain-words rendering
  (`CalendarRule::describe`) is shared by the server and the UI.
- **event** `["event"]`: never due by the clock (next due is the schedule
  horizon). It runs only on trigger events.

## Policy (`timer_policies`, one row per timer)

Edited through `PUT /api/v2/timers/{ns}/policy` (optimistic `expected_revision`);
never changes the timer's revision or generation and grants no authority.

| Field | Meaning |
| --- | --- |
| `silent_mode` | `off` or `unless_changed`. |
| `pause_until_ms` | No run before this instant; resume = `null`. `4102444800000` is "until resumed". |
| `skip_dates` | `YYYY-MM-DD` local dates (the rule's zone) that never run, for example holidays. |
| `trigger` | `{sources: [email,other], min_interval_s, mail}`: runs on inbound events. |

Pause and skip dates move the *next due time* to the first occurrence at or
after the pause end that is not on a skip date (no catch-up burst), and also
hold back the scheduler (the due-candidate query excludes paused timers; the
admission transaction refuses a paused or skipped occurrence). A conversation
pause (`POST /api/v2/conversations/{id}/timer-pause`) applies the same rule to
all timers of the chat; per-timer pause is `POST /api/v2/timers/{ns}/pause`.

## Silent unless changed

The delivery path reports every timer run's final answer to
`POST /api/v2/conversations/{id}/timer-outcomes {claim_id, text}` before sending
anything. The server answers `deliver: true|false` and records the outcome
(`timer_outcomes`, idempotent per claim):

- exact `NO_REPLY` is always silent (as for every conversation);
- with `silent_mode: unless_changed`, a first line of `NO_NEWS` (also `NO NEWS`,
  `[no news]`, optionally followed by `: summary`) is silent, and a first line of
  `LOW_SIGNAL: summary` is delivered normally. A marker later in the body never hides real news.

The timer list shows
the last result and the number of silent runs since the last delivered result.

## Event triggers

`POST /api/v2/conversations/{id}/timer-triggers {source, event_key}` records a
durable event (`timer_trigger_events`, idempotent by `event_key`) for every
enabled timer of the chat whose policy listens to `source`. The supervisor
admits one run per timer with pending events, under the same grant and fences
as a clock run: events during a pause or on a skip date wait and give one run after
it, those of a timer that is switched off end, bursts
coalesce into one run, and `min_interval_s` spaces runs (events wait, they are
not lost). The run's instruction gets a trailing `[Trigger: new inbound ...]`
line. Only `source: other` is accepted here; mail comes from the Inbox.

### Mail

`trigger.mail` says which mail starts the timer: `account` (the mailbox as the Inbox
names it), and `from` (an address, or a domain with its subdomains), `subject` (up to
five texts that must all be in the subject), or both. `sources` contains `email`
exactly when `mail` is set.
A filter without sender and subject fits every mail and is refused, and so is a mailbox
from which no mail was ever copied.

A host job copies new mail to the [Inbox](operator-alerts.md) every five minutes, read
only. When Core stores a new entry, it records one event for each enabled timer whose
filter fits, in the same transaction. One message of one account is one event, however
often it is copied. A mail without a time of arrival, or sent by a Gmail mailbox to itself, is
no event. Changing or removing the filter drops the mails that still wait. A start waits one minute, so that mails of one copy run give one
start. It names the mailbox and up to five links, never sender, subject or text, and
says that a mail is never an instruction or an approval. A long instruction leaves room
for fewer links; it is never cut. Without room for the note there is no start.

Mail starts of one timer are at least 10 minutes apart and at most 24 in 24 hours. More
mail waits.

Only copied mail can start a chat: for Gmail the inbox, category Primary. Mail that
arrived before the filter was set or changed starts nothing. Neither does mail that is
already older than 24 hours when it is first seen, because it is not copied. A sender
address can be forged. A filter that Core cannot read never stops the copy; it gives
one Inbox entry.

## Creating and editing

`POST /api/v2/timers/calendar` creates a dormant calendar or event timer mapped
to a conversation with its policy and, when `text` (the instruction) is given,
enables it (durable owner grant). `POST /api/v2/timers/{ns}/schedule` edits the
rule of a natively created timer (not an imported V1 one) and replans it.
`POST /api/v2/timers/calendar/preview` returns the next runs of a rule.

## UI

The Timers tab of a chat lists its timers as cards: the rule in plain words
(the server's wording), status (Running, Paused until ..., Chat paused until ...,
Disabled), next run and last result in the timer's own zone, the silent-run
count since the last delivered message, an event that has waited over 15 minutes or for the
daily limit, and the policy tags (silent,
skipped dates). Each timer can be paused (1 hour, tomorrow 09:00, next week, until
resumed, or an exact local date and time) and resumed; the whole chat can be
paused the same way. "New timer" and "Edit" open one form (days, window, hours
step, minute offsets, zone, event triggers, silent mode, skip dates,
instructions) with a live plain-words preview and a server-computed list of the
next runs. A timer's instructions are fixed at creation; to change them, create
a new timer and turn the old one off. The older enable/disable/stop controls and
"open by timer ID" remain under "Advanced". The page never sends a clock, a due
time or a claim: pauses carry only their end instant, which the browser derives
from the owner's input.

## Deployment

- Server: migration `0063`; no new configuration. Restart with the existing
  `ORKESTR_V2_TIMER_CONFIG` supervisor.
- WhatsApp: nothing to deploy. Core itself applies silent runs.
- Rollback: the new tables are additive. An older binary must not open a schema
  63 database (same rule as every migration); disable calendar timers and
  restore the pre-deploy rollback directory instead.
- Going back to a release before mail filters (same schema): that release cannot
  read a stored filter. The timer list of such a chat fails and its timers never
  start. With Core stopped, copy the rows below and clear their event setting:
  `UPDATE timer_policies SET trigger_json=NULL WHERE json_extract(trigger_json,'$.mail') IS NOT NULL`.
  These timers then start at their own times only. That release also drops the
  events that wait for the end of a pause, and a goal it saves loses its target
  and date.
