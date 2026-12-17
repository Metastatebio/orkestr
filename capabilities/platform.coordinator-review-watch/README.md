# platform.coordinator-review-watch

Moved from Host `ops/codex-coordinator` (task W1-08, ORK-921). Kind: watcher. Owner: `thread:orkestr-rust`. Schedule `*:0/10`.

- `source-pins.json` pins each file to its Host commit and sha256, records the installed path and whether the
  installed bytes match, and lists the generification patches.
- `units/` holds read-only copies of the systemd units the timer parity test compares with the manifest.
- Grants default to deny; Core owns effective grants. Private routes, ids and credentials stay in Host.

## Payload retained in Host

review_watch.py loads the sibling coordinator.py at run time. coordinator.py carries the owner's thread, conversation and session ids, and the coordinator service has been inactive since the 2026-12-05 rollback. Targets name the old repository. Payload stays in Host until the coordinator decides the Codex coordinator's fate.

Run the tests with `python3 -B -I -S -m unittest discover -s capabilities/platform.coordinator-review-watch -p 'test_*.py'` from the repository root.
