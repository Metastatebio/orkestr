# platform.delivery-slo

Reports a 24-hour Core coordinator-post observation and the current inbox and window queues. Historical posts carry a Core sequence anchor. Explicit coordinator-input keys require separate public-intake evidence before they can be paired.

The watcher also checks exact mounted adapter ledgers, V1 imports, relay
chunks and timer receipts under `/areas/delivery-evidence`. A Fast receipt
candidate still needs Core attribution to the originating Fast run. The
coverage counts summarize the external receipt join.

The runner supplies the paired Core executable's Store reader. Core's
capability read API supplies intake and run attribution. The Store reader
provides the external receipts from the same exact Host mounts for both
watchers. It checks mounted paths and inode identities and combines the main
file with committed WAL pages in an immutable SQLite view.

Each read spawns the paired executable with anonymous request and result
files in the runner's private tmpfs. The runner's syscall policy permits
file descriptors and process creation. The Store closes its connection and
releases the SQLite read locks before the watcher consumes the result, so
live checkpoints can run between reads.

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

Build `orkestr-v2-server` and point `ORKESTR_DELIVERY_EVIDENCE_SERVER` at the
built executable. The replay runs the reader unprivileged in a disposable
chroot.

```sh
sudo env ORKESTR_DELIVERY_EVIDENCE_SERVER="$ORKESTR_DELIVERY_EVIDENCE_SERVER" \
  python3 -I -S -B -m unittest discover -s capabilities/tests -p test_delivery_evidence_replay.py
```
