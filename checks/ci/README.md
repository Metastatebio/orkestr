# ci

## Purpose

Headless browser rendering suites for the UI, the pinned browser tooling and CI hygiene policy files.

## Entry points

- `headless-*.mjs` (one suite per UI area)
- `hygiene/` (placement map, allowlist, lint baseline)
- `browser-dependencies/` (pinned npm tooling)

## Depends on / used by

Depends on: built UI bundle, Node 22. Used by: `.github/workflows/`.

## Invariants

- The hygiene allowlist only shrinks.
- Browser tooling is installed pinned and without lifecycle scripts.

## Push path coverage

The browser workflow's push paths cover the same release-producer paths as the image and intake
workflows. A commit selected as an exact train source therefore has all required push runs,
including when it only changes `apps/provider-broker/` or `packaging/service/`.

## How to test

`npm ci --prefix checks/ci/browser-dependencies --ignore-scripts && node --test checks/ci/*.test.mjs`
