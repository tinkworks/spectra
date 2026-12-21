#!/usr/bin/env bash
# Installs the `tear` CLI that runs the model tests (`crates/*/tear`, make tear), at the version of
# the tear checkout Cargo already pinned: the `rev` of tear-host in the root Cargo.toml, as Cargo.lock
# records it. When that checkout's tear-cli is the release below and this machine has a prebuilt
# archive, it downloads the archive and installs it only if its SHA-256 matches the one pinned here
# (from the release's SHA256SUMS). Otherwise it runs the checkout's own install.sh, which builds
# tear-cli from the checkout with `cargo install --locked`.
#
#   scripts/tear-install.sh [DIR]     DIR must end in /bin (default ~/.cargo/bin)
set -euo pipefail

# The release the pinned rev is (v0.4.0 is rev 5826b5cf), and the SHA-256 of each archive in
# https://github.com/anomalyco/tear/releases/download/v0.4.0/SHA256SUMS. A bump of the rev to
# another release updates both; a rev that is no release builds from source.
TEAR_VERSION=0.4.0
archive_sha256() {
  case $1 in
    aarch64-apple-darwin) echo fb77325173b8660bb5395e0dea41222d4b065c109d0e385e145f91c048af360e ;;
    x86_64-apple-darwin) echo bd28ca5254b98a05b10454ac2cc35d3f8e2d5e43f2eb50906043ae8118cb5f21 ;;
    aarch64-unknown-linux-gnu) echo 20a3588fab7c0e3e7740ffb08b88a49902ff68df087960b075f24532c9f1f220 ;;
    x86_64-unknown-linux-gnu) echo 2f1b9d104b7f88c412cfd1c900f65d94dfa3154814ec979ac7695ab4a194b6d5 ;;
    *) return 1 ;;
  esac
}

target() {
  case "$(uname -s)/$(uname -m)" in
    Darwin/arm64) echo aarch64-apple-darwin ;;
    Darwin/x86_64) echo x86_64-apple-darwin ;;
    Linux/aarch64 | Linux/arm64) echo aarch64-unknown-linux-gnu ;;
    Linux/x86_64) echo x86_64-unknown-linux-gnu ;;
    *) echo unknown ;;
  esac
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

dir="${1:-${CARGO_HOME:-$HOME/.cargo}/bin}"
cd "$(dirname "$0")/.."

cargo fetch --locked >/dev/null
manifest="$(cargo metadata --locked --format-version 1 |
  python3 -I -c 'import json, sys; print(next(p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"] == "tear-host"))')"
checkout="$(cd "$(dirname "$manifest")/../.." && pwd)"
pinned_version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$checkout/crates/tear-cli/Cargo.toml" | head -n 1)"
t="$(target)"
mkdir -p "$dir"

if [ "$pinned_version" = "$TEAR_VERSION" ] && want="$(archive_sha256 "$t")"; then
  name="tear-$TEAR_VERSION-$t"
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/tear-install.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  curl --fail --silent --show-error --location --retry 2 --proto '=https' --proto-redir '=https' \
    --output "$tmp/$name.tar.gz" "https://github.com/anomalyco/tear/releases/download/v$TEAR_VERSION/$name.tar.gz"
  got="$(sha256_of "$tmp/$name.tar.gz")"
  if [ "$got" != "$want" ]; then
    echo "tear-install.sh: SHA-256 mismatch for $name.tar.gz: expected $want, got $got; not installing" >&2
    exit 1
  fi
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp" "$name/tear"
  install -m 0755 "$tmp/$name/tear" "$dir/tear"
  "$dir/tear" --version
  exit 0
fi

if [ ! -f "$checkout/install.sh" ]; then
  echo "tear-install.sh: no install.sh in the pinned tear checkout $checkout" >&2
  exit 1
fi
echo "tear-install.sh: no checksummed tear $pinned_version for $t; building it from the pinned checkout" >&2
sh "$checkout/install.sh" --dir "$dir" --from-source
