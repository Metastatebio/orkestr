# Tests of several programs together

They start real programs with synthetic data and no network. Most need a built
server and are started by the Rust tests in `apps/server/tests` or by
`.github/workflows/v2-rust.yml`.

- `owned/`: Core with one broker session it owns: start, steer, stop, recovery.
- `service_roles/`: Core with the session manager and its Deep, Fast and Claude roles.
- `separate_users/`: the installed package, with Core, manager and agents as different system users. Needs root.
- `process/`: single server processes: intake, execution, health.
- `contracts/`: JSON schemas and samples of the WhatsApp service.
- `policy/`: Node tests of the workflows and security scans: `node --test checks/tests/policy/*.test.mjs`.
