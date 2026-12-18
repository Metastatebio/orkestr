# Timer stall watch

The proposed watcher runs `bin/watch` with `ORKESTR_CORE_READ_SOCKET` and
`ORKESTR_CORE_READ_UID` for the attested local listener and a systemd
`core-read` credential. It reads Core timer, timer pause,
and conversation pages and emits structured stall and long-pause
observations for shadow comparison. Alert deduplication and delivery
depend on the Core watcher and alert integration.
