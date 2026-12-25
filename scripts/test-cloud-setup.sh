#!/usr/bin/env bash
# Tests scripts/cloud-setup.sh with fake uname, rustup, cargo and curl on PATH: what a cold VM
# installs, that a second run needs no network, and that a file with the wrong SHA-256 is refused.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/test-cloud-setup.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
fail=0
channel="$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$ROOT/rust-toolchain.toml")"

# The fakes keep their state as files in $STATE and log every network use to $STATE/net.
# FAKE_OFFLINE=1 makes the network fail. FAKE_SHA=ok makes a download match its pinned hash.
mkdir -p "$WORK/shim" "$WORK/rustup-shim"
cat > "$WORK/shim/uname" <<'SH'
#!/bin/sh
if [ "$1" = -s ]; then echo "${FAKE_OS:-Linux}"; else echo x86_64; fi
SH
cat > "$WORK/net" <<'SH'
#!/bin/sh
echo "$*" >> "$STATE/net"
[ -z "${FAKE_OFFLINE:-}" ]
SH
cat > "$WORK/rustup-shim/rustup" <<'SH'
#!/bin/sh
"$WORK/net" rustup "$@" || exit 1
touch "$STATE/toolchain-$3"
SH
cat > "$WORK/shim/cargo" <<'SH'
#!/bin/sh
case "$1" in
  +*) [ -e "$STATE/toolchain-${1#+}" ] ;;
  nextest) [ -x "$CARGO_HOME/bin/cargo-nextest" ] ;;
  fetch)
    done="$STATE/fetched-$(basename "$PWD")"
    case "$*" in
      *--offline*) [ -e "$done" ] ;;
      *) "$WORK/net" cargo "$@" "in $(basename "$PWD")" && touch "$done" ;;
    esac ;;
  *) echo "unexpected cargo $*" >&2; exit 1 ;;
esac
SH
cat > "$WORK/shim/curl" <<'SH'
#!/bin/sh
for a in "$@"; do url="$a"; done
"$WORK/net" curl "$url" || exit 6
while [ "$1" != --output ]; do shift; done
case "$url" in
  *rustup-init) printf '#!/bin/sh\necho "$*" > "$STATE/rustup-init-args"\ncp "$WORK/rustup-shim/rustup" "$CARGO_HOME/bin/rustup"\n' > "$2" ;;
  *) cp "$WORK/nextest.tar.gz" "$2" ;;
esac
SH
cat > "$WORK/shim/sha256sum" <<'SH'
#!/bin/sh
if [ "${FAKE_SHA:-}" != ok ]; then echo "0000  $1"; exit; fi
case "$1" in */rustup-init) key=rustup ;; *) key=nextest ;; esac
echo "$(sed -n "s/^ *$key-x86_64-unknown-linux-gnu) echo \([0-9a-f]*\) ;;\$/\1/p" "$SCRIPT")  $1"
SH
chmod +x "$WORK/net" "$WORK/shim/"* "$WORK/rustup-shim/"*
printf '#!/bin/sh\n' > "$WORK/cargo-nextest"
tar -czf "$WORK/nextest.tar.gz" -C "$WORK" cargo-nextest

export WORK SCRIPT="$HERE/cloud-setup.sh" RETRY_DELAYS="0"

# new_vm: a VM with nothing installed; $1 = rustup gives it rustup.
new_vm() {
  STATE="$(mktemp -d "$WORK/vm.XXXXXX")"
  export STATE CARGO_HOME="$STATE/cargo"
  mkdir -p "$CARGO_HOME/bin"
  if [ "${1:-}" = rustup ]; then cp "$WORK/rustup-shim/rustup" "$CARGO_HOME/bin/rustup"; fi
  : > "$STATE/net"
}
# A PATH of only the fakes and the system directories, so the host's rustup is never found.
setup() { PATH="$WORK/shim:/usr/bin:/bin" bash "$SCRIPT" "$@" 2>&1; }

# check NAME COMMAND...
check() {
  local name="$1"
  shift
  if "$@"; then
    echo "PASS: $name"
  else
    echo "FAIL: $name"
    echo "$out"
    fail=1
  fi
}
# Run through check, which shellcheck cannot see.
# shellcheck disable=SC2317,SC2329
net_has() { grep -qF -- "$1" "$STATE/net"; }
# shellcheck disable=SC2317,SC2329
net_lines() { [ "$(wc -l < "$STATE/net" | tr -d ' ')" -eq "$1" ]; }
# shellcheck disable=SC2317,SC2329
out_has() { grep -qF -- "$1" <<<"$out"; }
# shellcheck disable=SC2317,SC2329
refuses() { ! out="$(setup "$@")"; }

export FAKE_SHA=ok
new_vm rustup
out="$(setup)" || true
check "cold VM finishes" out_has "cloud-setup: ready"
check "installs the pinned toolchain with its components" \
  net_has "rustup toolchain install $channel --profile minimal --component clippy,rustfmt"
check "fetches the root lockfile" net_has "cargo fetch --locked --quiet in $(basename "$ROOT")"
check "fetches the desktop lockfile" net_has "cargo fetch --locked --quiet in desktop"
check "installs cargo-nextest" test -x "$CARGO_HOME/bin/cargo-nextest"
check "does not reinstall rustup" test ! -e "$STATE/rustup-init-args"

: > "$STATE/net"
out="$(FAKE_OFFLINE=1 setup)" || true
check "second run finishes offline" out_has "cloud-setup: ready"
check "second run tries no network" net_lines 0

rm "$STATE/fetched-desktop"
out="$(setup)" || true
check "a changed lockfile is fetched alone" net_lines 1

new_vm
out="$(setup --no-nextest)" || true
check "installs rustup when there is none" grep -q -- "--default-toolchain none" "$STATE/rustup-init-args"
check "--no-nextest skips it" test ! -e "$CARGO_HOME/bin/cargo-nextest"

new_vm rustup
export FAKE_SHA=bad
check "a wrong SHA-256 fails" refuses
check "a wrong SHA-256 says so" out_has "SHA-256 mismatch"
check "a wrong SHA-256 installs nothing" test ! -e "$CARGO_HOME/bin/cargo-nextest"
export FAKE_SHA=ok

new_vm rustup
export FAKE_OFFLINE=1
check "a cold VM without network fails" refuses
unset FAKE_OFFLINE

new_vm rustup
export FAKE_OS=Darwin
check "refuses a Mac" refuses
check "a refused Mac is left alone" net_lines 0
unset FAKE_OS
check "refuses an unknown option" refuses --bogus

exit "$fail"
