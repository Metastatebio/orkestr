# Product Debian producer

The protected Product producer assembles five amd64/all stage packages and the
enrolled capability packages for a reviewed, landed source. Update `image-inputs.json` in a reviewed integration PR
to select a new source and image attempt. A regular entry must use the exact
integration push where the image job uploaded both the retained pair and the
W2-05 Debian artifact. A merge to protected `integration` that changes the
producer or its inputs runs one producer job per listed source. Upload only
follows successful verification of both image
artifacts, the original ZIP digests, the paired build receipt, and the five
Debian payloads. Core and UI must agree with the sealed pair. Existing W2-05
packages retain their exact versions and bytes.

The initial protected push backfills `44d4ee72` using merge-queue image attempt
`50175559944/1`. Its sealed pair predates the Debian build. The backfill uses
the standard product staging builder with a source- and inventory-pinned
exception for exactly 21 legacy capability manifests. It produces only the five
Product packages and compares two complete builds. This exception leaves the
regular capability receipt checks in effect for all other builds. The first
candidate uses push `50186226020/1` for `2271f53a`; it must retain the pair from
that same run because the merge-group archives differ at identical coordinates.

For a release already running from a native merge-queue image, set
`rollback_baseline: true` on the reviewed image input. Pin both uploads from
the exact amd64 job that supplied the live release. The producer preserves the
native Debian bytes under their original coordinates. The Host collector
accepts this evidence only for a previous lock. Enrollment also requires live
preimage verification.

## Enrolled capability packages

`capability-enrollment.json` lists, per landed source, the capability packages
the producer builds next to the five Product packages. Add a source's entry in
the same reviewed integration PR that adds its image input. Only a regular
integration push candidate can enroll capabilities; legacy and rollback
baselines cannot. Each entry maps a capability ID to its `manifest` path, the
SHA-256 of that `orkestr.yaml` and the expected dispatch `payload_sha256`.

For each enrolled capability the producer builds the source's own capability
validator and pinned scanner with `packaging/oss/debian_inputs.sh`. It takes
the capability directory from the exact source tree, without `README.md`,
`source-pins.json`, tests and fixtures, and adds the `runtime_sources` that
`source-pins.json` pins by SHA-256. It adds Core's normalized `orkestr.json`
and emits `orkestr-cap-<id>` with the same emitter and dispatch evidence as the
image job. The build runs twice and both runs must produce identical bytes. A
different manifest or payload digest refuses the source.

Each release stamps the packaged `orkestr.yaml` and `orkestr.json` with
`<major>.<minor>.<patch * 1000000 + sequence>`, where the sequence is
`git rev-list --count` of the release source. Later landed sources always get a
higher version, so Core installs each release over its predecessor. The source
manifest keeps its reviewed version, and the enrollment's `manifest_sha256`
pins those source bytes. The release producer refuses a shallow checkout.
The enrollment `payload_sha256` therefore changes with every release even when
the capability code does not. `approved_permissions_sha256()` reproduces Core's
digest of the scope an owner approval covers: permissions, operation
permissions, secrets, grant scopes, owner thread, kind, hook subscriptions and
state presence.

Every package is then installed into a staged layout from its exact bytes and
probed read-only, as the train runs it. The staged files must match the package
inventory, and the installed payload descriptor must hash to
`dispatch-evidence.json`. Every import must resolve to the standard library or
to the staged package. Every module and main-guarded script must import from
its own directory, and the declared health probe must exit zero with a cleared
environment. The receipt records the enrollment and these probes. CI runs the
same build and probe for the hard-switch capabilities on every pull request.

Print a reviewed entry for a landed source with:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -S -B packaging/release/capability_packages.py enroll \
  --source "$SOURCE" --validator "$VALIDATOR" --scanner "$GITLEAKS" \
  capabilities/platform.timer-stall-watch/orkestr.yaml ...
```

## Upload

The upload contains `packages.json`, `producer-inputs.json`, the five Product
archives, any enrolled capability archives and the exact input ZIPs. The protected collector uses the attempt's successful
job and its upload log to bind the upload ID and SHA-256. The job and artifact
names include the source SHA. Same-repository PRs run the unit tests only.
Release uploads require a protected `integration` push through the merge
queue. Manual dispatch and tag triggers are disabled. Retain the protected producer upload and authenticated
job evidence beyond the Actions retention period as required by ADR 0005.
