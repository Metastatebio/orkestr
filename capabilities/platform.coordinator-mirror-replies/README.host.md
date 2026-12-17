# Coordinator session ↔ Orkestr chat

The owner's coordinator Claude Code session is attached to the "Orkestr Rust" chat
(V1 thread 88087678…, V2 conversation 8ee10aed…) with
`orkestr api-session bind --api-session-id <session uuid> --thread <thread>`.

- **Replies out:** `orkestr-coordinator-mirror-replies` is the session's Claude Code
  `Stop` hook (`~/.claude/settings.json`). It posts each turn's final reply once to the
  attached chat through `orkestr-coordinator-say --answer` (a V2 conversation post,
  delivered by the WhatsApp adapter). Its evidence ref is the reply's transcript log cursor
  (`path:line`). It also dedupes by transcript entry uuid (`/var/lib/orkestr-coordinator/mirrored-replies.txt`).
- **Old hook:** `orkestr-coordinator-mirror-questions` (❓ lines only) is now a wrapper for the
  reply hook, because running sessions captured that hook path at startup.
- **Messages in:** while attached, the session watches the conversation's owner messages
  and refreshes `/var/lib/orkestr-coordinator/coordinator-attached.json` (`live_until`).
  The chat rules tell the chat's own agent to reply `NO_REPLY` to Can's messages while
  `live_until` is in the future; it answers normally once the file goes stale.

Install: `install -o root -g root -m 755 ops/coordinator/orkestr-coordinator-mirror-{replies,questions} /usr/local/bin/`
