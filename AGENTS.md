# Working in Orkestr

This is the public product repository. Keep credentials, private overlays,
customer data, browser profiles and runtime state outside the checkout.
Use synthetic fixtures and the credential broker for granted secrets.

Core and the web app are in `apps/`. Shared Rust crates are in `crates/`.
The Python broker and adapters are in `provider-broker/` and `compat/`.
Keep persistent product state and business rules in Core and use its versioned
API from other components. See [the architecture decisions](docs/architecture/).

Run Rust commands from the repository root. On a shared host, use its build
wrapper and check the affected crates. CI runs workspace tests, Clippy and
headless browser rendering. See [Contributing](CONTRIBUTING.md) for commands
and fixtures.

Target feature PRs at `integration`. The [release train](docs/release-train.md)
selects an exact commit on `prod` and advances `main` after production
acceptance. Keep real accounts and active chats outside ad hoc tests.
