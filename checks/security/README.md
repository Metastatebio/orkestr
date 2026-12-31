# security

Scans for secrets, vulnerable dependencies and unsafe workflows. CI runs them, and they fail closed.
A pull request is checked with the scanner of its base commit, never with its own.

- `secret-scan.mjs`: secrets in new commits, with `gitleaks.toml` and the reviewed findings.
- `dependency-*.mjs`, `cargo-*.mjs`: known vulnerabilities in npm and Cargo lock files.
- `workflow-policy.mjs`: what a GitHub workflow may do.
- `oss-boundary-check.mjs`: rejects secrets and private paths in the public tree.

Test with `node --test checks/tests/policy/*.test.mjs`.
