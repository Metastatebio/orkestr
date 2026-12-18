# platform.window-queue-watch

Reports withdrawals, retained source run evidence and the Core handback verdict. Use `watch --event ID` for one retained queue event. Callback evidence is required to settle a warning.

Scheduled dispatch reconciles the read-only `/areas/window-evidence/snapshot.json`
published by Host. The snapshot binds one bounded journal batch and its callback
and successor proof to the watcher's current checkpoint. The watcher writes
settlement evidence and episode state under `/state` and submits notices through
the reviewed owner router ingress.

Core diagnostics require the attested socket and invocation read credential.
The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
