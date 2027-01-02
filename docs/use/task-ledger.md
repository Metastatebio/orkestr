# Task ledger

The task ledger keeps goals, tasks and open questions of every chat in Core's
database. The web app, WhatsApp and the agents all read and change the same
records. The types are in `crates/contracts/src/tasks/ledger/`, the storage in
`crates/store-sqlite/src/ledger/`, the routes in `apps/server/src/ledger/`.

## Records

| Record | Meaning | States |
| --- | --- | --- |
| Goal | What a chat is meant to achieve. Up to 32 per chat, three of them open; goal 1 is the main goal. Can have a target and a last day; Core derives "on time" or "late" on each read. | active, paused, done, failed, unknown |
| Task | One concrete outcome. It can take several runs. | planned, active, completed, cancelled; separately enabled or paused |
| Request | A question or decision someone must answer, shown as `R-n`. | open, response received, satisfied, declined, cancelled, superseded, expired |
| Dependency | A condition a task waits for: a time, another task's outcome, or a fact. | |
| Continuation | A follow-up run that Core has scheduled. | |
| Event | One line of history: who changed what, when and why. | never changed |

Request kinds are information, choice, approval, review, access and direction.
A wait for another system is a dependency, not a request to a person.

## Rules

1. Reading or delivering a message never closes a task or request.
2. A successful run does not complete a task. Completion needs its own evidence.
3. An answer is stored before Orkestr says it was recorded.
4. A repeated command has no second effect. The same sender, command ID and content
   return the first receipt. The same ID with other content is refused.
5. Pause, Stop and permissions are checked again when a run starts.
6. An agent's text is a report. Receipts from Core decide the state.
7. An approval covers one exact action and nothing else.
8. Edits name the revision they are based on. If it is old, read again.

## Who may change what

- **Owner.** Goals, tasks, answers and limits, in the web app. Goals and tasks also in
  WhatsApp; see [goals and tasks in WhatsApp](../whatsapp/goals-and-tasks.md). Some
  commands are only for agents, such as the report at the end of a turn.
- **Agent.** Records of its own chat, with the grant of the current run. It can
  create goals and set the target, last day, progress, blockers, next step and evidence
  of any goal, without an approval. It cannot change a goal's agreed objective; it can
  only propose a change, which the owner decides.
- **Coordinator service.** Cards in the one chat its credential names, at most 20 new
  ones per hour. Its credential cannot open a browser session.
- **WhatsApp service.** Commands that the verified owner sent in that chat.

A chat takes part only after it is enrolled. Goal proposals are off
until the owner switches goal tracking on. Switching off keeps all records. The agent can
switch goals on for its own chat, never off, when it names the WhatsApp message in which
the owner asked for it. Core checks that it took that message from the owner himself and
that he did not switch goals off, edit or delete the message later, and records its id.
Core does not judge what the message says: after a switch-off, any later message of the
owner passes this check, and the agent must cite only one that asks for goals.

The agent gives each task its goal. It cannot move a task that the owner linked.

## Automatic continuation

Core can start a follow-up run without a new message in three cases: a scheduled wait
is over, a dependency is satisfied, or the deadline of an open task is near.

- Such a run has the same standing rights as the chat's timers. It is never an owner
  message and never counts as an approval.
- Default limits per chat: 6 per hour, 24 per day, and 3 in a row. The owner can
  change them up to 12, 48 and 5; 0 switches automatic runs off.
- At the hourly or daily limit the run waits for a free place. At the limit for runs
  in a row Core asks for direction. A start for a deadline or for an alert asks nothing:
  it waits until the owner writes in the chat, and ends with the deadline or the alert.
- A deadline gives one start: a day before it, or halfway when less than a day was left
  when it was set. The setting plans the start as a `task.deadline_start:<ms>` event;
  dates saved before that existed, or in a turn that another person of a group started,
  are shown only. A moved deadline gives a new start, a closed, paused or overdue task
  none, and a Stop after the setting holds. A task that waits for the owner's answer is
  not started. At a limit the task shows "Deadline near, not started yet" and Core asks
  nothing. A chat whose limits were set to 0 when it joined the list still gets two
  deadline starts a day; zeros that the owner set later give none.
- A wait can be at most 90 days ahead. Dependencies cannot form a loop.
- Before the run starts, Core checks the task, the last Stop, the limits, pauses,
  enrollment and open direction requests again, in one transaction.
- The history shows what triggered the run.

### Goal sessions

A chat works on its active goals by itself, whoever wrote them. Core gives every chat with
an active goal one ordinary [timer](how-a-timer-runs.md), "Work on goals": once a day at the
chat's own minute between 07:00 and 20:00 Berlin time. The usual timer rules apply, but it
runs by the clock only and never on mail.

- **Who takes part.** Every chat in the ledger. Not one whose goals are switched off, that
  opted out, or that is restricted or archived: it gets no timer, and one it has starts
  nothing. Where nobody ever switched goals on or off, a goal of the chat is enough.
- **What a run does.** Core adds the goal that is due to the timer's text: the one longest
  without a session, then the owner's order. A goal whose check date has not come is passed
  over. The run records its result, next step and blockers in the goal. When more is
  possible today, it may plan one more run with a one-time timer.
- **When it needs somebody.** The owner gets one question in the chat. If a blocker is on
  the owner and no question is open, the text says so. Another chat gets one note with a date
  for the reply; the blocker then says "asked DATE, reply by DATE", and the goal waits until
  that date. Both are rules in the text; Core does not count notes.
- **When it is stuck.** A step is progress recorded with evidence for the goal or a linked
  task, or a completed linked task. After three finished runs without one the text says to go
  another way or to ask, and the goal list shows "Stuck". Core counts this from its records
  and stores nothing. Runs from a release without this rule do not count.
- **When a run is left out.** No goal is due, or it is more than two hours late. One that
  waits in line is dropped at its start if the owner wrote or the goal changed meanwhile.
  The next run comes at its usual time.
- **Switching off.** Pause the goal, or switch the timer off. The owner and the chat can
  change the rhythm: a repeating "Work on goals" is always this timer. Core never undoes
  either. After a Stop Core switches the timer off, and on again when the owner writes in
  that chat.
- **What it may do.** Actions outside the chat keep their approvals. A run is never an
  owner message and approves nothing. Its text forbids sending or submitting anything in
  the owner's name and spending money without his yes in the chat for exactly that.
- **Going back** to a release before goal sessions: it would send only the timer's own
  text. To switch the timers off as well, with Core stopped:

```sql
UPDATE dormant_timers SET state='disabled',generation=generation+1,revision=revision+1,next_due_ms=NULL
 WHERE state='enabled' AND namespace IN (SELECT namespace FROM dormant_timer_targets WHERE source_thread_id='orkestr:goals');
```

### Blockers

Each blocker of a goal says who must act: `owner`, `chat:NAME`, `person:NAME` or
`machine:NAME`. Core keeps since when. Recording the list again is the check, and every
goal session does it. "Today" shows the blockers of all active goals: those on the owner
under "Needs you", the others under "Waiting for others". Every open wait of a task and
every recorded condition of a goal or task is listed too, on the one who must act. A question
of the chat is listed beside them: nothing links it to a blocker. Each says when it was last
checked. Only old ones that name nobody are in a closed list below.

## Task Center

Task Center shows chats the owner can see; hidden and archived chats are left out. It
gives each task one state. "Working" needs a running, linked run. "Completed" needs
evidence. If the records do not show it, the state is unknown.

It also shows signals, for example:

- a finished run whose task is still open
- a wait or an outside answer that is overdue
- a long run without verified progress
- a failed run
- an open goal without a task, or without a date after one day

A signal is only a hint. It starts nothing and disappears once its cause is gone. The
thresholds are constants in `ledger/tasks/task_center/signals.rs`.

## Routes

| Route | Use |
| --- | --- |
| `GET /api/v2/ledger/needs-you`, `/ledger/tasks`, `/ledger/tasks/{task}`, `/ledger/events` | Read open requests, tasks and history |
| `POST /api/v2/ledger/commands` | Owner commands |
| `GET /api/v2/task-center/counters`, `/tasks`, `/threads`, `/signals`, `/work` | Task Center |
| `GET`, `POST`, `PUT /api/v2/task-center/goals…` | Goals and their history |
| `GET /api/v2/conversations/{id}/ledger/snapshot`, `/work` | What the agent of a chat sees |
| `POST /api/v2/conversations/{id}/ledger/commands` | Agent commands |
| `GET`, `PUT /api/v2/conversations/{id}/ledger/system-limits` | Limits for automatic runs |
| `/api/v2/conversations/{id}/ledger/whatsapp…` | Status, footer, goals and tasks in WhatsApp |

The command types are listed in `crates/contracts/src/tasks/ledger/command.rs`. Lists come in
pages. If a cursor is refused with 409, start again at the first page.

## Database changes

The ledger starts with migration `0109_task_ledger.sql`. Reverse steps and their
safety checks are described in
[migrations-down](../../crates/store-sqlite/migrations-down/README.md).
