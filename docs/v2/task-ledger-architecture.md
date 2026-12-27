# Task ledger

The task ledger keeps goals, tasks and open questions of every chat in Core's
database. The web app, WhatsApp and the agents all read and change the same
records. The types are in `crates/contracts/src/ledger/`, the storage in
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
  WhatsApp; see [goals and tasks in WhatsApp](../whatsapp-goals-tasks.md). Some
  commands are only for agents, such as the report at the end of a turn.
- **Agent.** Records of its own chat, with the grant of the current run. It can
  create goals and set the target, last day, progress, blockers, next step and evidence
  of any goal, without an approval. It cannot change a goal's agreed objective; it can
  only propose a change, which the owner decides.
- **Coordinator service.** Cards in the one chat its credential names, at most 20 new
  ones per hour. Its credential cannot open a browser session.
- **WhatsApp service.** Commands that the verified owner sent in that chat.

A chat takes part only after it is enrolled. Goal proposals and goal sessions need
goal tracking, which the owner can switch off. Switching off keeps all records.

The agent gives each task its goal. It cannot move a task that the owner linked.

## Automatic continuation

Core can start a follow-up run without a new message in four cases: a scheduled wait
is over, a dependency is satisfied, the deadline of an open task is near, or an open
goal is due for a session.

- Such a run has the same standing rights as the chat's timers. It is never an owner
  message and never counts as an approval.
- Default limits per chat: 6 per hour, 24 per day, and 3 in a row. The owner can
  change them up to 12, 48 and 5; 0 switches automatic runs off.
- At the hourly or daily limit the run waits for a free place. At the limit for runs
  in a row Core asks the owner for direction. Goal sessions do not count for that one.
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

A chat works on its open goals by itself, whoever wrote them. Core gives a goal one
standing task ("Work on: ...") and one scheduled start. In a session the agent reads the
goal, its target, date and blockers, takes the next useful step and records a result and
one decision.

- **When.** Between 07:00 and 22:00 Berlin time, one session a day per chat. A second and
  a third follow only after checked progress of the session before, at least 4 hours after
  it, and while
  the provider's weekly allowance is at least 20 % and no smaller than the part of the
  week that is left. Without a reading there is one a day. Goals of a chat take turns;
  two sessions of a chat never run together. A turn that only plans the next step counts
  as a session. All chats together start one session per 5 minutes.
- **The owner first.** A session gets in line only while the chat is idle. If the owner
  writes before it starts, or it waits for more than 15 minutes or into the night, Core
  takes it back and plans it again. It does not count as a session then.
- **What it may do.** The same as any automatic run: outside actions keep their
  approvals. A session is never an owner message and approves nothing.
- **When it rests.** While a question to the owner is open, or a wait until its date; after
  a decision to stop, two passes without verified progress, or two sessions that failed or
  had no result, until the owner writes in the chat or changes the goal, or 7 days have
  passed; after a Stop or a question that expired, until the owner writes there again or
  changes the goal.
- **Switching off.** Pausing the goal, its switch in the chat settings (0 sessions a day),
  goal tracking, and limits that the owner set to 0. Limits a chat joined the list with
  do not count.
- A goal that the chat wrote is first checked for whether it still makes sense.
- **Going back** to a release before goal sessions (same schema): that release would run a
  waiting start as an ordinary follow-up. With Core stopped, first take them out (an input
  without its place in the queue is not started again):

```sql
CREATE TEMP TABLE goal_starts AS SELECT s.id,s.message_id FROM ledger_system_continuations s
 JOIN ledger_dependencies d ON d.id=s.dependency_id
 WHERE d.satisfied_by='system' AND d.dependency_key GLOB 'session:*';
UPDATE ledger_system_continuations SET state='cancelled',closed='replaced',deferral=NULL,retry_ms=NULL
 WHERE state='scheduled' AND id IN (SELECT id FROM goal_starts);
UPDATE ledger_continuations SET state='cancelled',hold=NULL WHERE state IN ('pending','queued')
 AND id IN (SELECT id FROM goal_starts) AND message_id IN (SELECT message_id FROM reasoning_inbox WHERE state='queued');
UPDATE execution_window_queue SET state='withdrawn',withdrawal='input_unavailable'
 WHERE state='queued' AND message_id IN (SELECT message_id FROM goal_starts);
```

After two passes in a row without verified progress Core takes the next allowed action,
or asks the owner once if it needs a decision.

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
| `/api/v2/conversations/{id}/ledger/coordinator-…` | Coordinator cards and their answers |

The command types are listed in `crates/contracts/src/ledger/command.rs`. Lists come in
pages. If a cursor is refused with 409, start again at the first page.

## Database changes

The ledger starts with migration `0109_task_ledger.sql`. Reverse steps and their
safety checks are described in
[migrations-down](../../crates/store-sqlite/migrations-down/README.md).
