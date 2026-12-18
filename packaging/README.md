# packaging

## Purpose

Builds and verifies release artifacts: directory package, OSS Docker image, desktop bundle, persistent service package and candidate acceptance.

## Entry points

- `package.py` (directory package)
- `oss/build.py`, `oss/compose.yaml`
- `candidate/package_candidate.py`
- `service/` (service package)

## Depends on / used by

Depends on: `local-install/`, built binaries from `apps/`. Used by: CI release jobs and the release train.

## Invariants

- Assembles from existing binaries; never builds or downloads inside the package step.
- Candidate and package hashes are recorded with their source commit.

## How to test

`python3 -I -S -B -m unittest discover -s packaging/<subdir>/tests` (subdirs: `candidate`, `desktop`, `docker`, `oss`, `service`)
