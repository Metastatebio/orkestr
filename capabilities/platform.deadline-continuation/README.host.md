# orkestr-v2-deadline-continue

Continues a Deep turn that its window's **work deadline** stopped (Core cancellation
`execution-window-work-deadline`). Release cuts already get a continuation (train `force_resume`); before this,
a deadline cut was silent: host-tool results still on their way never reached the stopped turn and nothing
resumed the task (2026-12-02: a PR merge request was cut at a 4-hour window deadline mid-work).

Every 2 minutes (`orkestr-v2-deadline-continue.timer`), as root:

1. Reads Core read-only for Deep runs stopped by the work deadline in the last 6 h.
2. Posts one continuation message per run, `client_message_id` `deadline-continuation-<run>` (Core admits a
   replay only once). The text names the deadline time, the input the turn was working on, and the host-tool
   results that never reached it (their files under `/var/lib/orkestr-coordinator/host-tool-results/`), and asks
   to finish only what is missing without repeating sends, posts, merges or payments.
3. Admits it as the owner's composer does: join the active window, follow a closed one, or open the first;
   waits while a window is opening/retiring/reconciling; a frozen request that keeps getting uncertain answers
   after its window moved on is rebuilt (as in `orkestr-peer-note`). Gives up after 3 h with one
   `orkestr-notify` warning.

The first run only records existing cuts (baseline); nothing is continued after the fact. State:
`/var/lib/orkestr-v2-deadline-continue/state.json`. Tests: `tests/test_deadline_continue.py`.

The warning shortly before a deadline needs the server (the running turn has to learn its remaining time); it is
tracked in the ORK ticket for this feature.

## Install (as root, from a checkout of the merged commit)

    install -o root -g root -m 0755 ops/deadline-continuation/usr/local/sbin/orkestr-v2-deadline-continue /usr/local/sbin/
    install -o root -g root -m 0644 ops/deadline-continuation/etc/systemd/system/orkestr-v2-deadline-continue.* /etc/systemd/system/
    systemctl daemon-reload && systemctl start orkestr-v2-deadline-continue.service   # baseline
    systemctl enable --now orkestr-v2-deadline-continue.timer

Rollback: `systemctl disable --now orkestr-v2-deadline-continue.timer`.
