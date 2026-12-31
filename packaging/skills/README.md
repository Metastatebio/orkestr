# skills

## Purpose

Agent skills shipped with the product. Today: `orkestr-desktop`, which gives the owner a link to a desk and runs desk tools under a lease.

## Entry points

- `orkestr-desktop/SKILL.md`

## Depends on / used by

Depends on: the `orkestr` CLI on the agent's host. Used by: Codex agents of managed chats.

## Invariants

- Skills stay generic: no host paths or credentials.

## How to test

Compare the commands in `SKILL.md` with `orkestr --help` and `orkestr desk --help`.
