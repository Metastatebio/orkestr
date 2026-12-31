# service-client

## Purpose

Python clients that host tools use to call Core with a service key.

## Entry points

- `service_client.py`: one checked request to Core. It loads the four pinned files of `runtime/`
  (`__init__.py`, `rust_client.py`, `service_peer.py`, `service_session_cache.py`).
- `runtime/provision_service_credential.py`: creates a service key.

Installed tools compare `service_client.py` and `provision_service_credential.py` byte by byte, also in
their comments. Change them only together with those tools.

## Depends on / used by

Depends on: Core HTTP API, Python standard library. Used by: `../operator-alerts` and private host tools.

## Invariants

- Core owns state; no client answers on its own authority.
- Service clients require the Root-owned peer descriptor (`SERVICE_PEER.md`).

## How to test

`python3 -I -S -B -m unittest discover -s packaging/tools/service-client/tests`
