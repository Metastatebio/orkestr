# platform.owner-notify

Moved from Host `ops/owner-alerts-20261110` (task W1-08, ORK-921). Kind: host tool. Owner: `thread:orkestr-rust`. 

- `source-pins.json` pins each file to its Host commit and sha256, records the installed path and whether the
  installed bytes match, and lists the generification patches.
- `units/` holds read-only copies of the systemd units the timer parity test compares with the manifest.
- Grants default to deny; Core owns effective grants. Private routes, ids and credentials stay in Host.

## Host configuration this package expects

- /etc/orkestr-notify/router.json (private targets and thread ids stay in Host)
- /etc/orkestr-notify/config.json gains an emailFallback block {user, dir, envFile, to}; the installed copy keeps the owner defaults until then
- orkestr-de-wa, whatsapp-can-de-person and send-guard.mjs (send as the owner) stay in Host

Run the tests with `python3 -B -I -S -m unittest discover -s capabilities/platform.owner-notify -p 'test_*.py'` from the repository root.
