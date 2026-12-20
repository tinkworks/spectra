#!/usr/bin/env bash
# Runs repo-rules (repo-rules.toml) and lock-rules (what a change did to Cargo.lock) from their
# released binaries, pinned by SHA-256, checked on every run. Neither compiles anything.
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

work=$(mktemp -d) || exit 1
trap 'rm -rf "$work"' EXIT

# sum <file>: prints the file's SHA-256, or fails.
sum() {
  local out
  out=$(sha256sum "$1") || return 1
  echo "${out%% *}"
}

# fetch <name> <version> <sha256>: prints the path of a verified binary, unpacked into the private
# $work. The cache folder only keeps archives, and an archive is never trusted because it is there:
# it is copied into $work, checked there (so it cannot change after the check) and unpacked from
# that copy. A cached archive with a wrong sum is downloaded again once; a second miss is an error.
# Run as $(...), where set -e is off, so every step returns explicitly and callers exit on failure.
fetch() {
  local name=$1 version=$2 want=$3
  local archive="$name-x86_64-unknown-linux-musl-v$version.tar.gz"
  local cached="$dir/$archive" copy="$work/$name.tar.gz" got try
  mkdir -p "$dir" || return 1
  for try in cached download; do
    if [[ $try == cached ]]; then
      [[ -f "$cached" && ! -L "$cached" ]] || continue
      cp -- "$cached" "$copy" || continue
    else
      curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 5 --max-time 60 -o "$copy" \
        "https://github.com/tinkworks/$name/releases/download/v$version/$archive" || return 1
    fi
    got=$(sum "$copy") || return 1
    if [[ "$got" == "$want" ]]; then
      mkdir "$work/$name" || return 1
      tar -xzf "$copy" -C "$work/$name" "$name" || return 1
      # Best effort: a cache that cannot be written only costs the next run a download.
      [[ $try == download ]] && { cp -f -- "$copy" "$cached.$$" && mv -f -- "$cached.$$" "$cached"; } 2>/dev/null
      echo "$work/$name/$name"
      return 0
    fi
    echo "check-rules: $archive ($try) has SHA-256 '$got', pinned '$want'" >&2
  done
  return 1
}

repo_rules=$(fetch repo-rules "$REPO_RULES_VERSION" "$REPO_RULES_SHA256") || exit 1
lock_rules=$(fetch lock-rules "$LOCK_RULES_VERSION" "$LOCK_RULES_SHA256") || exit 1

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
