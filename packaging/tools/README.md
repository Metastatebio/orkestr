# tools

## Purpose

Command line tools for agents and operators on a host: desktop control, timers, alerts and the ledger tools.

## Entry points

- `agent_timer.py`, `desktop_*.py`
- `orkestr_cli.py` (the thin `orkestr` command; one switch per Core surface)
- `native_attach.py` (with `native_attach_session.py`, `native_attach_chat.py`, `native_attach_hold.py`): the owner's terminal attach to a conversation's native session, owner chat and read-only watch
- `operator-alerts/` (sends alerts to the Inbox, with its systemd units; install it with `service-client/` beside it)
- `service-client/` (one checked request to Core with a service key)
- `host-watchdog/` (memory and idle desktop policy, with its installer)

## Depends on / used by

Depends on: Python standard library, Core API for runtime tools. Used by: CI and host services.

## Invariants

- Hygiene scanner semantics change only via reviewed policy.
- Scripts take explicit paths and keep secrets off argv.

## How to test

`python3 -B -I -S -m unittest discover -s packaging/tools/tests`
