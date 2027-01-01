# packaging

## Purpose

Builds and verifies release artifacts: directory package, OSS Docker image, desktop bundle and persistent service package.

## Entry points

- `package.py` (directory package) and `local/` (its launcher, install state and recovery)
- `oss/build.py`, `oss/compose.yaml`
- `candidate/receipt.py` (binds a server binary and a web build to one source commit)
- `service/` (service package)
- `tools/` (command line tools for agents and operators), `skills/` (agent skills)

## Depends on / used by

Depends on: built binaries from `apps/`. Used by: CI release jobs and the release train.
A push to the default branch that changes this directory runs the image, browser and Rust workflows that release preparation requires for the exact source commit.

## Invariants

- Assembles from existing binaries; never builds or downloads inside the package step.
- Candidate and package hashes are recorded with their source commit.

## How to test

`python3 -B -m unittest discover -s packaging/<subdir>/tests` (subdirs: `candidate`, `desktop`, `local`, `oss`, `service`)
