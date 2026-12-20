#!/usr/bin/env bash
# Runs repo-rules (repo-rules.toml) and lock-rules (what a change did to Cargo.lock) from their
# released binaries, pinned by SHA-256. Neither compiles anything.
#
#   scripts/check-rules.sh [base]     base: the commit lock-rules compares with
#
# Without a base, lock-rules is skipped: CI passes HEAD^1 on a pull request (a merge commit
# against main, so the checkout needs fetch-depth: 2). Locally pass `origin/main`.
# Bump a tool by changing its version and the SHA-256 in its .sha256 release asset.
set -euo pipefail
cd "$(dirname "$0")/.."

REPO_RULES_VERSION=0.5.1
REPO_RULES_SHA256=eaaaac62b469f3a46f3ceaaac3c157759e1b890a04fffde8d20faee6f6a9714f
LOCK_RULES_VERSION=0.5.1
LOCK_RULES_SHA256=ca8f4272f9975f0fc5211da7e0541620d40ee366d385a8897f75157799539d74

dir=${RULES_TOOLS_DIR:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/spectra-rules-tools}

case "$(uname -s) $(uname -m)" in
  "Linux x86_64") ;;
  *) echo "check-rules: only Linux x86_64 binaries are pinned; run it in CI or a Linux VM" >&2; exit 2 ;;
esac

# fetch <name> <version> <sha256>: downloads the archive once, checks it, prints the binary's path.
fetch() {
  local name=$1 version=$2 want=$3
  local archive="$name-x86_64-unknown-linux-musl-v$version.tar.gz"
  local bin="$dir/$name-$want"
  if [[ ! -x "$bin" ]]; then
    mkdir -p "$dir"
    local tmp
    tmp=$(mktemp -d "$dir/$name.XXXXXX")
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 5 --max-time 60 -o "$tmp/$archive" \
      "https://github.com/kaeawc/$name/releases/download/v$version/$archive"
    echo "$want  $tmp/$archive" | sha256sum --check --quiet
    tar -xzf "$tmp/$archive" -C "$tmp" "$name"
    mv "$tmp/$name" "$bin"
    rm -rf "$tmp"
  fi
  echo "$bin"
}

repo_rules=$(fetch repo-rules "$REPO_RULES_VERSION" "$REPO_RULES_SHA256")
lock_rules=$(fetch lock-rules "$LOCK_RULES_VERSION" "$LOCK_RULES_SHA256")

# Every check runs, so one run reports everything.
failed=0
"$repo_rules" check || failed=1
# cargo deny judges duplicates and sources, so those only warn here.
if [[ $# -gt 0 ]]; then
  "$lock_rules" --base "$1" --lock Cargo.lock --lock desktop/Cargo.lock --warn duplicate --warn source ${GITHUB_ACTIONS:+--github} || failed=1
fi
# desktop/Cargo.lock must stay in step with Cargo.lock about this repository's own crates.
"$lock_rules" stale --lock desktop/Cargo.lock --with Cargo.lock ${GITHUB_ACTIONS:+--github} || failed=1
exit "$failed"
