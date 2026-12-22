# recipes

## Purpose

Declarative rule packs consumed by Core features. Today: the job-tracker mail classification rules.

## Entry points

- `job-tracker/rules.json`

## Depends on / used by

Depends on: nothing. Used by: `core/crates/mail-reader`.

## Invariants

- Rule pack schema `orkestr.jobmail-rules.v1` and its version string change together.

## How to test

`cargo test --locked -p orkestr-v2-mail-reader`
