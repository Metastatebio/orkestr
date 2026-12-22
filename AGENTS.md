# Working in Orkestr

## Start here

1. Use the [code map index](docs/architecture/MAP.md) to find the area you need. Area pages list directories, purposes, declared owners, languages and file counts.
2. Read the [architecture decisions](docs/architecture/README.md) and the earlier [ADRs](docs/adr/).
3. Open the `README.md` of the directory you will change. Each has the same sections: Purpose, Entry points, Depends on / used by, Invariants, How to test.
4. Run the "How to test" command from that README before and after your change. Workspace-wide checks are in [Contributing](CONTRIBUTING.md); adapter tests run with `python3 -I -S -B tests/run_adapter_tests.py`.

Conventions:

- Describe the current purpose in docstrings, comments and READMEs. Do not record history there.
- Put ticket references in commit messages and PR descriptions, not in code or docs.
- A new top-level, `core/*`, `core/crates/*` or `apps/*` directory needs a README with the five sections.
  `python3 -I -S -B tools/check_readmes.py` checks this, and
  `python3 -I -S -B tools/gen_code_map.py` regenerates the index and the pages in
  `docs/architecture/map/`. Stage source additions and removals before regenerating,
  then stage any map changes. CI checks the index and every area page.

This is the public product repository. Keep credentials, private overlays,
customer data, browser profiles and runtime state outside the checkout.
Use synthetic fixtures and the credential broker for granted secrets.

The Rust Core workspace is in `core/`: the server in `core/server/`, the contracts in
`core/contracts/` and the shared crates in `core/crates/`. The web app is in `apps/ui/`.
The Python broker and adapters are in `provider-broker/` and `compat/`.
Keep persistent product state and business rules in Core and use its versioned
API from other components. See [the architecture decisions](docs/architecture/).

Run Rust commands from the repository root with `--manifest-path core/Cargo.toml`,
or from `core/`. On a shared host, use its build wrapper and check the affected crates. CI runs workspace tests, Clippy and
headless browser rendering. See [Contributing](CONTRIBUTING.md) for commands
and fixtures.

Target feature PRs at `integration`. The [release train](docs/release-train.md)
selects an exact commit on `prod` and advances `main` after production
acceptance. Keep real accounts and active chats outside ad hoc tests.
