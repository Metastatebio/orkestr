# platform.latency-report

Reports 24 hours of coordinator answer timestamps and historical Core sequence anchors, grouped by conversation. Answer times prefer recorded delivery time and fall back to creation time. Transport latency requires verified intake and delivery evidence.

The watcher checks the same exact-file transport evidence as
`platform.delivery-slo`. It reports verified external receipt coverage
alongside the Core observations. Producing the daily report requires Core
attribution and admission to the scheduled owner-report route.

The release closure includes the adapter read-only connection helper at
`bin/v1_runtime/read_receipt_proofs.py` with its package initializer and
`read_receipt_transport.py`. The helper opens the exact evidence mount in
SQLite read-only mode.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)
