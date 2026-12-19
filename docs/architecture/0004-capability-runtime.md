# ADR 0004 — Capability runtime

## Status

Accepted 2026-12-17

## Context

V2 already has durable timers, an alerts API and broker code for advertising
managed tools. Capabilities need one runtime path per kind so grants, health
and audit data stay current as a version changes. See
[agent timers](../v2/agent-timers.md) and [operator alerts](../v2/operator-alerts.md).

## Decision

Core owns the registry, grants, timers, event outbox and operator alerts.
Capabilities only use its versioned API and generated contracts. The train
installs packages and runs lifecycle checks, while the package manager places
files and records the installed version.

### Host tools

The broker exposes one MCP tool family per chat session,
`orkestr_capability.{list,describe,call}`. The chat identity comes from a
Core-issued launch context. The broker filters both discovery and invocation
by the chat's current grants, validates arguments against the operation
schema and requires an active registered version that matches the installed
package. Chat identity is outside model-supplied arguments.

Tools run with only their reviewed permissions and the credentials they need.
Host runners use dedicated service identities and systemd hardening. Keep
direct host execution for audited administrative break-glass use. Ordinary
invocations use the broker.

### Watchers and hooks

Watchers use Core durable timers with declared overlap, retry and deadline
policy. Results update the registry and go through the Core operator-alerts API
when the configured alert route calls for it. Each schedule can be inspected
and disabled through its capability.

Hooks consume typed events from the Core outbox, such as `run.finished`,
`timer.fired` and `capability.state_changed`. Delivery is at least once.
Each subscription has a durable cursor. The event ID is the idempotency key.
Bound handler runs with a timeout, retry with backoff and raise an alert for
exhausted deliveries in the dead-letter queue. A temporary watcher may bridge
a missing event until the Core producer is reliable.

### Skills and visibility

Generate the Codex and Claude session configuration from the chat's grants.
Load each granted capability's `SKILL.md` and any applicable agent-session
hooks. Core events drive system hooks. Generated skills replace
`host-tools.md`, manually synchronized skills and hash-pinned tool rules.

The web app and `/caps` display capability kind, version, lifecycle state,
owner, health and last run. They show grants and status within the viewer's
scope. Link failures to their alert cases so the owning thread can investigate.

## Alternatives considered

- Keep direct script calls and path-and-hash rules. Every tool update would
  continue to require edits to rules and tool lists.
- Use one systemd timer or poller per capability. Schedules and failures would
  stay split across host services and the product.
- Use provider session hooks for system events. They only run while the
  provider session is active, so Core events need their own durable delivery.

## Consequences

Callers use a stable capability ID and operation as package versions change.
Hook authors must tolerate replay. Compare alerts and effects on isolated
fixtures before replacing legacy capabilities. For the host capability cut,
replace the qualified wrappers and activate the generated grants and schedules
in one release for all eligible chats.

## How we check it

- Test that an ungranted, revoked or disabled capability is neither listed
  nor callable. Exercise forged chat arguments and confirm they cannot
  change the invocation identity.
- Restart Core in an isolated test with a pending watcher and hook. Verify
  timer recovery, hook replay without duplicate effects, and an alert on
  exhausted delivery. Verify health and last run in both read surfaces.
- In the cut rehearsal, exercise the same synthetic inputs across both routes
  and check effect uniqueness before and after route reversal. Accept the live
  release with one check in the dedicated test chat.

## Registry lifecycle authority

The browser can propose versions, manage chat grants, disable a version and
nominate it for retirement. The release train submits governed lifecycle
actions to `POST /api/v2/capabilities/train/lifecycle`.

Core reads issuer trust from the root-owned host record
`/etc/orkestr/capability-governance/issuers.json`. The train policy publisher
requires increasing revisions and retains revoked key IDs across package
selection and rollback. Key IDs are SHA-256 digests of the lowercase
hexadecimal Ed25519 public keys. The policy sets the deployment audience,
GitHub repository and public keys for the train, independent reviewer,
coordinator and owner. Each issuer retains its private key.

Each issuer signs the UTF-8 bytes of
`orkestr-capability-action-v1/<role>\n<payload>` and supplies its hex
signature. The JSON string `payload` binds the issuer policy revision, owner,
capability ID, version, latest audit sequence, action and expiration. Core
accepts up to five minutes of remaining validity. The train signs every
request. For reviews, Core resolves the merged PR against the repository's
`integration` branch and verifies all currently required ruleset checks on
the exact merge SHA, including the required GitHub App where configured.
The independent reviewer signs each review. T1 also requires the coordinator
record, and T2 requires the owner's signed approval. Core retains the validated
action fields, the original payload's SHA-256 and only the signatures it verified.

The protected train publishes verified package membership for the current and
previous accepted locks from its durable acceptance state. Core checks that
membership on install and rollback. During rollback, the train disables and
drains the current version. After restoring the previous accepted lock and any
managed state, the train submits the signed action once maintenance admission
opens. Core requires the restored package to match the recorded predecessor
and to occur in the previous accepted lock. It requires a fresh probe for
executable capabilities and reactivates the predecessor with chat grants
closed. Reapplying the displaced version requires the same reviewed package
bytes under the accepted lock and fresh health evidence before activation.

Every Product release installs its own capability packages. The release
producer stamps each package as `<major>.<minor>.<patch * 1000000 + sequence>`,
where the sequence counts the commits reachable from the release source. Core's
semantic-version ordering therefore sees each release as strictly newer. For
each settled capability the train proposes the candidate package's
`orkestr.json` and reviews it with the release commit as `source_commit`. It then
installs the candidate lock's package evidence, reports a fresh healthy probe,
activates the version and issues its chat grants again. Install replaces a
running predecessor without a prior disable. Core drains the predecessor, keeps
it disabled as the rollback target and answers
`409 capability_invocations_pending` while one of its invocations settles; the
train retries. A lower version is refused with
`409 capability_version_downgrade`. To roll a release back, the train disables
the new version and restores the predecessor with the signed rollback action.

Core stores `approved_permissions_sha256` with each owner approval. It is the
SHA-256 of compact JSON with sorted keys and sorted unique values:
`{"grants":[chat scopes],"kind":kind,"operations":{name:[permissions]},"owner":thread,"permissions":[...],"secrets":[...],"state":null|{"backup":bool},"subscribes":[hook events]}`.
A T2 review without an owner approval keeps the predecessor's approval only
when the new manifest has the same digest and the predecessor is installed or
active, not disabled and not nominated for retirement. The review still needs
the coordinator. Core records a fresh approval's owner key ID and, for a
carried approval, `owner_approval_carried_from` with the audit sequence and
owner key ID of the original owner-signed review. A rotated or revoked owner
key ends the carry. Any change to the covered scope needs a new owner
signature.

An upgrade review that keeps its predecessor's approved scope can replace the
online independent and coordinator signatures with a release statement. The
train still signs the action. The independent reviewer and the coordinator each
sign `orkestr-capability-release-v1/<role>\n<statement>`, where the statement
is JSON with `audience`, `issuer_policy_revision`, `source_commit` (the Product
release commit), `ops_head` (the Host operations commit), `release_lock_sha256`,
`signed_at_ms` (within the last 24 hours, at most one minute ahead),
`expires_at_ms` (at most 24 hours after signing) and `capabilities`:
`[{id, version, manifest_sha256, package_manifest_sha256, approved_permissions_sha256}]`. Core verifies
both signatures with the issuer keys and requires an unexpired statement for
the issuer policy's audience and revision. It must list this capability's ID
and version exactly once, with Core's SHA-256 of the full proposed manifest
(grant overlay applied) and its scope digest, and match the review's source
commit. Core accepts it only when the owner approval carries forward, records
the statement text in the review, and requires its release lock at install. Reviews
that need a fresh owner approval keep the online signatures. The train
overlays the predecessor's approved grant scope onto the packaged manifest
before it proposes the version. Core computes the digest from the proposed
manifest, so the overlay keeps the scope unchanged. The review then carries the
packaged `orkestr.json` as `package_manifest`. Core applies the proposed grant
scope to that file, requires the result to equal the proposed manifest and
records the file's SHA-256 as `package_manifest_sha256`, which install evidence
must name. Core refuses a repeated JSON key in a proposed or packaged manifest,
as the broker does, instead of keeping its last value.

For retirement, the train publishes the exact capability version's verified
teardown and state custody record. Core compares the signed retirement against
the published archive, restore and registration-release digests before
retiring the version. The custody record binds the current audit sequence.

A runner records a stable request UUID before dispatch, enforces the absolute
deadline returned by Core and treats a replay as a receipt lookup.

## MCP gateway discovery and runner custody

The sealed service selects `capability_gateway` with split service identities,
`managed_host`, `managed_operations` and the timer grant projection. The Root
broker derives the chat from the original authenticated native process and
reads only that chat's grant. Core serves this view on the 0600
`capability-registry.sock` under its private data directory. Core requires a
Root peer and one conversation grant. The broker checks Core's authority UID
before sending the grant. The public status, view and `/caps` routes require
the owner browser session, including on deployments that share a timer grant
directory. The same routes on the private socket serve the broker scope.

The train inventory format is `orkestr-installed-capabilities-v2`.
The train's protected `accepted-releases.json` publishes `payload_sha256` and
`schema_sha256` alongside the verified capability artifact's `sha256` and
`source_sha`. The latter map is keyed by the package-relative input schema
paths declared in the reviewed operations and hashes their exact artifact
bytes. Core matches the Deep request's schema path and digest against the
current accepted entry. The train takes the dispatch evidence from the
verified Debian package and publishes it under `.dispatch-update.lock`.
The Product packager derives the payload
digest from the descriptor in the verified artifact. It hashes compact UTF-8
JSON with sorted keys, containing `id`, `version`, `permissions`, `secrets`,
`state`, `operations` and `files`. Each file maps its relative path to
`sha256` and `executable`. The descriptor includes `orkestr.json`, whose
exact bytes are Core's normalized reviewed manifest and match
`manifest_sha256`. The runner checks the installed inventory against this
membership record and checks its permissions, operations and state against
the reviewed manifest. The private invocation root contains only verified
copies of descriptor files.
The package includes the interpreter and libraries it requires. The runner
adds private temporary filesystems, minimal devices and only the explicitly
mounted area directories.

Runner `areas` map permission labels to literal host directory paths. The
runner pins those directories before launch and mounts them non-recursively
under `/areas/<label>`. Declared private state mounts at `/state`. Egress or
persistent writes require a dedicated service identity named `orkestr-cap-…`.
For egress, each label maps one literal IP address and one TCP port. The
broker installs the dedicated UID's default-deny nftables rules in one
transaction before submitting the unit. It retains the policy and invocation
root when a stop is unconfirmed. Settlement requires a completed stop and an
empty invocation cgroup. The Root audit records an unknown outcome when the
broker cannot establish those facts.

The sealed release selects dispatch version 1 explicitly alongside registry
lock operations. Core invocation authorization, scoped settlement, credential
delivery and recovery of unconfirmed units are part of the dispatch binding.
