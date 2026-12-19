# Debian packages for the release lock

Image CI repacks the sealed public candidate bundle into `orkestr-core`,
`orkestr-ui`, `orkestr-broker`, `orkestr-service-tools` and `orkestr-wa-adapter`.
Core and UI use the native pair's amd64 or arm64 coordinate. The generic Python
payloads use `all`. Product package versions include the workspace version,
commit timestamp and full source SHA. The catalog records each `.deb` digest,
size, installed file hashes, modes and compatibility paths, and its source
provenance. Core and UI also record the original paired receipt digest.

Every file goes into `/usr/lib/orkestr/deb-stage`. The live train can copy the
verified package contents into its selected release layout. In particular,
the packaged `v2/compat/v1_runtime` (after W3-09 only the shared service-peer modules) and `REVISION` retain their existing
layout. Service units, credential values, private configuration, third-party
provider binaries and runtime state come from their existing reviewed inputs.
Every package has only a Debian `control` member. The train owns selection,
registration, migrations and activation. Give the train a separate immutable
release directory because an upgrade replaces files in the Debian staging tree.

## Local build and verification

Run against a clean checkout with its exact image CI bundle in `$work/bundle`.
Put the retained previous native catalog and all its archives in
`$work/debian-prior`. Pass its full source SHA as `$prior`.

```sh
export PYTHONDONTWRITEBYTECODE=1
source=$(git rev-parse HEAD)
bash packaging/oss/debian_inputs.sh amd64 "$work"
python3 -I -S -B packaging/oss/debian_ci.py \
  --source "$source" --prior-source "$prior" --work "$work" --architecture amd64
```

Image CI downloads the previous native Debian artifacts by exact GitHub run
and attempt. Before the pinned run's artifacts expire, set the repository
variables `ORKESTR_DEBIAN_PRIOR_SOURCE`, `ORKESTR_DEBIAN_PRIOR_RUN` and
`ORKESTR_DEBIAN_PRIOR_ATTEMPT` together to a verified prior run with both native
catalogs. The bootstrap run 50120012029 expires on 2026-12-24. New native runs
retain Debian artifacts for 90 days. The packager reads the pinned catalog and
archives directly, which also allows rollback to packages built from the older
`v2/` source layout.

The acceptance client downloads exact versions from two signed fixture origins
and checks their SHA-256 and `dpkg-deb --contents` inventories. It installs the
entire prior catalog, upgrades to the entire current catalog and restores the
prior catalog. Each phase includes every packaged capability, the matching inert
public rehearsal capability and a private fixture package. Packages absent
from the target catalog are purged, and the same-version case requires
identical archives. dpkg uses OS dependency metadata from the matching base
system in a disposable root. CI checks selected versions, ownership, file
hashes, modes, the selector and the schema marker after each step. Local runs
use bubblewrap and image CI uses the runtime image.

## Capability inputs

Each native image job builds the capability validator from the candidate
checkout and obtains the digest-pinned Gitleaks scanner. Intake reads every
tracked runtime manifest in `capabilities/` from the exact Git commit served
by the paired bundle. Manifests with `lifecycle: proposed` are listed as
`proposed (not packaged)` in build output and in the catalog's
`proposed_capabilities` list. All other ADR 0003 stages require a receipt and
an entry in the exact-source `orkestr-capability-debs-v1` plan. A legacy
manifest without `lifecycle` defaults to `reviewed`. The standalone
`build_debs.py` CLI also accepts the plan, validator and scanner as explicit
arguments.

A packaging-eligible manifest's directory contains a `debian-review.json` receipt using
`orkestr-capability-review-v1`. The receipt binds the manifest path, ID and
version to a closed map of filenames, SHA-256 hashes, byte counts and Git modes.
Include `orkestr.yaml`, `SKILL.md` and all declared schemas and health probes.
Intake verifies the plan and exact Git bytes, validates the normalized manifest,
derives its required ADR 0003 tier and scans the files with redacted Gitleaks.

- T0 covers text-only skills and read-only watchers whose sole eligible chat is
  the proposing chat. The current-chat read permission is `chat:read:current`.
  After verifying the proposing chat for the exact reviewed receipt, a
  repository administrator adds its binding to the whitespace-separated
  `ORKESTR_CAPABILITY_PROPOSAL_SHA256S` variable. The binding is the SHA-256 of
  the lowercase hex receipt SHA-256, one newline and the proposing chat ID
  in UTF-8, with no trailing newline. The receipt binds the path and payload
  bytes, so it remains valid through the merge queue if those bytes match.
  Intake requires at least T1 when the binding is missing or the scope differs.
- T1 covers host-tool operations, hooks, known egress, credential reads,
  cross-chat reads and owner alerts. The receipt uses `github-pr:<number>` for
  its review reference. A repository administrator supplies distinct
  whitespace-separated numeric GitHub actor IDs in
  `ORKESTR_CAPABILITY_COORDINATOR_IDS` and `ORKESTR_CAPABILITY_REVIEWER_IDS`.
  CI checks that both roles approved the exact head of a product PR targeting
  `integration` and compares its reviewed receipt and payload with the
  candidate bytes. A new T1 PR can rerun image CI after approvals are submitted
  on its current head. Merge groups and later builds must preserve the reviewed
  files byte for byte.
- T2 covers direct owner approval for root, spending, sends as the owner,
  credential writes, new secrets, train or broker changes and bio-domain work.
  Unclassified permissions require T2. Intake treats declared secret names as
  new in the absence of a trusted inventory of pre-existing grants. CI refuses
  T2 packages until an owner-approval record format is available.

A lower receipt tier always blocks packaging. CI reports
`CAPABILITY_MISSING_RECEIPT`, `CAPABILITY_INVALID_RECEIPT`, `CAPABILITY_INVALID_MANIFEST`,
`CAPABILITY_SCANNER_ERROR` or `CAPABILITY_TIER_REFUSED` with the capability ID
after manifest validation and receipt identity matching. Earlier failures use
`<unvalidated-capability>`. The SHA-256 of the UTF-8 repository-relative
manifest path identifies its location. Validator and scanner output stay out
of CI logs.

Test manifests belong under test or fixture directories. Capability package
names encode underscores as `+`. The catalog retains the original ID. Bump
the manifest version for every payload change. The repository builder refuses
different `.deb` bytes at identical Debian coordinates.

## Signed snapshots and downstream custody

`packaging/oss/deb_repository.py` assembles a local snapshot with a fresh
`InRelease` signed by the specified fingerprint in the caller's GnuPG signing
environment. Pass `--origin Orkestr-Public` or `--origin Orkestr-Private`, a
`--catalog` for each included build, and `--architecture` for each included
native architecture. Keep private-archive packages in the `orkestr-private-*`
namespace, with payloads rooted at `deb-stage/private-packages/<package>`.
Sign the two origins with separate approved keys. Both signers enforce the
stage partition. Before invoking dpkg for a lock, pass all selected public
and private archives together to `deb.verify_install_set` to validate the
whole inventory and refuse any shared file or file/directory collision.
Fixture keys
are for the throwaway client. The signer needs only reviewed, exact-build
catalogs and access to the authorized archive-signing agent.

The trusted W2-06 evidence collector joins the catalog rows to the numeric
repository, workflow, run, attempt and artifact identity of the successful
exact-source image run. It separately binds the apt URI, suite, component and
signing key fingerprint. Retain the current and previous accepted package
bytes in the signed origin beyond image CI's short artifact retention. W2-07
can compare the catalog's closed inventory before copying staged files and
performing the train's lifecycle steps.
