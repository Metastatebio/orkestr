# scripts

- `security/`: dependency, secret and workflow checks. CI runs them, and they fail closed.
- `oss-boundary-check.mjs`: rejects secrets and private paths in the public tree.
- `sre/`: source handoff receipts that release qualification reads.
- `resource-lifecycle-watchdog.mjs`: memory and idle-desk policy, with its installer.

Test with `node --test tests/policy/*.test.mjs`, `node scripts/security/workflow-policy.mjs`
and `python3 -I -S -B -m unittest discover -s scripts/sre/tests`.
