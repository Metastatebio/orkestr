# platform.chat-session-health

Reports failed-run streaks in Core input-event order for chats with retained
sessions. Failure evidence includes the latest qualifying input event and
last successful run. Run `bin/session-metadata` outside the watcher with the
reviewed Codex and Claude session roots. It publishes only native session IDs,
provider names, byte counts and evidence paths. Bind its single JSON output
as `chat-session-metadata/sessions.json` in the exact-file runner configuration.
The watcher joins the metadata to retained Core session bindings and reports
incomplete coverage.

The watcher preserves alert episodes in its capability state and advances
each episode on acceptance by the Host digest route. It reuses the saved
notice on retries. Use `bin/watch --observe` for the diagnostic projection.

Core access requires the attested local socket and invocation read credential.
The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
