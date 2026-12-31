# Parallel turns

One chat normally has one agent turn at a time. When you send several requests
at once, the later ones wait, or are answered together in the next turn. With
`parallel_deep` on, independent requests can be answered at the same time. It is
off by default.

Parallel turns only read. Everything that writes, sends or changes something
stays in the chat's one main turn, here called the writer. So two turns can never
do the same thing twice or change the same file.

## The switch

`parallel_deep` is one of the chat's settings
(`GET/PUT /api/v2/conversations/{id}/settings`).

- An update without the field keeps the value. The answer contains it only while it is on.
- It works without a restart, within 2 seconds. A value that cannot be read counts as off.
  Core checks it again whenever a slot starts.
- Switching it off starts no new turn. Running ones finish.
- Codex only. A Claude chat can store the value, but nothing starts.
- No parallel turn starts while `review_before_accepting` is on, because Core
  accepts these answers itself.

## What a parallel turn may do

Three layers keep it read-only, each on its own:

1. Runtime asks the provider for the read-only sandbox without network and
   requires the confirmation (`CodexRpc::read_only`).
2. The broker forces `FAST_SANDBOX` and starts the process without MCP servers,
   apps, hooks or plugins. An MCP tool would run outside the sandbox. It never
   resumes such a session.
3. Core gives it only messages that the owner or a group member wrote in the chat:
   no timers, no notes of other agents, no steering.

The turn sees a short history up to its own message and a note that it can only
read. It uses the owner's model, else the Codex default model. It may read a file
while the writer changes it; the answer is true for that moment.

**Handing back.** A request that needs an action ends with exactly
`PARALLEL_DEFER`. That text is never sent. The message goes back to the writer,
which takes it once, and no parallel turn takes it again. A parallel turn that
fails, for example on a provider quota error, hands back too. A stopped one does
not: its message counts as stopped.

The writer's next turn gets each accepted parallel answer once, shortened if it is
too long.

## When one starts

Only while the writer runs a turn. Only the message that waits longest is looked
at: if it is a timer or an agent's note, none starts, even when an owner message
waits behind it. One is set up at a time. All of these must hold:

- Host load: the governor gate is open (without a governor: CPU pressure avg60 at
  most 40 %, memory pressure avg10 at most 10 %), memory pressure avg60 at most
  2 % and full avg10 at most 1 %, swap-in at most 1 MiB/s, and the larger of
  4 GiB and 10 % of the memory stays free after the projected use. Starts are at least 1 second apart.
- The projected use per turn is its measured peak memory; 1 GiB before the first
  measurement.
- At most 3 per chat and 8 on the host.
- At least 25 % of the window's output budget is left.
- The Codex quota window is below 80 %: the five-hour one, else the seven-day one.
  The reading comes from the file in `ORKESTR_V2_CODEX_QUOTA_FILE`. If it is
  missing, malformed, for another account or older than 30 minutes, none starts.

## Answers

Answers can arrive out of order, so each one quotes its message.
`GET .../execution?run_id=` adds `parallel_deep: true` for a parallel turn,
`concurrent_deep: true` for every answer of such a burst, and
`parallel_deferred: true` for one whose message went back to the writer.

## Stop, close and crash

- The owner's Stop ends the writer and all parallel turns of the chat.
- `POST /api/v2/conversations/{id}/parallel/stop` stops only the parallel turns,
  also those that outlive the writer's turn. The body is `{"request_key"}`, at most
  91 bytes, with the owner session and CSRF as for Stop. It returns one receipt per
  turn. After a 503, send it again with the same key.
- Stopping one parallel turn holds no other message.
- The window ends its parallel turns before it closes. An answer that is still not
  accepted after 30 seconds is withdrawn, and its message goes back to the writer.
- After a crash, messages of unfinished parallel turns go back to the writer once.
- A chat with a live parallel turn counts as running when a release waits for
  running chats.

The writer is slot 0 (`session_bindings.deep_slot`), parallel turns are slots 1
to 3. Everything that means "the" main turn of a chat, such as recovery, provider
choice and status, looks at slot 0 only. The scheduler is in
`apps/server/src/owned_execution/deep/deep_slots.rs`.
