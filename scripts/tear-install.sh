#!/usr/bin/env bash
# Installs the `tear` CLI that runs the model tests (`crates/*/tear`, make tear), at the version of
# the tear checkout Cargo already pinned: the `rev` of tear-host, as Cargo.lock records it. When
# that rev is exactly the release's commit below and this machine has a prebuilt archive, it
# downloads the archive and installs it only if its SHA-256 matches the one pinned here (from the
# release's SHA256SUMS). Any other rev, even one whose tear-cli still says the release's version,
# runs the checkout's own install.sh, which builds tear-cli from the checkout with
# `cargo install --locked`.
#
#   scripts/tear-install.sh [DIR]     DIR must end in /bin (default ~/.cargo/bin)
#
# TEAR_INSTALL_LOCK=FILE reads that Cargo.lock instead of the root one, and TEAR_INSTALL_DRY_RUN=1
# only prints `prebuilt` or `source`, the way it would install (the tests use both).
set -euo pipefail

# The release and the commit it was tagged at, and the SHA-256 of each archive in
# https://github.com/anomalyco/tear/releases/download/v0.4.0/SHA256SUMS. A bump of the rev to
# another release updates all three; a rev that is not exactly TEAR_REV builds from source.
TEAR_VERSION=0.4.0
TEAR_REV=5826b5cf4a0fd8bbbca91c3977c6ddde7ec1e434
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

# The commit Cargo.lock resolved tear-host to: the text after # in its source.
lock="${TEAR_INSTALL_LOCK:-Cargo.lock}"
pinned_rev="$(awk '/^name = "tear-host"$/ { f = 1; next } f && /^source = / { sub(/.*#/, ""); sub(/"$/, ""); print; exit }' "$lock")"
t="$(target)"
if [ "$pinned_rev" = "$TEAR_REV" ] && archive_sha256 "$t" >/dev/null; then mode=prebuilt; else mode=source; fi
if [ -n "${TEAR_INSTALL_DRY_RUN:-}" ]; then
  echo "$mode"
  exit 0
fi

cargo fetch --locked >/dev/null
manifest="$(cargo metadata --locked --format-version 1 |
  python3 -I -c 'import json, sys; print(next(p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"] == "tear-host"))')"
checkout="$(cd "$(dirname "$manifest")/../.." && pwd)"
mkdir -p "$dir"

if [ "$mode" = prebuilt ]; then
  want="$(archive_sha256 "$t")"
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
echo "tear-install.sh: no checksummed tear for rev ${pinned_rev:-unknown} on $t; building it from the pinned checkout" >&2
sh "$checkout/install.sh" --dir "$dir" --from-source
