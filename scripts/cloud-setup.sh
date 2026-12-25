#!/usr/bin/env bash
# Warms a Linux agent VM (Claude Code cloud environment, Hive worker) for this checkout, so the first
# `cargo c` only compiles: the toolchain rust-toolchain.toml pins, the crates both lockfiles name,
# and a prebuilt cargo-nextest for `cargo t`. docs/development/cloud-sessions.md says how to call it.
#
#   scripts/cloud-setup.sh [--no-nextest]
#
# Safe to run on every start: each step first checks, without the network, whether it is already
# done. It builds nothing and writes only to RUSTUP_HOME and CARGO_HOME. There is deliberately no
# shared compiler cache here: a session that can write one can poison every other session's builds.
#
# RETRY_DELAYS is passed on to scripts/retry.sh, which wraps the downloads.
set -euo pipefail

# Pinned with the SHA-256 of each file; a version bump updates its hashes too.
RUSTUP_VERSION=1.29.4
NEXTEST_VERSION=0.9.154
pinned_sha256() {
  case $1 in
    rustup-x86_64-unknown-linux-gnu) echo dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;;
    rustup-aarch64-unknown-linux-gnu) echo 62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;;
    nextest-x86_64-unknown-linux-gnu) echo 4168dffaa1d41dd9490c7027e4f59fe654d0a139cebcc96bf418d42c7c4b0e31 ;;
    nextest-aarch64-unknown-linux-gnu) echo 991bd6d0abb41769429936b95e3ae3f925e61a6098cc205d73aca3b1bffabe80 ;;
    *) return 1 ;;
  esac
}

say() { echo "cloud-setup: $*"; }
die() {
  echo "cloud-setup: $*" >&2
  exit 1
}

nextest=1
for arg in "$@"; do
  case $arg in
    --no-nextest) nextest=0 ;;
    -h | --help)
      echo "usage: cloud-setup.sh [--no-nextest]"
      exit 0
      ;;
    *) die "unknown argument: $arg" ;;
  esac
done

case "$(uname -s)/$(uname -m)" in
  Linux/x86_64) target=x86_64-unknown-linux-gnu ;;
  Linux/aarch64 | Linux/arm64) target=aarch64-unknown-linux-gnu ;;
  *) die "only for Linux VMs on x86_64 or arm64, not $(uname -s)/$(uname -m)" ;;
esac

cd "$(dirname "$0")/.."
retry="$PWD/scripts/retry.sh"
bin="${CARGO_HOME:-$HOME/.cargo}/bin"
export PATH="$bin:$PATH"
# A cargo or rustc proxy must not install a toolchain behind the checks below.
export RUSTUP_AUTO_INSTALL=0

tmp="$(mktemp -d "${TMPDIR:-/tmp}/cloud-setup.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# download KEY URL FILE: fetches FILE and refuses it unless its SHA-256 is the pinned one.
download() {
  local want got
  want="$(pinned_sha256 "$1")"
  "$retry" curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' --output "$3" "$2"
  got="$(sha256sum "$3" | cut -d' ' -f1)"
  [ "$got" = "$want" ] || die "SHA-256 mismatch for $2: expected $want, got $got; not installing"
}

install_rustup() {
  if command -v rustup >/dev/null 2>&1; then return 0; fi
  say "installing rustup $RUSTUP_VERSION"
  download "rustup-$target" "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$target/rustup-init" "$tmp/rustup-init"
  chmod +x "$tmp/rustup-init"
  "$tmp/rustup-init" -y --quiet --default-toolchain none
}

# toolchain_ready CHANNEL: cargo, clippy and rustfmt of that toolchain all run.
toolchain_ready() {
  cargo "+$1" --version && cargo "+$1" clippy --version && cargo "+$1" fmt --version
} >/dev/null 2>&1

install_toolchain() {
  local channel components
  channel="$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)"
  components="$(sed -n 's/^components = \[\(.*\)\]$/\1/p' rust-toolchain.toml | tr -d '" ')"
  if [ -z "$channel" ] || [ -z "$components" ]; then die "no channel or components in rust-toolchain.toml"; fi
  if toolchain_ready "$channel"; then
    say "toolchain $channel already installed"
    return 0
  fi
  say "installing toolchain $channel"
  "$retry" rustup toolchain install "$channel" --profile minimal --component "$components" --no-self-update
  toolchain_ready "$channel" || die "toolchain $channel is installed but \`cargo +$channel\` does not run: is another cargo first on PATH?"
}

# fetch DIR: every crate and git source DIR's Cargo.lock names, for all targets.
fetch() {
  if (cd "$1" && cargo fetch --locked --offline) >/dev/null 2>&1; then
    say "$1/Cargo.lock already fetched"
    return 0
  fi
  say "fetching $1/Cargo.lock"
  (cd "$1" && "$retry" cargo fetch --locked --quiet)
}

install_nextest() {
  if cargo nextest --version >/dev/null 2>&1; then
    say "cargo-nextest already installed"
    return 0
  fi
  say "installing cargo-nextest $NEXTEST_VERSION"
  local name="cargo-nextest-$NEXTEST_VERSION"
  download "nextest-$target" "https://github.com/nextest-rs/nextest/releases/download/$name/$name-$target.tar.gz" "$tmp/nextest.tar.gz"
  tar -xzf "$tmp/nextest.tar.gz" -C "$tmp" cargo-nextest
  mkdir -p "$bin"
  install -m 0755 "$tmp/cargo-nextest" "$bin/cargo-nextest"
}

install_rustup
install_toolchain
fetch .
fetch desktop
if [ "$nextest" = 1 ]; then install_nextest; fi
say "ready"
