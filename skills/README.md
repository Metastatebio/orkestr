# skills

## Purpose

Agent skills shipped with the product. Today: `orkestr-desktop`, which handles mobile desktop access requests.

## Entry points

- `orkestr-desktop/SKILL.md`

## Depends on / used by

Depends on: the `orkestr` CLI on the agent's host. Used by: Codex agents of managed chats.

## Invariants

- Skills stay generic: no host paths or credentials.

## How to test

TODO: no automated test; review `SKILL.md` against the CLI manually
