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

Run against a clean checkout and its exact image CI `bundle` directory.
The output directories must be new.

```sh
export PYTHONDONTWRITEBYTECODE=1
source=$(git rev-parse HEAD)
for output in /tmp/orkestr-debs /tmp/orkestr-debs-repeat; do
  python3 -I -S -B packaging/service/build_debs.py \
    --checkout . --source "$source" --bundle "$bundle" --output "$output"
done
python3 -I -S -B packaging/oss/debian_acceptance.py \
  --catalog /tmp/orkestr-debs/packages.json --repeat /tmp/orkestr-debs-repeat/packages.json \
  --architecture amd64 --report /tmp/orkestr-deb-acceptance.json
```

The fixture uses GnuPG and apt with disposable keys and client state. Its dpkg
root uses bubblewrap locally or the existing runtime image in image CI. It
compares exact-version downloads against both the catalog SHA-256 and the
`dpkg-deb --contents` file list, and exercises install, upgrade and downgrade.

## Capability inputs

A trusted intake job supplies `--capabilities-plan`, `--capability-validator`
(the W1-01 `capability_contract MANIFEST` executable) and `--gitleaks` (the approved
scanner). The plan is JSON with `format` set to `orkestr-capability-debs-v1`,
`source_commit` set to the exact product SHA, and a `capabilities` array. Every
entry names `manifest` (the tracked `capabilities/.../orkestr.yaml`),
`manifest_sha256`, the validator-confirmed `id` and `version`, `review_sha256`
(the exact-source ADR 0003 review receipt digest) and `files` (closed list of
tracked package-relative paths, including `orkestr.yaml` and `SKILL.md`). The
intake job verifies the review receipt and confirms that the plan describes
that manifest, source and payload before invoking the packager. The packager
revalidates the manifest, verifies its digest and scans the selected payload.
It refuses to skip a runtime manifest. W1 contract and test fixtures belong
under test or fixture directories. Capability package names retain the ID
with underscores encoded as `+`, and the catalog retains the original ID.
Bump the manifest version for every capability payload change. The repository
builder refuses different `.deb` bytes at identical Debian coordinates.

## Signed snapshots and downstream custody

`packaging/oss/deb_repository.py` assembles a local snapshot with a fresh
`InRelease` signed by the specified fingerprint in the caller's GnuPG signing
environment. Pass `--origin Orkestr-Public` or `--origin Orkestr-Private`, a
`--catalog` for each included build, and `--architecture` for each included
native architecture. Keep private-archive packages in the `orkestr-private-*`
namespace and sign the two origins with separate approved keys. Fixture keys
are for the throwaway client. The signer needs only reviewed, exact-build
catalogs and access to the authorized archive-signing agent.

The trusted W2-06 evidence collector joins the catalog rows to the numeric
repository, workflow, run, attempt and artifact identity of the successful
exact-source image run. It separately binds the apt URI, suite, component and
signing key fingerprint. Retain the current and previous accepted package
bytes in the signed origin beyond image CI's short artifact retention. W2-07
can compare the catalog's closed inventory before copying staged files and
performing the train's lifecycle steps.
