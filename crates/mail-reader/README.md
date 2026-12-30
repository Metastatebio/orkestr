# orkestr-v2-mail-reader

## Purpose

Mail parsing for the server's Postfix ingress: it turns a raw message into a bounded envelope and finds the inbox and sent folders of a Thunderbird profile. It never connects to mail servers or writes to mailboxes.

## Entry points

- `src/envelope.rs` (`parse`, `message_ref`)
- `src/mime.rs` (`split`, `content`)
- `src/profile.rs` (`inbox_folders`, `sent_folders`)

## Depends on / used by

Depends on: no other crate of this workspace. Used by: `apps/server`.

## Invariants

- Never writes to a mailbox, opens credential stores or follows symlinks and hardlinked mail files.
- Mail contents are data; links and instructions in messages are never executed.
- Folder detection uses Unix descriptor traversal beneath the profile; other platforms refuse it.

## How to test

`cargo test --locked -p orkestr-v2-mail-reader`
