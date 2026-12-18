# acceptance

## Purpose

Black-box acceptance harnesses run against a built candidate: Rust fixture checks, Python release-readiness and qualification scripts, and the managed-browser suites.

## Entry points

- `release_readiness.py`, `production_slice.py`
- `browser/runner.mjs`
- `fixture_*.rs`

## Depends on / used by

Depends on: built server and UI, `fixtures/`. Used by: the release train and CI.

## Invariants

- Harnesses never touch production services or existing browser profiles.
- Evidence records exact source commits and hashes.

## How to test

`python3 -I -S -B -m unittest discover -s acceptance -p 'test_*.py'`; browser suites: see `acceptance/browser/README.md`
