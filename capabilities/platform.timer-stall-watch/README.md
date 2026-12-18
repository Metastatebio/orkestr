# Timer stall watch

The proposed watcher runs `bin/watch` with `ORKESTR_CORE_READ_SOCKET` and
`ORKESTR_CORE_READ_UID` for the attested local listener and a systemd
`core-read` credential. It reads Core timer, timer pause,
and conversation pages. `watch --observe` emits diagnostic observations.
Scheduled dispatch reconciles stall and long-pause episodes in `/state` and
submits eligible notices to the reviewed owner router ingress. A refused
handoff leaves the episode eligible for a later attempt.
