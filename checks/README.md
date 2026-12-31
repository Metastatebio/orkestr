# checks

What CI runs across several parts. Tests of one part are beside its code.

- `browser/`: runs the built web app in Chrome against synthetic data, one folder per topic. `mocks/` has the synthetic services.
- `tests/`: starts real programs together, see its README.
- `ci/`: size limits, file rules, test split and the pinned browser packages.
- `security/`: scans for secrets, dependencies and workflows.
- `acceptance/`: tests of the file rules.
- `fixtures/`: synthetic JSON samples for Rust and web tests. No customer data.
