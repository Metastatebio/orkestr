# V2 window-queue watcher (`orkestr-v2-window-queue-watch`)

Files mirror their install paths under `/`. Until 2026-11-13 this watcher existed only on the host; the first commit
that added this folder is a byte-for-byte copy of the installed version (`.d/fc33f750…`). Nothing here is installed by CI;
a human installs it. Tests: `PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest tests.test_window_queue_watch` from the
repo root (no root, no host state).

The timer starts a fresh one-shot process every minute (`orkestr-v2-window-queue-watch.timer`), so no restart is
needed: the next run uses the new launcher.

## What changed (2026-12-05, slow reads and restarts mid-read)

- **Two more Core-restart shapes no longer fail the unit** (C-0393). `PeerError peer_proof_deadline_expired`: on a
  loaded host the read outlasts the peer's 5 s proof window (2026-12-04 04:21/04:23, 2026-12-05 10:07 CET).
  `FileNotFoundError` on a `/proc/<core pid>/` path: Core exited while the run read through it (2026-12-04 16:44).
  Both get the same treatment as `peer_binding_unavailable`: nothing is consumed, the next run re-reads, and only
  an outage longer than 15 minutes fails the unit. Any other `FileNotFoundError` still fails at once. Content
  address: `9614f629…` (the launcher names it).

## What changed (2026-11-26, results of an ended run)

- **Stale host-result withdrawals are one info line per run, not one alert each.** A host-tool result is handed back
  to the Deep run that requested it, and that run polls the result artifact itself; the handback only covers a run
  that ended before reading it. When the run is stopped while busy (an owner Stop, a release cut, a window deadline
  or a shutdown), the Stop holds every input queued before it, including that run's own waiting results. After the
  restart the dispatcher withdraws each one (`input_unavailable`), because a held input never runs and its fence
  names a cancelled run. On 2026-11-26 one release cut of one busy chat produced 117 such alerts in one minute, enough
  to trip the class escalation. The watcher now reads, read-only, whether each withdrawn host result is proven
  stale: its source run ended (`cancelled`, `succeeded` or `failed`), no run took the input, and either Core retired
  it as `source_superseded` or it is held by the Stop boundary of that same source run. Those are counted per source
  run and sent once as **"V2 internal results not handed back after their run ended"** with severity `info` (digest,
  never an alert, outside the `window-internal-input` class and its escalation), key
  `v2-window-queue-stale-run:<run>`. Everything else is unchanged: a timer occurrence, a result of a live run, one
  held by a different run's Stop, a deferral, or any Core read error still raises the per-input alert. Over
  2026-11-14..26 this turns 646 of 670 host-result alerts into 61 info lines. Content address: `6ec8deee…`.

## What changed (2026-12-02, results their run already read)

- **A withdrawn handback of a result its own run read is no event.** Every host-tool result is also queued as a
  handback, the fallback for a run that ends before its host tool returns the result. When the provider of the
  result's source run reported new progress after the result arrived and the run then finished normally
  (`succeeded`), and the result artifact names that run as the one that requested the operation (a re-handed
  `-hop<n>` result names a successor and never qualifies), the withdrawn handback is recorded as seen without any
  notification. Terminal evidence alone is not
  enough (Core can accept a completion the provider finished before the result arrived). A cancelled or failed
  source run, no later progress, a deferral, or any read error keeps the existing alert or info line. On 2026-12-02
  one 4-hour window produced 45 such withdrawals (C-0775). Content address: `6ae8cff0…` (the launcher names it).

## What changed (2026-11-21, successor hops)

- **A re-handed host result keeps its proof.** The host-tools broker hands a result whose turn was superseded to
  the chat's current successor, and again (at most 3 hops) when that one is superseded too. Each later hop has its
  own input key, `automatic-host-result-<operation>-hop<n>`. `callback_evidence.callback_operation` strips that
  suffix, so such an input is proven against the same operation, artifact and registered text instead of failing
  `operation_shape`. Content address of this version: `3df2274c…` (the launcher names it).

## What changed (2026-11-13, alert flood)

- **Internal inputs go to the daily digest.** The watcher reads the Core input behind each withdrawn or deferred
  queue event (`events` -> `messages`, `message_authors`; read-only, indexed, bounded). Host-tool results
  (`automatic-host-result-*`), timer occurrences (`timer:*`), agent-written (`v1_agent`) and unattributed inputs are
  posted as **"V2 internal input not processed"**, which the alert class `window-internal-input` in
  `ops/owner-alerts-20261110/etc/orkestr-notify/alert-classes.json` routes to the digest (ids masked, repeats
  coalesced, one immediate escalation at 30 per hour, then quiet for 6 h). From 2026-11-11 to 2026-11-13, all 281
  "Input processing is unconfirmed" alerts were inputs of this kind.
- **A person's input still alerts at once.** Inputs written by `owner`, `member`, `v1_owner` or `v1_external` keep
  "Input processing is unconfirmed" (immediate). Unknown authors, a missing Core row, or a failed read also stay
  immediate, so a gap in classification never hides an alert.
- **A Core restart no longer fails the unit.** A release restarts Core, so the peer is briefly unavailable
  (`PeerError peer_binding_unavailable`), and each restart used to fire "Monitor orkestr-v2-window-queue-watch is
  failing". Now the watcher records `peer_unavailable_since` in its state, changes nothing else (the journal cursor
  stays, so the next run re-reads everything), and exits 0. It fails only when the peer stays unavailable for more
  than 15 minutes, or on any other error, or on the very first run.

## Install (as root, from a checkout of the merged commit; back up first)

```sh
S=ops/window-queue-watch
SRC=$S/usr/local/libexec/orkestr-v2-window-queue-watch.d/src
ID=$(cd $SRC && sha256sum callback_evidence.py handback_audit.py queue_observation.py retained_core.py \
       settlement_store.py window_queue_watch.py | sha256sum | cut -d' ' -f1)
grep -q "$ID" $S/usr/local/libexec/orkestr-v2-window-queue-watch || { echo "launcher does not name $ID"; exit 1; }
B=bak-pre-transient-peer-20261205
cp -p /usr/local/libexec/orkestr-v2-window-queue-watch /usr/local/libexec/orkestr-v2-window-queue-watch.$B
cp -p /etc/orkestr-notify/alert-classes.json /etc/orkestr-notify/alert-classes.json.$B
cp -p /var/lib/orkestr-v2-window-queue-watch/state.json /var/lib/orkestr-v2-window-queue-watch/state.json.$B

# 1. The alert class first, so the first internal alert already goes to the digest.
install -o root -g root -m 0600 ops/owner-alerts-20261110/etc/orkestr-notify/alert-classes.json \
  /etc/orkestr-notify/alert-classes.json

# 2. New content-addressed module directory beside the old one (kept for rollback).
D=/usr/local/libexec/orkestr-v2-window-queue-watch.d/$ID
install -d -o root -g root -m 0755 $D
install -o root -g root -m 0444 $SRC/*.py $D/
chmod 0555 $D

# 3. Atomic launcher switch.
install -o root -g root -m 0755 $S/usr/local/libexec/orkestr-v2-window-queue-watch \
  /usr/local/libexec/.orkestr-v2-window-queue-watch.new
mv -f /usr/local/libexec/.orkestr-v2-window-queue-watch.new /usr/local/libexec/orkestr-v2-window-queue-watch
```

Rollback: `mv -f /usr/local/libexec/orkestr-v2-window-queue-watch.$B /usr/local/libexec/orkestr-v2-window-queue-watch`
(and the classes file the same way). The state file format only gains the optional `peer_unavailable_since` key,
which the old version ignores.

## Verify

- `systemctl start orkestr-v2-window-queue-watch.service; journalctl -u orkestr-v2-window-queue-watch -n 5` shows
  `{"notifications_enqueued": N}` and exit 0.
- `grep '"V2 internal input not processed"' /var/lib/orkestr-notify/log.jsonl | tail -3`: new internal items show
  `"route": "digest"` and `"alert_class": "window-internal-input"`.
- `orkestr-case digest --show` lists them as one counted item.
