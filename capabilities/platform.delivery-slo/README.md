# platform.delivery-slo

Reports a 24-hour Core coordinator-post observation and the current inbox and window queues. Historical posts carry a Core sequence anchor. Explicit coordinator-input keys require separate public-intake evidence before they can be paired.

The watcher also checks exact mounted adapter ledgers, V1 imports, relay
chunks and timer receipts under `/areas/delivery-evidence`. A Fast receipt
candidate still needs Core attribution to the originating Fast run. The
coverage counts summarize the external receipt join.

The release closure includes the adapter read-only connection helper at
`bin/v1_runtime/read_receipt_proofs.py` with its package initializer and
`read_receipt_transport.py`. The helper opens the exact evidence mount in
SQLite read-only mode.

Core access requires the attested local socket and invocation read credential. The package is proposed and defaults to deny.

[Host parity and required interfaces](../source-maps/w1-11e.md)

The scheduled entry point reconciles incidents and recovery from exact V1,
adapter and relay evidence joined to scoped Core intake identities, run states
and coordinator posts. It records reports and incident state under `/state`.
The incident wake uses the enrolled `coordinator-wake` producer through the
owner notice socket. Bind `transport.sqlite3` and `monitor.json` in the
delivery-evidence area along with the other evidence files. The monitor
configuration supplies the retained activation timestamp and baseline digest.
It can include bot mentions, source grace and derived coordinator custody by
conversation and Core intake ID.
