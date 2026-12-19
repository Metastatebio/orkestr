# tools

## Purpose

Operator and CI helper scripts: hygiene scanner, README and code-map checks, desktop control, timers, alerts and the ledger tools.

## Entry points

- `ci_hygiene.py`, `ci_rust_module_size.py`, `gen_code_map.py`, `check_readmes.py`
- `agent_timer.py`, `desktop_*.py`
- `orkestr_cli.py` (the thin `orkestr` command; one switch per Core surface) and `v1_surface_probe.py` (HTTP and CLI contract probes for the public app, UI and CLI switch)
- `native_attach.py` (with `native_attach_session.py`, `native_attach_chat.py`, `native_attach_hold.py`): the owner's terminal attach to a conversation's native session, owner chat and read-only watch
- `operator-alerts/` (systemd units)

## Depends on / used by

Depends on: Python standard library, Core API for runtime tools. Used by: CI and host services.

## Invariants

- Hygiene scanner semantics change only via reviewed policy.
- Scripts take explicit paths and keep secrets off argv.

## How to test

`python3 -B -I -S -m unittest discover -s tools/tests`
