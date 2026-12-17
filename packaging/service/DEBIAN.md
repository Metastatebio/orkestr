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
the adapter's packaged `v2/compat/v1_runtime` and `REVISION` retain its existing
layout. Service units, credential values, private configuration, third-party
provider binaries and runtime state come from their existing reviewed inputs.
Every package has only a Debian `control` member. The train owns selection,
registration, migrations and activation. Give the train a separate immutable
release directory because an upgrade replaces files in the Debian staging tree.

## Local build and verification

Run against a clean checkout with its exact image CI bundle in `$work/bundle`
and a sealed bundle for `$prior` in `$work/prior-bundle`. Use the prior public
commit pinned in the image workflow and a fresh work directory.

```sh
export PYTHONDONTWRITEBYTECODE=1
source=$(git rev-parse HEAD)
bash packaging/oss/debian_inputs.sh amd64 "$work" "$prior"
python3 -I -S -B packaging/oss/debian_ci.py \
  --source "$source" --prior-source "$prior" --work "$work" --architecture amd64
```

The acceptance client downloads exact versions from two signed fixture origins
and checks their SHA-256 and `dpkg-deb --contents` inventories. The five real
product packages and two independently reviewable versions of the inert
capability fixture exercise install, upgrade and downgrade. The disposable
root runs dpkg with OS dependency metadata from the matching base system.
It checks each selected version, ownership, file hashes and modes, and the
selector and schema marker after each step. Local runs use bubblewrap and
image CI uses the runtime image. The acceptance capability stays in the CI
fixture catalog.

## Capability inputs

Each native image job checks out the pinned W1 contract, builds its normalized
JSON validator and obtains the digest-pinned Gitleaks scanner. Intake generates
an `orkestr-capability-debs-v1` plan bound to the exact Git commit served by the
paired bundle. It accounts for every tracked runtime manifest in
`capabilities/`. The standalone `build_debs.py` CLI also accepts this plan,
validator and scanner as explicit arguments.

A runtime manifest's directory contains a `debian-review.json` receipt using
`orkestr-capability-review-v1`. Its review tier and reference identify the
approval reviewed under ADR 0003. The receipt and payload are both part of
the source reviewed for the release. The receipt binds the manifest path,
capability ID and version, and a closed map of package-relative filenames
to their SHA-256, byte count and Git mode. Include `orkestr.yaml`, `SKILL.md`
and all declared schemas and health probes. The packager reads the receipt
and payload from Git, compares the plan and verifies the exact file bytes.
It then validates the manifest and scans the files with redacted Gitleaks.
It derives capability naming, version and digests from the verified inputs.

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
