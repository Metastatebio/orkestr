# compat

## Purpose

Python transition adapters: the multi-chat WhatsApp adapter in `v1_runtime/`, the service client and operator alert client. They connect the old transport to Core through its API.

## Entry points

- `v1_runtime/` (adapter, see its README)
- `service_client.py`
- `operator_alerts_client.py`, `operator_alerts_notify.py`

## Depends on / used by

Depends on: Core HTTP API, Python standard library. Used by: host services (`packaging/`, `tools/operator-alerts/`).

## Invariants

- Adapters never produce replies on their own authority; Core owns state.
- Privileged service clients require the Root-owned peer descriptor ([service peer transport](../docs/v2/service-peer-transport.md)).

## How to test

`python3 -I -S -B tests/run_adapter_tests.py` and `python3 -I -S -B -m unittest discover -s compat/tests`. The operator alert client tests run with the alert tools: `python3 -I -S -B -m unittest discover -s tools/tests -p test_operator_alerts.py`
