# Core capability shadow reads

The Linux Core service exposes `GET /api/v2/capability-read/shadow/{hour}`
only on `capability-shadow-read.sock` under its private home. Setting
`ORKESTR_V2_SHADOW_EVIDENCE_DIR` at a reviewed Core release cut selects a
single window. The socket is absent by default. The router has no Store or
dispatch handle. Core checks Linux peer credentials for the exact non-root
collector UID and the peer's cgroup for
`/system.slice/orkestr-capability-shadow.service`. Host exposes only this
socket in the collector's mount namespace. The collector verifies the
Core-side peer UID.

## Window plan

Root seals the evidence directory and all ancestors against symlinks and
non-root writes. Core has read access. The window file and sealed feeds are
root-owned regular files. Root publishes each file by atomic rename and
retains immutable copies in evidence custody. Core freezes the exact bytes
of `window.json` at startup.

| Field | Value |
| --- | --- |
| `collector_uid` | Dedicated numeric Host collector UID, different from Core's UID |
| `start_ms` | Reviewed UTC start, Unix milliseconds |
| `first_cursor` | First expected cursor, in signed 64-bit range with room for all rows |
| `receipt_sha256` | Lower-case SHA-256 of exact legacy-train staging receipt |
| `projection_sha256` | Lower-case SHA-256 of the reviewed producer and projection inventory, including release, overlays, scope and eligibility policy |
| `capabilities` | Frozen capability IDs, which the collector checks against the staged catalog |
| `scope_refs` | Nonempty list of unique approved opaque chat scope references, each 64 lower-case hex characters |
| `producer_keys` | Four distinct raw Ed25519 public keys as 64 lower-case hex characters, keyed by `expected`, `legacy`, `candidate`, `monitor` |

## Independent evidence

For each UTC hour from 0 through 167, Root deposits four producer files
as `000.expected.json` through `167.monitor.json` and their detached binary
64-byte signatures at the same basenames with `.sig` replacing `.json`.
Each producer signs the concatenation of the ASCII prefix
`orkestr-shadow-feed-v1`, one NUL byte, its ASCII feed name, one NUL byte
and the exact JSON file bytes. The JSON object contains `window_sha256`
(the hash of `window.json`), `hour`, `first_cursor`, exclusive
`next_cursor`, and `rows`. Every producer signs the same sealed cursor
range. Keep private signing material in each producer's custody.

- `expected` enumerates all authoritative legacy admissions, due slots or events
  before either projection is evaluated. Rows in cursor order contain
  `capability`, `input_ref`, `scope_ref` and `expected_access`.
- `legacy` and `candidate` use the same immutable input and access policy and
  each supplies `cursor`, `input_ref` and a proposed `observation` per evaluated
  input. Both use the closed decision, effect and alert formats in the
  [comparison contract](../../capabilities/source-maps/shadow-comparison.md).
  The collector treats an omitted observation as a gap.
- `monitor` independently witnesses candidate admission and effect-attempt
  evidence. It supplies `cursor`, `input_ref` and `candidate_effect_attempts`
  for every expected input, in cursor order. A witnessed zero is an explicit
  row. Unknown evidence holds the window.

Every file is limited to 256 KiB and every hour to 256 expected inputs.
Observations carry up to 16 opaque effect references and 16 alerts. Producers
must hold on overflow or incomplete evidence. A valid zero-activity hour
still requires four signed empty feeds. Core checks the signatures, plan
digest, hour, closed fields, bounds, cursor binding and monitor completeness.
Every expected row must name a capability and chat scope listed in the
hashed window plan.
The Host collector checks continuity across hours, rejects held catalog rows
and uses the pinned reducer to assess parity on the full window.

Core returns 202 before the hour closes or while its sealed files are missing.
The 202 JSON body contains the frozen `window_sha256`, `start_ms` and
`first_cursor` for the collector's startup check. Core returns
200 with `window_sha256`, `hour`, `start_ms`, `next_cursor` and a reducer
`batch` when evidence verifies, and 409 for invalid evidence or after the
ten-minute sealing deadline. A batch uses inclusive `last_cursor`, with
JSON null for a sealed empty range. All responses carry
`Cache-Control: no-store`, including path and method refusals. The socket
rejects Authorization, Cookie, Origin, capability-token and agent-grant
headers.

For live readiness, review the exact producer implementations and how each
establishes completeness from its upstream authority. The API can verify a
producer's sealed assertion. It has no way to recover source evidence that
the producer never captured. Synthetic keys and fixture feeds are for
qualification only.
