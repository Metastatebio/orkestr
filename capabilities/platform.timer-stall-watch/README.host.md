# Durable timer stall watch (ORK-878 Ask 2)

Read-only check, run every 15 minutes by `orkestr-timer-stall-watch.timer`. Alerts (`orkestr-notify`, severity warn,
key `v2-timer-stall:<namespace8>:<generation>`, repeats at most every 12 h, forgets a timer once it recovers) when an
enabled timer in Core `dormant_timers` is
- not armed: no `durable_timer_authorities` row of the current generation without an owner Stop after its
  `stop_sequence` (the same rule as `controller_armed` in `GET /api/v2/timers/{id}` since otcan/orkestr #757, ORK-878).
  Runtime Stops (unguarded: `request_revision IS NULL`), release-train and operator keys (`release-*`, `forced-release*`,
  `lead-*`, `lead:*`) and Core `platform/` / `release_train/` cuts do not revoke; any other Stop counts as the owner's.
  A cut ahead of every boundary also counts as revoked, as in Core. Or
- more than 2 periods past `next_due_ms`. Period is derived from the schedule: daily 1 d, weekly 7 d, `once` 1 d, `interval` its interval, `utc_clock` 1 or 7 d,
  calendar = largest gap between its weekdays (Mon-Fri = 3 d).

Silent for deliberate pauses: `conversation_timer_pauses.pause_until_ms` and `timer_policies.pause_until_ms` in the
future (lateness counts from the pause end), and skip dates of `timer_policies` (a due time on a skipped day counts late from the end of that day). `source_enabled` is not a filter:
it is only the import provenance flag (native V2 timers have 0 and fire normally).
A tracker-scan authority with no later owner Stop (same rule) also counts as armed (the production issuer fires those). More than 5 simultaneous stalls become one summary alert; a failed send is retried next run; a locked Core is a skipped run. The unit runs as root: orkestr-notify needs root (as `orkestr-core` it re-execs via sudo, which that user may not do; checked 2026-12-07). Core is opened `mode=ro`; no message text, names or instructions are read.

Test: `cd ops/timer-stall-watch && PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest test_timer_stall_watch`.
Dry run (counts only, sends and writes nothing): `orkestr-timer-stall-watch --dry-run`.

Install (root, not done by CI): copy the script to `/usr/local/sbin/orkestr-timer-stall-watch` (0755), the two units to
`/etc/systemd/system/`, `systemctl daemon-reload && systemctl enable --now orkestr-timer-stall-watch.timer`.

Long pauses: a conversation-wide pause (`conversation_timer_pauses`) ending 30+ days away (or "forever") that holds at
least one enabled timer sends one `info` line per conversation per day (key `v2-timer-long-pause:<conversation>`, kept in
the same state file). It never warns and does not change the stall logic; shorter pauses stay silent.
