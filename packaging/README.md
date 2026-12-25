# packaging

## Purpose

Builds and verifies release artifacts: directory package, OSS Docker image, desktop bundle, persistent service package and candidate acceptance.

## Entry points

- `package.py` (directory package) and `local/` (its launcher, install state and recovery)
- `oss/build.py`, `oss/compose.yaml`
- `candidate/package_candidate.py`
- `service/` (service package)

## Depends on / used by

Depends on: built binaries from `apps/`. Used by: CI release jobs and the release train.
A push to `integration` that changes this directory runs the image, browser and Rust workflows that release preparation requires for the exact source commit.
The W3 cut release (N′) uses the integration source marked by this update (2026-12-23).
The W3 attempt-6 cut release (N″, 2026-12-23) uses the integration source marked by this update and includes the leaf `--no-sandbox` fix ([#205](https://github.com/Metastatebio/orkestr/pull/205)).

## Invariants

- Assembles from existing binaries; never builds or downloads inside the package step.
- Candidate and package hashes are recorded with their source commit.

## How to test

`python3 -B -m unittest discover -s packaging/<subdir>/tests` (subdirs: `candidate`, `desktop`, `docker`, `local`, `oss`, `service`)
