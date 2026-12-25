# Contributing to Orkestr

Open pull requests against `integration`. Say what changes for the user and which
checks you ran. The [release train](../docs/release-train.md) takes an exact commit
from `integration` to `prod`, and moves `main` after production acceptance.

## Rules

- Core owns persistent state and business rules. Other parts use its versioned API.
- Keep credentials, customer data, browser profiles and runtime state out of the
  repository. Use synthetic fixtures. Do not test with real accounts or active chats.
- Delete what is no longer used. Git history is the archive.
- Comments and docs describe what is true now. Ticket numbers belong in commits and
  pull requests.
- The [architecture decisions](../docs/architecture/README.md) explain where code belongs.

## Checks

Run commands from the repository root. The README of each folder names its own tests.
CI runs the full suites. On a shared host, use its build wrapper and check only the
crates you changed.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace
cargo test --locked -p <crate>
python3 -I -S -B tests/run_adapter_tests.py
```

Workflow and browser checks need Node 22:

```sh
npm ci --prefix ci/browser-dependencies --ignore-scripts
ln -s ci/browser-dependencies/node_modules node_modules
node scripts/security/workflow-policy.mjs
node --test tests/policy/*.test.mjs
```
