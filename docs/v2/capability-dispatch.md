# Private capability dispatch

Production dispatch remains disabled. Core's dispatch marker and the broker's
`CoreHttp.DISPATCH_VERSION` are unset. Tests explicitly select a version. The
private registry socket's existing enable guard still applies. The regular
HTTP listener never accepts dispatch requests or capability read credentials.

The broker verifies the Core UID before sending any credentials. Core accepts
the start and settle routes only from the Root peer of its private Unix
listener. Each request carries exactly one agent timer grant and one
`x-orkestr-capability-broker` header. The agent timer grant is revalidated at
start. The broker bearer comes from systemd's Root manager credential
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
reviewed schema path and its digest, and the argument digest. Exact replay
returns the existing receipt and no credentials. Pending dispatch receipts
cannot expire into terminal outcomes without a stop attestation.

The broker persists its intent before contacting Core, then arms an
independent systemd deadline timer before admission. The guard removes the
admission gate and uses cgroup v2's `cgroup.kill` before the receipt deadline.
On restart the broker closes admission, confirms the exact unit has no job or
processes, then settles the original receipt with its original authorization.
Receipt-specific settlement can still succeed following grant or broker
rotation. Only Root can read the original credentials kept with the pending
journal entry. Cleanup waits for the cgroup confirmation, and uncertain work
is never resubmitted for execution.

Root runner configuration specifies the Core read socket UID and GID.
Read-bearing runners use a private network namespace, a separate dynamic UID,
no external area mounts and a single protected Core socket bind. Core mints
the short-lived read token in the receipt transaction and the broker writes
it to a private per-invocation file for `LoadCredential=core-read`. The
watcher and Deep clients verify the Core UID on that socket before sending
the token. No credential value is part of argv, environment or audit.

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
