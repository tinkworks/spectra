#!/usr/bin/env bash
# Fails unless a release tag is `v` plus the version this checkout states, so the release workflow
# stops before its first build (#1318: v0.3.1 and v0.3.2 went out from a Cargo.toml at 0.3.0).
#
#   scripts/release-tag-check.sh <vX.Y.Z> [<repo_root>]
#
# `release-plan tag` compares the tag with [workspace.package] in Cargo.toml, and
# scripts/release-desktop-version.sh the desktop's version (its own workspace) with the same one.
# `release-plan check desktop/Cargo.toml` isn't used: it also wants every internal pin at the
# workspace version, and kae-spectra-protocol has a version of its own.
#
# release-plan is a released binary pinned by SHA-256, downloaded on every run; nothing compiles.
# Bump it by changing its version and the SHA-256 in its .sha256 release asset. RELEASE_PLAN_BIN
# names a binary to run instead.
set -euo pipefail

RELEASE_PLAN_VERSION=0.2.1
RELEASE_PLAN_SHA256=9eaf91dbee7eab8a372df5dcb2712b0709ad530aa943b953a1c7032443326536

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "usage: scripts/release-tag-check.sh <vX.Y.Z> [<repo_root>]" >&2
  exit 64
fi
tag=$1
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="${2:-$here/..}"

work=
trap 'rm -rf "${work:-}"' EXIT

plan="${RELEASE_PLAN_BIN:-}"
if [[ -z "$plan" ]]; then
  case "$(uname -s) $(uname -m)" in
    "Linux x86_64") ;;
    *) echo "release-tag-check: only the Linux x86_64 release-plan is pinned; set RELEASE_PLAN_BIN" >&2; exit 2 ;;
  esac
  work="$(mktemp -d)"
  archive="release-plan-x86_64-unknown-linux-musl-v$RELEASE_PLAN_VERSION.tar.gz"
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 5 --max-time 60 -o "$work/$archive" \
    "https://github.com/tinkworks/release-plan/releases/download/v$RELEASE_PLAN_VERSION/$archive"
  got="$(sha256sum "$work/$archive")"
  got="${got%% *}"
  if [[ "$got" != "$RELEASE_PLAN_SHA256" ]]; then
    echo "release-tag-check: $archive has SHA-256 '$got', pinned '$RELEASE_PLAN_SHA256'" >&2
    exit 1
  fi
  tar -xzf "$work/$archive" -C "$work" release-plan
  plan="$work/release-plan"
fi

"$plan" --root "$root" tag "$tag"
bash "$here/release-desktop-version.sh" "$root"
