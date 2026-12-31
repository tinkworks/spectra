#!/usr/bin/env bash
set -euo pipefail

# Tests scripts/release-tag-check.sh with the pinned release-plan (downloaded, so this needs the
# network and Linux x86_64) against fixture manifests, and that the release workflow runs it on a
# pushed tag in the `version` job, which every build waits for (#1318).

export LC_ALL=C
HERE="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$HERE/release-tag-check.sh"
WORKFLOW="$HERE/../.github/workflows/release.yml"
fail=0

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

check() {
  local name="$1" want="$2" got="$3"
  if [[ "$got" == "$want" ]]; then
    echo "PASS: $name"
  else
    echo "FAIL: $name: want '$want', got '$got'"
    cat "$WORK/out" 2>/dev/null || true
    fail=1
  fi
}

# passes runs a command and prints pass or fail; its output stays in $WORK/out.
passes() {
  if "$@" >"$WORK/out" 2>&1; then echo pass; else echo fail; fi
}

# said <text> succeeds when the last command's output has the text.
said() {
  grep -qF -- "$1" "$WORK/out" && echo pass || echo fail
}

# fixture <dir> <workspace> <desktop> writes the manifests the check reads.
fixture() {
  mkdir -p "$1/desktop"
  printf '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "%s"\n' "$2" > "$1/Cargo.toml"
  printf '[workspace]\n\n[package]\nname = "spectra-desktop"\nversion = "%s"\n' "$3" > "$1/desktop/Cargo.toml"
  printf '[[package]]\nname = "spectra-desktop"\nversion = "%s"\n' "$3" > "$1/desktop/Cargo.lock"
}

fixture "$WORK/same" 0.3.0 0.3.0
fixture "$WORK/desktop-behind" 0.3.1 0.3.0
fixture "$WORK/pre" 0.4.0-rc.1 0.4.0-rc.1

check "the tag is the version" pass "$(passes bash "$SCRIPT" v0.3.0 "$WORK/same")"
check "v0.3.2 on a 0.3.0 checkout is refused" fail "$(passes bash "$SCRIPT" v0.3.2 "$WORK/same")"
check "it says why" pass "$(said "tag v0.3.2 doesn't match the version, 0.3.0")"
check "a prerelease of the version is another version" fail "$(passes bash "$SCRIPT" v0.3.0-rc.1 "$WORK/same")"
check "a prerelease tag that is the version" pass "$(passes bash "$SCRIPT" v0.4.0-rc.1 "$WORK/pre")"
check "a desktop left behind is refused" fail "$(passes bash "$SCRIPT" v0.3.1 "$WORK/desktop-behind")"
check "it names the desktop manifest" pass "$(said "desktop/Cargo.toml version is '0.3.0'")"
check "no tag is a usage error" fail "$(passes bash "$SCRIPT")"

# job <name> prints one job of the release workflow, comments left out.
job() {
  awk -v want="  $1:" '
    /^  [A-Za-z0-9_-]+:/ { inside = ($0 == want) }
    inside && $0 !~ /^ *#/ { print }
  ' "$WORKFLOW"
}

job version > "$WORK/out"
# shellcheck disable=SC2016 # the workflow's text, not an expansion
check "the version job checks the pushed tag" pass "$(said 'run: bash scripts/release-tag-check.sh "$REF_NAME"')"
job build > "$WORK/out"
check "build waits for the version job" pass "$(said 'needs: [version, signing-team]')"
# build's own if: replaces the default "every need succeeded", so it has to name the version job.
check "build runs only when the version job succeeded" pass "$(said "needs.version.result == 'success'")"
job desktop > "$WORK/out"
check "desktop waits for the version job" pass "$(said 'needs: version')"

exit "$fail"
