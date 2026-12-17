# platform.manager-stall-sampler

Moved from Host `ops/diagnostics` (task W1-08, ORK-921). Kind: watcher. Owner: `thread:orkestr-rust`. Schedule `*:0/1`.

- `source-pins.json` pins each file to its Host commit and sha256, records the installed path and whether the
  installed bytes match, and lists the generification patches.
- `units/` holds read-only copies of the systemd units the timer parity test compares with the manifest.
- Grants default to deny; Core owns effective grants. Private routes, ids and credentials stay in Host.

## Host configuration this package expects

- The sampler has no installed unit; it is started by hand today. W1-09 decides the supervised schedule before enrolment.

Run the tests with `python3 -B -I -S -m unittest discover -s capabilities/platform.manager-stall-sampler -p 'test_*.py'` from the repository root.
