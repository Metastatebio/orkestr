# Contributing to Orkestr

Open pull requests against `integration`. Say what changes for the user and which
checks you ran. A release takes one exact commit from `integration`. `main` moves to
the same commit once it works in production.

## Rules

- Core owns persistent state and business rules. Other parts use its versioned API.
- Keep credentials, customer data, browser profiles and runtime state out of the
  repository. Use synthetic fixtures. Do not test with real accounts or active chats.
- Delete what is no longer used. Git history is the archive.
- Comments and docs describe what is true now. Ticket numbers belong in commits and
  pull requests.

## Where code belongs

| Language | For what | Where |
| --- | --- | --- |
| Rust | State, decisions and every text Orkestr writes; the web app | `apps/server`, `apps/ui`, `crates` |
| Python | Starting providers, packages and small command line tools | `apps/provider-broker`, `packaging`, `checks` |
| TypeScript | The WhatsApp connection only: it sends and receives, Core decides | `apps/whatsapp` |

Only Core opens its database. Other parts use the contracts in `crates/contracts`;
change the Rust contract first, then generate the schema and the bindings.
The setup of a particular host does not belong here.

## Checks

Run commands from the repository root. The README of each folder names its own tests.
CI runs the full suites. On a shared host, use its build wrapper and check only the
crates you changed.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace
cargo test --locked -p <crate>
python3 -I -S -B -m unittest discover -s packaging/tools/service-client/tests
```

Workflow and browser checks need Node 22:

```sh
npm ci --prefix checks/ci/browser-dependencies --ignore-scripts
ln -s checks/ci/browser-dependencies/node_modules node_modules
node checks/security/workflow-policy.mjs
node --test checks/tests/policy/*.test.mjs
```
