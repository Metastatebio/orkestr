# local-install

## Purpose

Unprivileged launcher and installer helpers for the directory package: explicit homes and ports, install state and recovery.

## Entry points

- `launcher.py`, `helper.py`
- `install_state.py`, `recovery.py`
- `launch.sh`, `preflight.sh`, `smoke.sh`

## Depends on / used by

Depends on: Python standard library. Used by: `packaging/package.py`.

## Invariants

- Runs unprivileged; every home and port is explicit.
- Install state changes are locked and recoverable.

## How to test

`python3 -I -S -B -m unittest discover -s local-install/tests`
