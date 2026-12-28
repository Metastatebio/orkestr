# What comes next: task list, goals, automation

This is a plan. Nothing on this page is built yet unless it says "exists".
Work starts after the first version of Orkestr is removed from this repository.
The order is fixed: list, goals, automation. Each part is one release for all
chats, with no trial phase. Tracking: ORK-1058.

## What you will see

1. **One list for all chats.** Today shows what needs you, what is stuck and what
   is running. You answer in the list. The item closes itself, and the chat goes on.
2. **Goals.** A chat has one to three goals, each with a target and a date. Tasks
   belong to a goal. One short overview comes on WhatsApp each week.
3. **Automation.** A new mail, a reply or a deadline starts the right chat. A job
   that breaks is tried again once. If it breaks again, it is in the list.

## What exists and what is missing

| Part | Exists | Missing |
| --- | --- | --- |
| List | [Tasks, goals, requests and answers](v2/task-ledger-architecture.md), the Today page with open requests, the [Inbox](v2/operator-alerts.md), signals for stuck work at `GET /api/v2/task-center/signals` | Stuck and running work on Today, answers on Today, warnings that close when the matter is settled, every chat in the ledger |
| Goals | Goals per chat with progress and evidence, [`/goal` in WhatsApp](whatsapp-goals-tasks.md), links from tasks to goals | Target and date, the limit of three, the weekly overview |
| Events | [Event starts for timers](v2/calendar-timers.md#event-triggers): stored first, admitted once, bursts joined | A sender of mail events, a filter for which mail, the option in the agent's timer tool, events kept during a pause |
| Deadlines | Tasks can hold a deadline; timed waits start a follow-up run | A deadline creates its own wait |
| Retries | [A start that fails is tried again](v2/window-intent-retries.md) without limit | One retry for a run that was cut after it began |

The timer option "start on a new WhatsApp message" has no sender. It will be removed:
a message in a chat starts that chat anyway.

## Service levels

Measured over 28 days and shown in the app. A broken level becomes one Inbox entry
that closes itself. It is never sent as a message.

| What | Level |
| --- | --- |
| From your answer to the closed item, on every way you can answer | 99 % within 10 seconds |
| Items still open 10 minutes after a recorded answer | 0 |
| Age of the list compared with Core | at most 5 seconds |
| Lost events: every recorded event starts a chat, joins another start, or is in the list | 0 |
| Double starts for one event | 0 |
| From new mail to started chat, when the host has room and mail is read every 5 minutes | 95 % within 7 minutes |
| From the last failure of a job to its line in the list | at most 10 minutes |
| Weekly overview | exactly one, at most 15 minutes late |

## When something goes wrong

| Failure | What happens | What you see |
| --- | --- | --- |
| An answer cannot be sent | The text stays, a second tap has no second effect | "Not sent" on the line |
| One part of the list cannot be read | The other parts still work | The time of the last good reading, never an empty list |
| Core restarts between answer and start | The stored answer starts the chat once | Nothing |
| The same event arrives twice | The second one has no effect | Nothing |
| A mail account cannot be read | Reading goes on from the last mark. Mail that is already more than 24 hours old when first seen is not copied | One Inbox entry |
| The chat is paused | Events wait and give one start afterwards | "Paused" on the line |
| Stop was pressed | Nothing starts and nothing is retried | "Stopped" on the line |
| A job was cut | One new run checks what was already done and does the rest. The old instruction is not simply repeated, so nothing is sent twice | Nothing, or a line under Stuck after a second failure |
| The provider is down for all chats | Jobs wait and keep their one retry | One Inbox entry |
| WhatsApp is down | The weekly overview waits and goes out once | The list still works in the app |

## Load

The live state of the host decides when an automatic start may run: processor,
memory and swap, the reading that
[parallel turns](v2/parallel-deep.md) already use. There is no fixed number of places.
Your own messages and fixed timers do not wait for it. Without a reading, one
automatic start runs at a time. Events that arrive together give one start. The
[limits for automatic runs](v2/task-ledger-architecture.md#automatic-continuation) stay.

## Rules for the build

- No new service, queue or inbox. No database migration is planned: target, date
  and mail filter are new fields in records that are already stored as JSON. If a
  migration turns out to be needed, it is decided before the code is written.
- A mail starts a chat; its text is never an instruction. The start carries only a
  reference to the mail.
- Each step removes what it replaces: the second overview page, the unused
  collected-results option of timers, and the WhatsApp start option.
- The way back is the previous release. The list release already tolerates the
  new event fields, so the way back from the last part is one release too.
  A goal that is changed on the previous release loses its target and date; the
  chat fills them in again after the next update.

## Steps

S is one small pull request, M is one with a full review.

| Step | Ticket | Size | Done when |
| --- | --- | --- | --- |
| 1. Service levels and a start measurement | ORK-895 | S | One answer and one event change the counters by exactly one |
| 2. One list: needs you, stuck, running | ORK-892 | M | A request, a failing job and a running job appear once each, within 5 seconds |
| 3. Answer in the list | ORK-1059 | M | The item closes within 10 seconds and the chat starts once, also after a restart |
| 4. Warnings close themselves | ORK-1060 | M | A message that fails to start and then runs leaves no open warning |
| 5. Every active chat is in the list | ORK-1061 | S | A new chat is there with its first message |
| 6. Release the list | ORK-1062 | S | Steps 2 to 5 pass on the release |
| 7. Goals with target and date, at most three | ORK-1063 | M | A goal past its date shows as late |
| 8. Tasks belong to a goal | ORK-1064 | S | Every active goal has a date, no open task older than a day is without a goal |
| 9. Weekly overview, release the goals | ORK-1065 | S | Two triggers for the same week send one message |
| 10. Mail starts a chat | ORK-1066 | M | The same mail twice gives one start; other mail gives none |
| 11. Chats set event starts themselves | ORK-1067 | S | A start asked for in plain words works and can be cancelled the same way |
| 12. No event is lost in a pause or on a full host | ORK-1068 | S | Two events during a pause give one start after it |
| 13. A deadline starts work | ORK-1069 | S | A moved deadline starts only at its new time |
| 14. One retry, then the list | ORK-1070 | M | A job cut once finishes with one result; cut twice, it is in the list |
| 15. Move timers that find nothing to events, release the automation | ORK-1071 | S | After 7 days: no lost event, no double start, fewer empty runs |

Every step is tested in a chat that is used for nothing else. Step 1 needs one thing
first: Core must record answers from WhatsApp again, in any wording and from any chat.
