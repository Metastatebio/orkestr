# migration

## Purpose

`thread_timers.py` moves a conversation's timers. A private host helper still installs these four files.

## Entry points

- `thread_timers.py`, with `timer_moves.py`, `calendar_convert.py` and `v2_client.py`

## Depends on / used by

Depends on: `compat/`. Used by: a private host helper.

## Invariants

- Nothing is written without `--apply` or the digest from the plan.

## How to test

`python3 -I -S -B tests/run_adapter_tests.py migration/tests`

`--credentials-file` takes a private 0600 `{service_token}` file. It also needs `--expected-owner`,
`--expected-source`, `--peer-descriptor`, a loopback `--v2-url` and the public `--origin`. See
[credential lifecycle](../docs/v2/owner-credential-lifecycle.md).
