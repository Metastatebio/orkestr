# Where the work of a chat is shown

Threads own the conversation and its work. The ledger records durable goals,
tasks, requests and evidence internally. Normal conversation does not require
the owner to maintain those records through a separate dashboard.

## Navigation

Chat and Files are the primary thread destinations. More contains Current
work, Schedules, Execution details and the existing secondary destinations.
The normal chat has no permanent goal panel, task editor or task count. Actual
execution, unread messages, current questions and Stop remain available.

Today is the one list of all threads that are neither archived nor restricted.
Core takes each of them into the ledger by itself within seconds, without a
footer (a new chat of "New WhatsApp chat" starts with it) and without automatic
continuations; only the owner's opt-out in the
chat's settings keeps one out, and then it is listed under Not in the list with
the reason:
Needs you (open required questions, and Inbox entries that ask for an action),
Stuck (messages that never started, and the raised signals Core computes from
its records) and Running (live
runs, and accepted work that waits for room). One read,
`GET /api/v2/task-center/today`, gives all three groups. A thread is in one
group only, the first that applies, with one line: what, since when, and the
next step. A group that cannot be read says so and keeps its last good reading;
it is never shown as empty. A message that no turn took within a day, that Core
took out of the queue or that the owner's Stop holds is shown with how it
begins: **Start again** puts it back in its old place in its chat
(`POST …/inputs/{id}/start`), **Drop** retires it (`…/drop`, refused once it was
started again after the list was read). Each button is there only while Core
would accept it. The turn of a timer or an automatic follow-up that broke, and
every turn that ran out of time, is shown for seven days with what happened,
unless something went on with it or a newer turn ran. A turn cut at the work
deadline is shown after nine hours, when the host job that continues it has
given up. While its timer, chat or task is paused the line has no button. Core never repeats such a
turn by itself, because it cannot prove what the turn did outside. **Start
again** (`POST …/runs/{id}/start-again`) goes on once in the same session, with
the order to check first what already went out. The page reads again every five seconds while it is
visible, and at once when a question changes. Links to the former second
overview open Today. The owner can answer approvals, choices and
text questions on the line. This is the same `request.respond` as in the
conversation: it stores the answer and starts the waiting thread in one step.
The line goes when the answer is stored, here or anywhere else. A question whose
original message or result is not on the line links to its conversation. Current work is an on-demand
read of the existing scoped projection. Schedules retain the existing timer
controls, and Execution details retain the existing run and worker controls.
Automatic-follow-up settings and limits remain under Chat settings.

In the web UI the owner can pause and resume a goal. It is read-only for creating,
editing, reordering and undoing goals and tasks. Agents use the [ledger helper](../../packaging/tools/ledger.py) for scoped commands.
Authorized integrations can use `POST /api/v2/ledger/commands` for supported owner
commands and `GET /api/v2/ledger/tasks` to read tasks. The “Not a task” undo still
works through the agent helper’s `task-not-a-task` command for an eligible owner
input.

Required, open, unexpired questions earn attention indicators. Optional
suggestions, expired questions and answers already being checked do not. Scoped
pending decisions remain reachable even when the global request preview is
incomplete. Partial pages and unavailable summaries are identified explicitly.
A planned next step or review date is not presented as an admitted execution or
a confirmed timer.

Legacy Task Center bookmarks remain readable. Conversation-filtered task links
open Current work. Exact request and original-input links retain their source
identity. System alerts are an optional inspector whose polling runs only while
it is open. Today reads its list only while that page is open.

## Agent and message behavior

The shared [operating policy](../agents/agent-work-context.md) keeps routine bookkeeping
internal and asks for useful progress, specific blockers, evidence and a real
next disposition. It uses existing authority and ledger commands. Fast, Worker,
read-only parallel Deep and unenrolled turns keep their existing role boundaries.

Routine WhatsApp task and goal summaries are off by default. Explicit opt-in is
preserved. Necessary questions, exact references and committed delivery receipts
remain available. See [WhatsApp task and goal behavior](../whatsapp/goals-and-tasks.md).

## Implementation boundary

This change simplifies presentation and shared instructions. It does not add a
new work command facade, original-source authorization model, conversational
approval binding, attention-memory store, continuation policy, schedule
reconciliation or thread migration. Those require separate domain changes and
acceptance evidence. Existing execution, approval, revision, pause and Stop
checks remain authoritative.

The UI browser scenarios cover exact request/source navigation, revision-safe
answers, optional versus required questions, incomplete previews and the lack
of background planning reads from closed surfaces. Runtime renderer tests cover
shared provider behavior, role boundaries and input preservation at the frame
limit. Compatibility tests cover quiet summaries without losing question text
or delivery identity.
