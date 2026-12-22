# Contributing to Orkestr

Open feature PRs against `integration` in
[Metastatebio/orkestr](https://github.com/Metastatebio/orkestr).
Describe the behavior change and the checks you ran. See the [architecture
decisions](docs/architecture/) and [security reporting policy](SECURITY.md).

Run Rust checks from the repository root using the pinned toolchain in
`rust-toolchain.toml`. The Cargo workspace is `core/`. On shared hosts, use the
authorized build wrapper.

```sh
cargo fmt --manifest-path core/Cargo.toml --all -- --check
cargo check --locked --workspace --manifest-path core/Cargo.toml
cargo test --locked --manifest-path core/Cargo.toml -p <crate>
```

Use Node 22 for workflow and UI tooling. This installs the pinned tooling
without lifecycle scripts and exposes it to the UI and test runners.

```sh
npm ci --prefix ci/browser-dependencies --ignore-scripts
ln -s ci/browser-dependencies/node_modules node_modules
node scripts/security/workflow-policy.mjs
node --test tests/policy/*.test.mjs
```

Run adapter tests from the checkout with `python3 -I -S -B tests/run_adapter_tests.py`.
Use synthetic fixtures for broker, adapter and acceptance tests. CI runs the
workspace and browser suites with isolated state. Release and deployment work
follows the [release train](docs/release-train.md).
