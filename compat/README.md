# compat

## Purpose

Python service client and operator alert client, plus the shared service-peer runtime namespace in `v1_runtime/` (`rust_client.py`, `service_peer.py`, `service_session_cache.py`, `provision_service_credential.py`, `instructions.py`, `internal_context.py`). The multi-chat WhatsApp adapter that used to live there was retired by W3-09 (ORK-921); WhatsApp now runs through `transports/whatsapp-web` and Core ingress/egress.

## Entry points

- `v1_runtime/` (shared service-peer modules only; the adapter is retired)
- `service_client.py`
- `operator_alerts_client.py`, `operator_alerts_notify.py`

## Depends on / used by

Depends on: Core HTTP API, Python standard library. Used by: host services (`packaging/`, `tools/operator-alerts/`).

## Invariants

- Clients never produce replies on their own authority; Core owns state.
- Privileged service clients require the Root-owned peer descriptor (`SERVICE_PEER.md`).

## How to test

`python3 -I -S -B tests/run_adapter_tests.py` and `python3 -I -S -B -m unittest discover -s compat/tests`
