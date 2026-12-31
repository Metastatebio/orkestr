# checks

What CI runs across several parts. Tests of one part are beside its code.

- `tests/`: starts real programs together: Core, broker, sessions, timers.
- `ci/`: browser checks of the web app, size limits and the file rules.
- `security/`: scans for secrets, dependencies and workflows.
- `acceptance/`: tests of the file rules.
- `fixtures/`: synthetic JSON samples for Rust and web tests. No customer data.
