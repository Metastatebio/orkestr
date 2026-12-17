# Chat session health

The monitor checks conversations with at least one non-retired binding every
30 minutes. It raises one info alert in the owner digest when any non-retired
native session exceeds 500 decimal MB (500,000,000 bytes), and one when the
conversation has at least three consecutive failed runs. All run roles and
providers contribute to the conversation's streak. The DB's
`conversation_directory.name` supplies the display name, with the eight-character
conversation ID prefix as a fallback.

```sh
sudo /usr/local/sbin/orkestr-chat-session-health report
sudo /usr/local/sbin/orkestr-chat-session-health report --json
sudo /usr/local/sbin/orkestr-chat-session-health check --size-mb 500
```

The report shows the largest located file per chat and the exact streak. A dash
(or JSON `null`) means no file was found. JSON sizes are bytes. The report reads
the existing cache and leaves state and notifications alone. To persist a
threshold override across timer runs, replace the service's `ExecStart` in a
systemd drop-in and add `--size-mb N`. The shipped unit uses 500 MB.

The monitor opens a read-only SQLite snapshot as `orkestr-core` with a five-second
busy timeout. The root process only handles file metadata and alert state. It
finds Codex UUID rollouts in `codex/sessions/YYYY/MM/DD/` and Claude JSONL files
under `.claude/projects/`, both relative to `/var/lib/orkestr-executor`. It never
opens a rollout. It reuses cached paths, stats them on each check, and makes one
walk per provider with unresolved bindings. A cold metadata-only traversal on
the host measured 0.01 seconds for 47 directories and 228 JSONL entries, so
misses are checked each time to discover new files as soon as they appear.

## Run outcomes

Run order uses `events.occurred_at` through `production_runs.event_id` (the run's
input time), with event sequence and run insertion order breaking ties. A
`succeeded` run resets the streak. A `failed` run counts. A `cancelled` run counts
when a provider failure class, reconciled lost-provider record, or lapse with
a prior `failed` state or a `failed`/`lost` provider observation shows a failure.
The incident's runs were `cancelled` lapses with prior state `failed`; their
failure classes were absent.

Explicit cancellation records and `cancel_unacknowledged` reconciliations
(`production_run_failures`) are neutral, as are abandoned proposals
(`production_run_abandonments`), ordinary cancellations, and bare lapses with
no provider failure evidence. Those lapses can be produced by shutdown or
release cuts. Unfinished runs, including `blocked` before reconciliation, are
also skipped. Neutral and unfinished runs leave the streak intact.

## Episode state

A size episode closes silently when no located active file is above the
threshold. A fail-streak episode closes at a success; the last success ID also
detects a reset followed by another streak between polls. The state file
`/var/lib/orkestr-chat-session-health/state.json` is root-owned, mode 0600,
and replaced atomically. Checks hold a lock across state changes and notifier
calls. A failed notifier invocation leaves a pending entry for the next check
while the episode remains open. A success is recorded immediately. A process
interruption between notification acceptance and the state write can retry
an already accepted notification. Alert content stays stable for the retry so
the notifier can collapse it in the queued digest.

## Install

Extract `ops/chat-session-health` and `ops/tool-drift` from the pushed commit.
Run `sudo ops/chat-session-health/install.sh <commit-sha> [--enable-timer]` in
the extracted tree. The installer copies the executable and the units of the
monitor and of the fresh-session actor, installs
`/etc/orkestr/chat-fresh-session.json` only when absent, creates the state and
log directories (root, 0700), records the expected hashes in the tool-drift
manifest, reloads systemd and enables the monitor timer. The actor timer is
enabled only with `--enable-timer`. An overwritten file gets a
`.bak-pre-chat-fresh-session-20261206` backup.
The installed tool-drift executable picks up the new registry entries when it
is next deployed from the overlay.

Run `python3 -I -S -B ops/chat-session-health/test_chat_session_health.py` and
`.../test_fresh_session.py` for the fixture tests.

# Fresh-session actor

About 98% of the tokens a chat uses are re-read context, so a chat whose native
session (Codex rollout, Claude JSONL) has grown to hundreds of MB costs 10-20x
more per turn than a fresh session. `orkestr-chat-session-health act` hands such
a chat to a fresh native session of the same provider, model and effort, with the
chat's own handover notes as the summary. It automates the manual method used on
2026-12-06. `orkestr-chat-fresh-session.timer` runs it every 10 minutes. The
shipped config is in mode `dry-run`: the timer only decides and prints to the
journal.

```sh
sudo /usr/local/sbin/orkestr-chat-session-health act --dry-run [--verbose]
sudo /usr/local/sbin/orkestr-chat-session-health fresh-status
```

`--verbose` also prints size and tokens-per-turn of every deep session. In
dry-run nothing is posted, nobody logs in and no state changes except
`dry-run-last.json`; it prints one line per chat it would act on and one per
guard that blocks. `--config`, `--state-dir` and `--log-dir` redirect paths
(copy the tool somewhere `orkestr-core` can read it, e.g. `/tmp`, for the Core
snapshot).

## Config `/etc/orkestr/chat-fresh-session.json`

| key | default | meaning |
| --- | --- | --- |
| `mode` | `dry-run` | `dry-run` or `enabled` |
| `size_mb` | 150 | decimal MB of the current native session file |
| `tokens_per_turn_max` | null (off) | median tokens of the last 5 complete turns |
| `max_per_day` | 3 | episodes started per Europe/Berlin day |
| `per_chat_hours` | 24 | cooldown after an episode started, whatever its outcome |
| `max_in_flight` | 1 | open episodes at once |
| `handover_timeout_minutes` | 120 | wait for the handover file |
| `handover_max_bytes` / `summary_max_bytes` | 13500 / 16000 | limits (the chat is asked for 12 KB) |
| `notes_hours` | 08:00-22:00 | Berlin window in which notes to chats are posted (the handoff call itself runs any time) |
| `quiet_minutes` | 20 | no accepted input and no enabled timer due within this time |
| `min_active_days` | 3 | only chats with a production run in the last N days |
| `providers` | codex, claude | |
| `ask_extra` | see file | `{conversation, text, until?}`: the text is added to that chat's ask as "Your handover must also carry: ..." |
| `opt_out` | see file | `{conversation (id or 8-char prefix), reason, until?}`; `until` is the last Berlin day the entry applies |

A candidate is the chat's deep binding in state `ready` whose provider equals the
conversation setting. The trigger is size above `size_mb` or tokens per turn above
`tokens_per_turn_max`. Tokens per turn come from a bounded tail (at most 8 MiB,
`O_NOFOLLOW`, regular file only): Codex `token_count` deltas of `total_token_usage`
between `task_started` events, Claude JSONL sums of assistant `usage`
(input, cache read, cache creation; streamed duplicates by message id counted
once) per turn. The metric tracks work per turn (every tool call re-reads the
context), not file size: on 2026-12-06 a 1.6 MB session measured 5.5M. That is why
it ships off.

## Guards

Global (log one line, touch nothing): the kill switch file
`/etc/orkestr/chat-fresh-session.disabled`, `/etc/orkestr-v2-maintenance/admission.hold`,
`orkestr-v2-pilot.service` not active, or a release train or release prep running:
`orkestr-v2-train.service` active, any element of any process's full argv naming
the train/prep wrapper or a `.py` under `/usr/local/libexec/orkestr-v2-train/` or
`.../orkestr-v2-release-prep/`, or a flock on the train lock files (read from
`/proc/locks`, no probing lock). Kill switch, hold, train and mode are re-checked
before every write, and every cycle for open episodes: opting a chat out (with
`until`) aborts its episode (`aborted`, info alert); mode `dry-run`, the kill
switch or a global guard only pause it. Per chat: `opt_out`, provider, `min_active_days`,
`per_chat_hours`, the daily cap and `max_in_flight`. Quiet test before asking: the
latest window is closed, no `reasoning_inbox` row of the chat is neither consumed
nor retired, no owner, WhatsApp or peer message was accepted within `quiet_minutes`
(operator notes, timer messages, `automatic-*` host results and this tool's own
notes do not count) and no enabled timer is due within `quiet_minutes`. Asking and
the first-turn note also need `notes_hours`.

## Episode states

State is `/var/lib/orkestr-chat-session-health/fresh-state.json` (root 0600, atomic);
every decision and action is one line in `/var/log/orkestr-chat-fresh-session/actions.jsonl`
(root 0600) and the journal. Handover and summary text are never logged, only sizes and sha256.

1. `asked`: an operator note (author and admission as the coordinator's note helper: closed window gets
   a new window, 202 means queued, 408/503 ambiguous) asks the chat to write
   `<workspace>/HANDOVER-NOTES-<slug>-<conv8>.md` (at most 12 KB, 7 sections, or the single line
   `HANDOFF-DEFER: <reason>`). The workspace is the newest `turn_context` cwd of the session (Codex) or the
   `cwd` field (Claude), falling back to `session_meta`; it must be an existing absolute directory. The file
   must be a regular file, no symlink in its path, modified after the ask and unchanged for 60 s, read with
   `O_NOFOLLOW|O_NONBLOCK`, regular file with one link. DEFER (any of the first three
non-empty lines starting with `HANDOFF-DEFER` after stripping markdown, quotes and bullets, or a file under 300
bytes containing it) gives `deferred` (info alert), empty or oversize `failed`, a `gitleaks` finding (scanned on stdin: exactly the bytes that are sent, and again on the final summary)
   `failed` (warn alert, no finding text), no file within the timeout `no_handover` (warn alert
   `chat-fresh-session:<conv8>:no-handover`).
2. `handed_off`: when the window is closed again and nothing is queued, the summary (a header, the file verbatim,
   and a bounded redacted "Since your handover file" section) goes into `POST /conversations/{id}/provider-handoffs`
   with the same provider, model and effort and `acknowledge_new_native_session`. The enabled timers and their
   `controller_armed` flags are recorded first. A clear refusal is `failed` (warn alert with status and code). An unclear
   answer (0, 408, 5xx) is checked against `GET /provider-handoffs/{key}`; without a receipt the same key is tried
   again next cycle, at most 3 times, then `failed`. No quiet moment for 6 h after the file was written is `failed`.
3. `first_turn`: the first-turn note (inside `notes_hours`).
4. `verify` (first_turn and verify together at most 3 h): the first-turn run succeeded, the deep binding has a new native session id, and every
   timer that was enabled and armed still is. A stalled one is re-armed once (disable; enable only after a 2xx disable, the same
   instruction). A failed enable raises a warn alert at once and is retried every cycle. Then `done` (info alert) or `failed` (warn alert).

Failed and aborted episodes no longer occupy `max_in_flight`; a chat with an open episode never starts a second one. After a handoff Core has no
deep binding until the next run, so a missing or busy binding only makes the actor wait.

The old session files are never touched or deleted. Terminal states are `done`, `failed`, `deferred`,
`no_handover`; the per-chat cooldown applies to all of them.

## Kill switch, enabling and rollback

Pause everything (in-flight episodes simply wait): `touch /etc/orkestr/chat-fresh-session.disabled`; remove
the file to resume. To let it act, set `"mode": "enabled"` in the config (after reading `act --dry-run`) and
install with `--enable-timer`, or `systemctl enable --now orkestr-chat-fresh-session.timer`.
Rollback: `systemctl disable --now orkestr-chat-fresh-session.timer`, touch the kill switch, and restore the
`.bak-pre-chat-fresh-session-20261206` copies of the tool, units and tool-drift manifest. A chat already moved
to a fresh session cannot be moved back; its old rollout is kept next to the new one.
