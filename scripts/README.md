# scripts

## Purpose

Release, deploy, security and SRE scripts (Node and Python) invoked by CI and operators.

## Entry points

- `install.sh`, `uninstall.sh`
- `security/` (policy, advisories, secret scan)
- `sre/`
- `release-regression.mjs`, `oss-boundary-check.mjs`

## Depends on / used by

Depends on: Node 22, Python standard library. Used by: `.github/workflows/`, operators.

## Invariants

- Security policy scripts fail closed.
- No secrets in arguments or logs.

## How to test

`node --test tests/policy/*.test.mjs` and `node scripts/security/workflow-policy.mjs`
