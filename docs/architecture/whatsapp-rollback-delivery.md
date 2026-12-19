# WhatsApp policy storage and rollback delivery proof

## Migration 0145 design for `owner_only_verified`

The adapter's `config.binding()` defaults `owner_only_verified` to `false` and
accepts only a JSON boolean. The binding is operator-managed and reloadable.
The Legacy finish helper reads WhatsApp group metadata, requires a valid,
nonempty group membership list and checks every member against configured owner
accounts, including the bot account where applicable. When it verifies the
check, it writes `owner_only_verified: true` and `participants: []`. The helper
reports a failed check or a membership discrepancy for operator review. Its
read-only Core counterpart reports `owner_only` from the leaf's metadata.
Neither an empty participant list nor an owner-only Fast reply policy is proof.

The pinned adapter's predicate in `compat/v1_runtime/registry.py` permits
owner-only output exactly when `owner_only_verified is True and not
participants`. All listed participants count, including `role: "none"`, which
does not produce an ingress alias. `Ledger.scrub` strips attachment markers in
both cases. Shared or unverified output scrubs server-local paths, including
post text. Verified owner-only output uses `neutralise_local_links` and its
normal attachment rules. Proactive work notices additionally require the
feature switch, an enabled binding, progress updates and Deep heartbeat. The
adapter rechecks this before each unsent part. Legacy's finish and timer-grant
reconciliation helpers and owner-desk grant tooling also use the verified,
empty-participant predicate for eligibility. Existing explicit timer and desk
authority stays in its own grant records.

Use the egress lane's proposed `whatsapp_egress_policies` in `0145`, after the
MCP OAuth migration `0144`. Add these fields to that policy design.

| Field | SQLite shape |
| --- | --- |
| `owner_only_verified` | `INTEGER NOT NULL DEFAULT 0 CHECK (owner_only_verified IN (0,1))` |
| `has_listed_participants` | `INTEGER NOT NULL DEFAULT 0 CHECK (has_listed_participants IN (0,1))` |

Use `binding_id` as the key. Bind the policy to the egress row's owner and
conversation and enforce that tuple during writes and reads. Keep the
monotonic policy revision. Enroll the two values in the same transaction as
binding ownership from the operator-reviewed adapter file. Validate strict
booleans and import the participant bit from the original full list. Include
both values in the reviewed selector digest. Missing policy is unverified.
Never infer the positive bit from old Core data, ingress aliases, successful
messages, or group creation. A newly provisioned chat starts unverified.

An authenticated operator can update the policy with an expected revision. A
positive attestation requires a successful, nonempty leaf metadata read bound
to the same active account and chat and the membership check above. Any listed
participant makes the effective predicate false. Match the adapter's manual
review semantics for a later mismatch. Report the discrepancy and leave the
stored attestation for the operator to resolve. Apply policy changes, effective
participant updates and revision invalidation together. On handback, restore
Legacy's verified state only from the same authoritative policy and reviewed
participant list, with a matching binding and revision. A missing or invalid
projection takes the shared rendering path.

The egress lane should select path scrubbing and work-notice admission from
this one predicate. Read it in the producer's transaction and fence the exact
policy revision at send reservation and before each sensitive part. If the
revision changes after enqueue, cancel affected unsent output or render it
again under the new revision. Quarantined or already attempted parts need
normal delivery reconciliation. Tests should cover missing/false/true,
`true` with `member` or `none`, a reload, a worker racing a revocation,
read-only metadata failure, old bindings, and policy round-trip on reversal.

## Whole-export delivery receipt for egress #78

The existing send journal can prove acceptance of individual parts. Egress
#78 can put multiple groups under an adapter export ID and `<id>#n`, with up to
nine parts per group. It commits groups independently. The set of observed
rows cannot distinguish a complete export from a crash before a trailing
group, an output intentionally containing zero parts, or an output that will
only be discovered by Legacy after restart. A provider ID alone identifies a
physical message and supplies no export-completion evidence.

A durable plan and a sealed cut inventory need a migration. Assign their
migration numbers with the egress lane. The data model is:

- **Export plan** keyed by account, binding, producer namespace and canonical
  adapter export ID. Retain the Legacy public thread and parent public message
  ID, exact Core binding generation, cut generation, source identity and
  revision, terminal kind, and the expected ordered effect list. Each slot
  names the group and part index, bound conversation and chat, canonical
  action digest and attachment/content identity. A typed zero-part plan is
  explicit `no_reply`, `superseded` or `suppressed` with its cause. Compare an
  existing plan byte-for-byte on retry. Version the canonical encoding.
- **Export part mapping** keyed by plan and global ordinal with unique Core
  `send_id`, referencing the immutable send and exact scope. Either create the
  plan, mappings and sends in one Store transaction, or durably open the full
  plan before any enqueue and forbid dispatch until all expected slots are
  committed and the plan closes. A plan with a hole is never complete.
- **Reversal inventory** keyed by account and cut generation. Record the
  reviewed manifest digest, fenced epoch, producer enumeration watermarks and
  digest of the complete result set. The Store seals it against the same
  reversal fence used to retire the peer and cancel queued sends. Bound source
  enumerators must advance their watermarks through the cut for every output
  kind, including outputs Legacy would first materialize after restarting.
  Include existing Legacy outbox/adapter work at the handback boundary.
  Unaccounted producers, incomplete coverage and mismatched scope block seal.

Whole-export outcomes:

| Outcome | Required evidence | Reversal action |
| --- | --- | --- |
| Sent | Closed plan. Every part has one uncontradicted provider acceptance (`accepted`, `delivered` or `read`) correlated to its exact attempt, account, chat and send, with ordered provider IDs. | Install the exact export's terminal delivery receipt before Legacy can send. |
| Unsent | Closed plan. Every part is provably unsubmitted, or has only definite pre-send failures. No prepared/unknown attempt or outstanding lease can write it. | Legacy may send the original export under its idempotent key. |
| Intentionally silent | Sealed terminal zero-part plan and its source disposition. | Apply corresponding terminal suppression with no provider IDs. |
| Partial or unknown | Mixed sent/unsent parts, missing ordinals, conflicting evidence, or any possibly submitted attempt without confirmation. | Refuse automatic handback until reconciled. A suppressed remainder needs explicit reconciliation and must never be treated as a fully delivered export. |

The Legacy receiver must use the same scoped export identity before outbox
claim, send or rediscovery. `Ledger.acknowledge` checks
`parentPublicMessageId` and requires an `outboxJobId` for delivered exports. It
refuses an export that is not yet materialized. Therefore an ACK for existing
rows alone is insufficient. Import receipt records idempotently into a durable
Legacy suppression lookup that also applies to future materialization. Bind
all lookups to account, chat, V1 public thread, binding, parent and export ID.
For an extant export, reconcile through the standard ACK path. Use a reserved
Core-reversal job identity keyed to the sealed receipt and attach the ordered
provider message IDs and confirmed time. Version the receipt reader with this
contract. The pinned V1 delivery API limits ID lists to 32. Longer exports
must retain every slot in the imported whole-export record and use a receipt
reference the ACK path validates against that record. Truncating IDs cannot
prove completion. If the same export is already settled,
require equivalent evidence or refuse. Retain lookup records until both replay
horizons are closed. If Core already acknowledged the source of a provably
unsent export, preserve the payload or its durable source reference and grant
Legacy a one-time adoption under the original export ID. Rediscovery alone
would lose such an output. The data import and its Legacy reader are a
prerequisite for changing rollback.

Host verifies a generation-matched sealed inventory, backs up the stopped
Legacy journals, imports and reads back the export receipts and echo/inbound
seeds, and persists the applied inventory digest before starting the sender,
relay or adapter. A crash can repeat the import under the same generation.
A mismatch, unresolved export or missing proof keeps Legacy stopped. Core-only
parked chats have no Legacy export cohort and retain their Core evidence. The
existing risk flag remains required until these prerequisites are released.
Acceptance tests include missing last group, restart before plan closure,
partial files/text, late ACK, conflicting ACK, a new empty binding, unobserved
Legacy rediscovery, zero-part suppression, repeated seed and cut recurrence.


## Adapter receipt reader

The stopped adapter's `--check-reversal-inventory` command validates the
inventory and computes the required changes using read-only Legacy access.
It caps JSON input at 16 MiB and record groups at 10,000 entries. The Host
rollback applies receipts and binding projections in a separate explicit
step while Legacy is stopped. It retains scoped receipts by generation in an
atomic private ledger sidecar. Present exports reconcile through the standard
ACK transaction. A later export reconciles in the transaction that creates
it, before a listing can return it. Sent receipts retain the full ordered
provider ID list.

An unsent approval binds the SHA-256 reference to the complete canonical
adoption payload, including the message, scope, parent, kind, source key and
input ID. The reader checks a pending row against that reference even when
the export ID already exists. Materializing a missing export additionally
requires the original payload. A mismatch refuses handback.

The Host requires the current Core reversal fence and independently verified
producer coverage before applying anything. It verifies the applied inventory
digest before starting Legacy.
