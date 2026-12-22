#!/usr/bin/env bash
# Build the source contract validator and obtain the pinned Debian scanner.
set -euo pipefail

architecture=$1
work=$2
if [[ ${3:-} == --offline ]]; then
  cargo_args=(--offline)
else
  rustup toolchain install 1.99.1 --profile minimal
  cargo_args=()
fi
workspace=$(cd -- "$(dirname -- "$0")/../../core" && pwd)
cargo +1.99.1 build --manifest-path "$workspace/Cargo.toml" --locked -p orkestr-v2-contracts --example capability_contract \
  --target-dir "$work/capability-target" "${cargo_args[@]}"

case "$architecture" in
  amd64) asset=x64; checksum=551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb ;;
  arm64) asset=arm64; checksum=e4a487ee7ccd7d3a7f7ec08657610aa3606637dab924210b3aee62570fb4b080 ;;
  *) exit 2 ;;
esac
scanner="$work/gitleaks.tar.gz"
curl --fail --silent --show-error --location --max-time 60 --retry 2 --retry-max-time 180 \
  "https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_$asset.tar.gz" \
  -o "$scanner"
printf '%s  %s\n' "$checksum" "$scanner" | sha256sum --check --status
tar -xzf "$scanner" -C "$work" gitleaks
