# tests

## Purpose

Cross-component Python tests (execution, identity, intake, boundaries), policy tests in Node and contract fixtures.

## Entry points

- `run_adapter_tests.py` (adapter runner)
- `check_boundaries.py`
- `contracts/`, `capabilities/`, `policy/`

## Depends on / used by

Depends on: Python standard library, Node 22. Used by: CI.

## Invariants

- Crate dependency boundaries stay enforced.
- Tests use synthetic fixtures and isolated state.

## How to test

`python3 tests/check_boundaries.py` and `python3 -I -S -B -m unittest discover -s tests`
