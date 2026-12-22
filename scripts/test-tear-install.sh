#!/usr/bin/env bash
# Tests which way scripts/tear-install.sh installs: the prebuilt archive only for tear-host at
# exactly the release's commit, a build from source for any other rev (#1348).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
fail=0
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-tear-install.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

# The release's commit, read from the script itself.
rev="$(sed -n 's/^TEAR_REV=//p' "$HERE/tear-install.sh")"

# mode WANT REV: the way it installs when Cargo.lock resolves tear-host to REV.
mode() {
  local want=$1 lock_rev=$2 got
  cat >"$tmp/Cargo.lock" <<LOCK
[[package]]
name = "tear-cli"
version = "0.4.0"
source = "git+https://github.com/anomalyco/tear?rev=$lock_rev#$lock_rev"

[[package]]
name = "tear-host"
version = "0.1.0"
source = "git+https://github.com/anomalyco/tear?rev=$lock_rev#$lock_rev"
LOCK
  got=$(TEAR_INSTALL_DRY_RUN=1 TEAR_INSTALL_LOCK="$tmp/Cargo.lock" bash "$HERE/tear-install.sh" "$tmp/bin")
  if [[ $got == "$want" ]]; then
    echo "PASS: tear-host at $lock_rev -> $want"
  else
    echo "FAIL: tear-host at $lock_rev -> $got, want $want"
    fail=1
  fi
}

mode prebuilt "$rev"
# A later commit whose tear-cli still reads 0.4.0 (the fake lock says so) builds from source.
mode source 0123456789abcdef0123456789abcdef01234567
mode source "${rev%?}0"
mode source "${rev:0:7}"
exit "$fail"
