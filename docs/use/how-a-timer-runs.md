# How a timer runs

A timer belongs to one conversation. When it is due, Core gives the conversation an
ordinary input, and the agent works on it as a Deep turn. Its schedules are described in
[calendar timers](calendar-timers.md).

- **Execution.** The timer controller scans only timers that are due by the
  Store clock. One transaction claims the occurrence, admits the owner
  instruction as ordinary input (`client_message_id` `timer:<claim>`) and, when
  the server runs beta execution windows, queues its Deep window intent
  (`timer-window:<event>`) in the durable window queue, then wakes the
  dispatcher. Overlapping ticks admit one occurrence (unique claim per
  generation and due time, `BEGIN IMMEDIATE`). Missed runs coalesce: the next
  occurrence is computed from the claim time, so downtime produces exactly one
  catch-up turn. Paused, disabled, stopped and rolled-back timers are never
  scanned; disabling holds an outstanding occurrence so it never executes. A due
  occurrence that cannot be admitted (Stop boundary changed, conversation
  removed, window queue full) backs off 5 s doubling to 15 min per timer.
- **Failed open.** When an occurrence's window fails to open before anything
  of it ran, Core closes the window as `failed` and queues the intent again
  under a key of its own (`timer-window:<event>:retry<n>`), as often as that
  happens ([retries](../core/retry-a-start.md)). The manager admits the same input
  again only because its earlier windows retired as failed opens with no
  run. A window
  the manager never admitted (no acknowledgement, no credential) is closed by
  Core alone once the manager reports an earlier retired generation for the
  conversation; the manager accepts the successor across that generation gap.
- **Deep turn.** Dispatch re-authenticates with the owner's current browser
  session, exactly like queued owner input; the turn's results await
  acceptance as usual.

## Limits

- A Stop pressed in the conversation also holds its timers. They show
  `controller_hold: durable_owner_enable_required` and need a fresh enable by the owner.
- Dispatch needs a current owner browser session.
