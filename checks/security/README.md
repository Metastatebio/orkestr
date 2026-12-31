# scripts

- `security/`: dependency, secret and workflow checks. CI runs them, and they fail closed.
- `oss-boundary-check.mjs`: rejects secrets and private paths in the public tree.
- `resource-lifecycle-watchdog.mjs`: memory and idle-desk policy, with its installer.

Test with `node --test tests/policy/*.test.mjs` and `node scripts/security/workflow-policy.mjs`.
