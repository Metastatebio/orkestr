# Private capability dispatch

Production dispatch remains disabled. Core's dispatch marker and the broker's
`CoreHttp.DISPATCH_VERSION` are unset. Tests explicitly select a version. The
private registry socket's existing enable guard still applies. The regular
HTTP listener never accepts dispatch requests or capability read credentials.

The broker verifies the Core UID before sending any credentials. Core serves
start, settle and abandon only to Root peers of its private Unix listener.
Start and watcher claims require exactly one agent timer grant and one
`x-orkestr-capability-broker` header. Core validates the current grant and
broker policy at admission. The broker bearer comes from systemd's Root manager credential
`capability-dispatch-broker`. Core's Root-owned `dispatch-brokers.json` contains
the deployment UUID and scoped broker UUIDs, owner UUIDs, purpose
`capability-dispatch-v1`, revocation status and SHA-256 digests of
`orkestr-capability-dispatch-broker-v1:<bearer>`. Policy and accepted release
publication must hold the exclusive `.dispatch-update.lock` lock. The broker
does not publish either record.

Core records the canonical Deep run and exact fence attested through the
provider's Root launch context. Watchers use the active durable timer claim,
its activation and attempt. The policy's optional watcher bindings pin the
owner, conversation, capability ID and version, reviewed executable name and
durable runner target. The runner currently supports read-only watcher
payloads. For either path Core checks the chat and agent grant generations,
current healthy install and accepted package/payload evidence. Deep binds the
reviewed schema path and the argument digest. For each host tool operation,
the protected current entry in `accepted-releases.json` publishes
`schema_sha256`, a map from the reviewed input schema path to its SHA-256 from
the verified artifact. Core matches the requested value to that map and
checks the reviewed path. Exact replay returns the existing receipt without
issuing credentials or extending the deadline.

The broker persists its intent before contacting Core, then arms an
independent systemd deadline timer before admission. The guard removes the
admission gate and uses cgroup v2's `cgroup.kill` before the receipt deadline.
On restart the broker closes admission and confirms the exact unit has no job
or processes before settling. The Root-private journal contains a random
per-invocation recovery token until Core replies with its receipt-specific
settle token. Core records the hashes at admission. Either token goes only in
`x-orkestr-capability-settle-token`. The recovery token can cancel or time out
a receipt after a lost start response. Settlement uses the original
invocation scope and the binding in Core, so it survives broker policy,
deployment and grant rotation. If no receipt exists, Core stores a durable
marker in the same writer transaction and refuses any later start for that
invocation. The broker prunes the journal entry and sandbox after explicit
acknowledgment. Pending recovery scans process at most 16 entries per pass.

Core raises an operator alert for a running receipt more than 60 seconds
past its deadline. The alert includes the invocation and original deployment
UUIDs for recovery. The receipt continues fencing retirement, rollback and
any watcher attempt until it is settled or abandoned. Either action resolves
the alert.

To abandon an overdue receipt, configure the optional Ed25519
`abandon_public_key` as 64 hex characters in Root-owned
`dispatch-brokers.json`. Send an envelope with string fields `payload` and
`signature` to `POST /internal/v1/capability-dispatch/abandon` as Root. The
signature is hex Ed25519 over the UTF-8 bytes of
`orkestr-capability-dispatch-abandon-v1`, a newline and the exact payload
string. That string is a JSON object with `invocation`, the receipt's
original `deployment`, `expires_at_ms` in the next five minutes and
`evidence`. Use `{"kind":"changed_boot","boot_id":"<current boot UUID>"}`
when the host has rebooted since admission. On the same boot, use
`{"kind":"stopped","stop":{...}}`, with the exact service name, current boot
UUID, observation timestamp in milliseconds, closed admission and an empty
cgroup. Core checks the boot UUID against the local kernel. Verified
abandonment records a timed-out outcome and the signed evidence in the
receipt.

Root runner configuration specifies the Core read socket UID and GID.
Read-bearing runners use a private network namespace, a separate dynamic UID,
no external area mounts and a single protected Core socket bind. Core mints
the short-lived read token in the receipt transaction and the broker writes
it to a private per-invocation file for `LoadCredential=core-read`. The
lab probe checks Core's peer UID on that socket before sending the token.
Watcher and Deep payloads must perform the same check using
`ORKESTR_CORE_READ_UID`. No credential value is part of argv, environment or audit.

Other reviewed secret names request one record each from the Root credential
service. The broker requires a protected Unix seqpacket socket and
authenticates its Root peer before sending the invocation, owner/chat/run,
unit, capability/version/operation, name and deadline. The provider must
authenticate its Root caller and authorize that exact request using its
deployment policy. It returns one bounded record of credential bytes or an
empty refusal. The broker supplies systemd only with the pinned Root-private
regular file for that named credential. The original socket is never used as
a systemd credential source.

Before changing either marker, qualify the host's provider and unit
configuration, accepted inventory publication, watcher bindings, and both
runner paths on the same candidate. This task does not select or install that
configuration.
