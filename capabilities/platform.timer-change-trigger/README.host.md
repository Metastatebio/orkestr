# orkestr-timer-change-trigger

Wake a V2 timer only when its source changed.

A timer that wakes an agent every few minutes makes the agent re-read the whole chat context on every wake, also
when nothing happened (Moteks ticket worker: 254 idle wakes in 7 days at about 446k context tokens each). V2 has no
"check first" hook for timers, but a timer policy can carry `trigger {sources, min_interval_s}`: the timer then runs on
recorded events as well as on its clock. This tool is the cheap checker. A root systemd timer runs read-only commands
every 2 minutes (no tokens) and, when something actionable changed, records one idempotent event with
`POST /api/v2/conversations/{id}/timer-triggers`. The chat's timer becomes a slow safety wake (for example every 4 hours).

Files: `orkestr-timer-change-trigger` (tool, `/usr/local/sbin`), `systemd/` (oneshot + 2-minute timer, sandboxed,
CPUWeight=20, `OnFailure=orkestr-monitor-failed@%N`), `timer-change-triggers.json` (shipped config, installed only if
absent), `install.sh`, `test_timer_change_trigger.py` (79 tests, no root, no network).

## Commands

    orkestr-timer-change-trigger [run]           one cycle (what the systemd timer runs); prints only non-"unchanged" lines
    orkestr-timer-change-trigger run --dry-run   run the commands only: one line per check "name token verdict ms [seen=N]";
                                                 no login, no post, no notify; separate dry-run state
    orkestr-timer-change-trigger status          config, kill switch, per-check mode/seq/seen count/last change/trigger/failures
    orkestr-timer-change-trigger policy-show <check>   (also lists other timers of the chat that listen to the same source)
    orkestr-timer-change-trigger policy-set <check>     owner API: GET policy, PUT it back with expected_revision, every
                                                        field kept, this check's source added (existing sources and an
                                                        existing min_interval_s are kept)
    orkestr-timer-change-trigger policy-clear <check>   same, only THIS check's source removed; the trigger goes away only
                                                        when no other source is left (ROLLBACK)

Global options (before the subcommand): `--config`, `--state-dir`, `--audit` (for tests and dry runs outside /var).
Kill switch: create `/etc/orkestr/timer-change-triggers.disabled`; a cycle then logs one line and exits 0.

## Config (`/etc/orkestr/timer-change-triggers.json`)

    {"format": "orkestr-timer-change-triggers-v1", "checks": [ {
      "name": "moteks-tickets",            // [a-z0-9-], at most 40; the event key is "<name>:<seq>"
      "enabled": true,
      "conversation_id": "<uuid>", "timer_namespace": "<uuid>",    // both required
      "source": "other",                   // "other" | "email": must be listed in the timer policy trigger
      "min_interval_s": 900,               // written into the policy by policy-set (server spaces runs)
      "fail_alert_after": 5,               // consecutive failed cycles before one warn alert
      "max_triggers": 6, "window_s": 21600, "held_cooldown_s": 2700,// breaker: at most this many events per window (defaults 4 per 6 h)
      "commands": [ {
        "argv": ["/abs/program", "arg"],   // absolute program, no shell, clean environment, stdin closed;
                                           // python needs -B; ticketctl.py only health|list|get|queue
        "timeout_s": 60, "format": "json", // or "text" (trailing spaces and final newlines ignored)
        "require": {"ok": true},           // json: top-level key must equal this, else the cycle counts as failed
        // hash mode (any change of the normalised output wakes):
        "drop_keys": ["x"],                // dropped at every depth before hashing
        "drop_top_keys": ["status"],       // dropped from the top-level object only
        "keep_keys": ["id"],               // optional: scalar fields kept only if listed (containers are always walked)
        "sort_lists": true,                // default: list order does not matter
        // OR new_items mode (only an item key not seen before wakes; every command of a check must use the same mode):
        "items": {"path": ["result"], "where": {"state": ["READY"]}, "key": ["ticketId", "state", "observedAt"], "id": "ticketId"}
      } ] } ]}

Unknown keys, a relative argv, a missing namespace or a bad source make the whole config invalid. stdout is capped at 4 MiB,
stderr is only measured, command output is never stored or logged: state, audit and alerts hold hashes, sizes, exit codes and
durations. Editing a check's commands re-baselines it (`rebaseline`, no event).

## Modes

* `hash`: sha256 over the normalised output of all commands; any change wakes. Use it only for a source the woken agent
  does not itself change.
* `new_items`: the entries of `items.path` that pass `where` are reduced to a key (`items.key` fields, sha16 each). The tool
  remembers the keys it has seen (last 5000) and wakes only for a key it has not seen. A removed or changed-away item never
  wakes, so the worker's own claim/comment/finish writes (lease, claim key, outcome, state moving to WAITING/REVIEW) cannot
  loop. First run = baseline: everything present is marked seen, no event.

## Per cycle

* Command error, timeout, bad JSON, `require` mismatch, an unexpected exception: failure count + 1 for that check only; one
  `warn` (`timer-change-trigger:<name>:failing`) after `fail_alert_after`, one `ok` when it works again. The service exits 0
  on per-check failures (so `OnFailure` does not fire every 2 minutes) and also when another cycle holds the lock.
* Change: event key `<name>:<seq>`; `seq` rises only when a trigger is stored; retries reuse the key. The state advances only
  after a 2xx answer. `accepted: 0`: the tool reads the timer; if it is `enabled`, in the configured chat and its policy lists
  the source, it posts the same key once more (1 = accepted, 0 = true replay: advance). Otherwise (timer exhausted/paused,
  no trigger in the policy, wrong chat) the state is NOT advanced and the same key is retried every cycle; one `warn`
  (`...:not-accepted`) when the policy lacks the trigger, the chat is wrong or the hold lasts 30 minutes, closed by `ok` once accepted.
* Backlog (`new_items` only): a worker takes one job per run, so READY jobs already triggered may still wait. While matching
  items remain, the tool re-triggers (new `seq`) when `min_interval_s` has passed and the matching set shrank since the last
  trigger. If it did not shrink across one interval it pauses (`no_progress` once in the audit, no alert; the safety wake covers it) and resumes as soon as the matching set shrinks again. The breaker applies.
* V2 restarting (connection refused, 5xx at login) is a transient API error: one attempt per cycle, 5 minute backoff, no
  failed-login accounting or alert. A change that vanishes before its retry burns its `seq`, so the key is never reused.
* Breaker: more than `max_triggers` events in `window_s` are marked seen without posting, audited as `breaker`, with one
  `warn` (`...:loop`); closed by `ok` when the window clears. In `new_items` mode the swallowed items are held: after
  `held_cooldown_s` (default 2700 = 45 min) ONE held-backlog wake is posted (bypasses the cap, audited
  `held-backlog-triggered` with the held ids) instead of waiting for the next clock slot. It is dropped when the held
  jobs have left the matching set by then.
* Login: at most one login attempt per cycle; after a failed login nothing logs in for 30 minutes (the owner login has a
  shared failure budget); one `warn` (`timer-change-trigger:login:failing`) per episode.
* At most once an hour per check (30 minutes after a failure) the timer is re-read: `...:policy-unreadable` (404 "timer_missing",
  login or read errors), `...:policy-missing` (no trigger or other chat), `...:timer-held` (`controller_hold` set: accepted events would be suppressed later; `controller_armed` false alone is normal for an exhausted once timer). Never re-applied silently.

## Moteks first user

`ticketctl.py queue` in `new_items` mode: entries with `state` in READY or STALLED, key `[ticketId, state, observedAt]`: `version` is left out because the worker's own claim/comment/finish writes bump it; `observedAt` moves on a reporter update. `id` names the field whose value (ids only, never content) goes into the audit `ids` of `triggered`, `breaker` and `held-backlog-triggered`.
A new ticket, a reporter reply that re-queues one (new version) and an expired claim (STALLED) each wake once. `list` is not
used (its fields are written by the worker too). `min_interval_s` 900, breaker 6 per 6 h. Only the pure reads
`health|list|get|queue` pass config validation. `ticketctl` needs root (token in `/etc/moteks-support/automation.key`).
Open point: if a reporter reply to a WAITING ticket does not move it to READY (or STALLED), it is not seen here; the 4 h
safety wake covers it.

## V2 facts (source: otcan/orkestr-v2 `origin/integration` 38000e5; the three timer files below are byte-identical in the deployed a8ac997)

1. Does an agent-tool upsert of a `once` timer (how the chat re-arms 800a8cd2) keep its policy row? **Yes.**
   `timer_policies` is keyed (owner, namespace) and is written only by `policy.rs::write_in` (policy.rs:247); nothing else
   in `v2/crates` or `v2/apps` inserts, updates or deletes it. `upsert_agent_timer` (store-sqlite
   `production_runtime/agent_timers/mod.rs:514`) calls `agent_timer_reschedule` (`history_import/timers/agent.rs:315`),
   which only updates `dormant_timers` (agent.rs:399, 416) or disables and re-enables the same namespace with a new
   generation (agent.rs:427-457). The namespace stays the same, so the trigger survives. The hourly policy re-read stays
   as a guard (an owner re-creating the timer under a new namespace would show up there).
2. Does an event-triggered run consume or change a `once` timer's pending due time? **No.** `trigger.rs:169` admits the
   event through `claim::event_in_transaction` (claim.rs:152-200), which only inserts a `dormant_timer_claims` row at
   `due = now`; unlike the clock path (claim.rs:83-116: requires `next_due_ms == due_ms`, then sets state `exhausted` /
   next due) it never touches `dormant_timers` state or `next_due_ms`. The safety wake stays armed. Caveat: events are only
   recorded while the timer is `enabled` (trigger.rs:33 `t.state='enabled'`, and trigger.rs:94-97). A `once` timer is
   `exhausted` from the moment it fires until the chat re-arms it, so an event during that window answers `accepted: 0`
   (this is why the tool holds the hash and retries instead of advancing). Events during a pause or skipped day are dropped
   (trigger.rs:124-127); the next change or safety wake covers them.
3. Is the route in the deployed server? **Yes.** Live release `/opt/orkestr-v2-pilot/releases/2.0.0-beta.6-a8ac997bfe20-host`
   (pilot `current` symlink; commit a8ac997 = merge of PR #724, an ancestor of origin/integration). The route is in source at
   `apps/server/src/timer/timer_http/mod.rs:252-255` and handler `calendar.rs:355-376`; the string `timer-triggers` is present in
   its `package/server` binary. `git diff a8ac997 origin/integration` is empty for `timer_http/`, `timers/trigger.rs`,
   `policy.rs`, `claim.rs`, `agent.rs` and `input/mod.rs`.

Auth: owner credential only (`timer_http/mod.rs:32-48`); this tool logs in with `/var/lib/orkestr-v2-pilot/owner-credentials.json`
read inside the process (never argv), uses the CSRF token and logs out in `finally`.

## Hardening

The unit runs sandboxed: `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp/PrivateDevices`, kernel/cgroup protection,
`RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`, `IPAddressDeny=any` + `IPAddressAllow=localhost` (V2 and ticketctl are
loopback), `UMask=0077`, writes only to its state/log dirs, `/var/lib/orkestr-notify` and
`/var/lib/orkestr-coordinator/provenance` (what `orkestr-notify` writes when enqueuing; delivery is done by the unsandboxed
flush service). A dry-run of the Moteks check was verified under these exact properties with `systemd-run`. Not verified: the
write paths of every `orkestr-notify` code path (check after install with a forced failure alert). Left out: `ProtectHome=yes`
and a syscall filter (ticketctl and notify were not profiled), `PrivateNetwork`.

## Install and enable (done later, by the coordinator's helper)

    sh install.sh <pushed 40-hex sha>                # tool, units, config if absent, drift record; timer NOT enabled
    orkestr-timer-change-trigger run --dry-run       # run twice: baseline, then unchanged
    orkestr-timer-change-trigger policy-show moteks-tickets
    orkestr-timer-change-trigger policy-set moteks-tickets     # the timer must exist; this PR does not change it
    sh install.sh <sha> --enable-timer
    orkestr-timer-change-trigger status

Backups use the suffix `.bak-pre-timer-change-trigger-20261206`. The new rows in `ops/tool-drift/orkestr-tool-drift` stay inert
until `/usr/local/sbin/orkestr-tool-drift` itself is redeployed from this commit. The Moteks timer must also become the slow
safety wake (its instruction currently re-arms itself every 30 minutes): a separate step in the chat. Before enabling, compare
dry-run output before and after one idle and one productive worker run: both must stay `unchanged`.

## Add a check (for example the jobs Gmail newest-message check)

Append a check object to `/etc/orkestr/timer-change-triggers.json` with its own `conversation_id`, `timer_namespace`,
`source` (`email`) and a read-only command; use `new_items` for "a message id I have not seen" (a counter or a repeating value
would be swallowed as a replay otherwise). Run `orkestr-timer-change-trigger run --dry-run` twice, then `policy-set <name>`.
`policy-set` and `policy-show` list other timers of the chat that listen to the same source (a post wakes all of them).

## Rollback (one line)

    systemctl disable --now orkestr-timer-change-trigger.timer && orkestr-timer-change-trigger policy-clear moteks-tickets

(`policy-clear` removes only this check's source; the timer is back to its clock.) Or `touch /etc/orkestr/timer-change-triggers.disabled`.
