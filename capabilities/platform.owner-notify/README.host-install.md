# Owner-alert host tooling (ORK-755, ORK-754, ORK-491)

Files mirror their install paths under `/`. Nothing here is installed by CI; a human installs it.
Tests: `python3 -B -m unittest tests.test_owner_alerts_ops` from the repo root (needs `node`, no root, no host state).

## Install (as root; back up each live file first)

```sh
S=ops/owner-alerts-20261110
for f in usr/local/bin/orkestr-de-wa usr/local/bin/whatsapp-can-de-person usr/local/bin/orkestr-notify usr/local/sbin/orkestr-service-control-watch; do
  cp -p /$f /$f.bak-pre-ownerops-20261110; done

# ORK-755: guard (module + the two CLIs that send as the owner's personal account) and its audit log
install -d -o root -g root -m 0755 /usr/local/lib/orkestr-de-wa
install -o root -g root -m 0644 $S/usr/local/lib/orkestr-de-wa/send-guard.mjs /usr/local/lib/orkestr-de-wa/send-guard.mjs
install -o root -g root -m 0755 $S/usr/local/bin/orkestr-de-wa /usr/local/bin/orkestr-de-wa
install -o root -g root -m 0755 $S/usr/local/bin/whatsapp-can-de-person /usr/local/bin/whatsapp-can-de-person
install -o root -g orkestr -m 0660 /dev/null /var/log/orkestr-de-wa-guard.log
chattr +a /var/log/orkestr-de-wa-guard.log                                       # append-only; `chattr -a` to rotate

# ORK-754: alert classes + notify
install -o root -g root -m 0600 $S/etc/orkestr-notify/alert-classes.json /etc/orkestr-notify/alert-classes.json
install -o root -g root -m 0755 $S/usr/local/bin/orkestr-notify /usr/local/bin/orkestr-notify

# ORK-491: watcher (the timer starts a fresh process every minute; no restart needed)
install -o root -g root -m 0755 $S/usr/local/sbin/orkestr-service-control-watch /usr/local/sbin/orkestr-service-control-watch
```

No service is restarted: `orkestr-notify`,
`orkestr-de-wa` and the watcher are all one-shot processes that read their files on every start.

## Verify

- ORK-755: `orkestr-de-wa send <chat> "x"` as user orkestr exits 4 with a refusal and adds a `refused` line to
  `/var/log/orkestr-de-wa-guard.log`; `... --preview` prints the confirmation code and sends nothing. Use a canary/own chat only.
- ORK-491: `sudo env PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B /usr/local/sbin/orkestr-service-control-watch doctor` shows `source=deploy-train`
  for restarts inside a train run; `journalctl -u orkestr-service-control-watch` now says why on any non-zero exit.
- ORK-754 before/after, read-only, never prints post text:
  `sudo -n runuser -u orkestr-core -- python3 -I -S -B - --classes <copy of alert-classes.json readable by orkestr-core> --since-days 7 < tools/alert_class_report.py`

## What each part does

- ORK-755 `send-guard.mjs`: automated callers (stdin or stdout not a TTY) must pass `--owner-request "<the owner's request>"` and
  `--confirm-send <code>`; the code comes from `--preview` and binds account + chat + exact text. A person at a terminal types SEND.
  Every decision is logged (hash and length of the text, never the text). This is a speed bump with an audit trail, not a boundary:
  the bridge token is readable by user orkestr. A hard boundary needs the token behind a root-owned wrapper.
- ORK-754 `alert-classes.json`: warn alerts of listed classes go to the daily digest with ids/numbers masked (identical repeats coalesce
  into one counted item, one case per class); a class that recurs past a threshold sends ONE immediate escalation. crit, decisions
  (title ends with `?`), `--route` and `--report` never match a class.
- ORK-491: restarts of the V2 pilot/adapter inside a train run (window = run log name .. its mtime, +180 s) are attributed to the train;
  the watcher exits 0 after a delivered alert (it exited 2 deliberately, which fired OnFailure= "Monitor is failing" for each alert), and every
  other non-zero exit prints its reason. `SERVICE_CONTROL_WATCH_FAIL_ON_ALERT=1` restores exit 2.
