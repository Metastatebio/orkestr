# platform.chat-session-health

Reports Core failed-run streaks for chats with retained sessions. Failure evidence includes the latest qualifying input event and last successful run. The watcher stats the exact native session files projected through `fs:read:chat-session-files`. Keep paths relative to each provider's legacy session root under `codex/` or `claude/` in the runner area. The report marks incomplete size coverage and identifies truncated streaks.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
