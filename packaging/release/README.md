# Product Debian producer

The protected Product producer assembles five amd64/all stage packages for a
reviewed, landed source. Update `image-inputs.json` in a reviewed integration PR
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

The upload contains `packages.json`, `producer-inputs.json`, the five archives
and the exact input ZIPs. The protected collector uses the attempt's successful
job and its upload log to bind the upload ID and SHA-256. The job and artifact
names include the source SHA. Same-repository PRs run the unit tests only.
Release uploads require a protected `integration` push through the merge
queue. Manual dispatch and tag triggers are disabled. Retain the protected producer upload and authenticated
job evidence beyond the Actions retention period as required by ADR 0005.
