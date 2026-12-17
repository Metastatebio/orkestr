#!/usr/bin/env bash
# Obtain the pinned public inputs for the Debian acceptance build.
set -euo pipefail

architecture=$1
work=$2
prior_source=$3
validator_source=d912819c30daa6910f5240ff1e86f0b13ddbb410
repo=https://github.com/Metastatebio/orkestr.git

checkout_source() {
  local directory=$1 source=$2
  git init --quiet "$directory"
  git -C "$directory" -c credential.helper= fetch --quiet --depth=1 "$repo" "$source"
  git -C "$directory" checkout --quiet --detach FETCH_HEAD
  test "$(git -C "$directory" rev-parse HEAD)" = "$source"
}

checkout_source "$work/prior-source" "$prior_source"
checkout_source "$work/capability-contract" "$validator_source"
# Use W1's parser and contract, with a CLI that returns the normalized manifest.
cp crates/contracts/examples/capability_contract/debian_json.rs \
  "$work/capability-contract/crates/contracts/examples/capability_contract/main.rs"
(
  cd "$work/capability-contract"
  rustup toolchain install 1.99.1 --profile minimal
  cargo +1.99.1 build --locked -p orkestr-v2-contracts --example capability_contract \
    --target-dir "$work/capability-target"
)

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
