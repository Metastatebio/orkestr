# compat

## Purpose

Python clients that host tools use to call Core with a service key.

## Entry points

- `service_client.py`: one checked request to Core. It loads the four pinned files of `v1_runtime/`
  (`__init__.py`, `rust_client.py`, `service_peer.py`, `service_session_cache.py`).
- `operator_alerts_client.py`, `operator_alerts_import.py`, `operator_alerts_notify.py`: alerts for the Inbox.
- `v1_runtime/provision_service_credential.py`: creates a service key.

The folder name `v1_runtime` is history. Installed tools pin these paths, so they keep it for now.

## Depends on / used by

Depends on: Core HTTP API, Python standard library. Used by: `tools/`, `migration/v2_client.py` and private host tools.

## Invariants

- Core owns state; no client answers on its own authority.
- Service clients require the Root-owned peer descriptor (`SERVICE_PEER.md`).

## How to test

`python3 -I -S -B tests/run_adapter_tests.py` and `python3 -I -S -B -m unittest discover -s compat/tests`
