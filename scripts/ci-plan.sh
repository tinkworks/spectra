#!/usr/bin/env bash
# Whether a change needs ci.yml's macOS `test` job, by ci-verdict.toml (#1316). Advice only: nothing
# is skipped by it yet.
#
#   git -c core.quotePath=false diff -z --no-renames --name-only BASE HEAD | scripts/ci-plan.sh plan
#   ... | scripts/ci-plan.sh compare RESULT     RESULT: how `test` ended, needs.test.result
#
# Reads NUL-separated paths. `plan` prints ci-verdict's plan, one line of JSON. `compare` says in one
# annotation, and in the job summary, what the plan would have done to this run: `test` failing where
# the plan skips it is the case to look at, since the plan may have missed a file `test` reads.
#
# The paths are listed here, not by `ci-verdict plan --base`: with two commits it leaves out edits to
# ci.yml outside the job that asks, so a plan job would not see a change to `test`'s own steps.
#
# CI_VERDICT names a ci-verdict binary to use; otherwise the pinned release is downloaded and checked.
# To bump it, change its version and the SHA-256 in its .sha256 release asset.
set -euo pipefail
cd "$(dirname "$0")/.."

CI_VERDICT_VERSION=0.5.0
CI_VERDICT_SHA256=704c5ad8a817da5924dbf99c878f56127d6c00a0dfda910763781f759e5cd10e

usage() {
  echo "usage: scripts/ci-plan.sh plan | compare RESULT < changed-paths (NUL-separated)" >&2
  exit 2
}
case ${1:-} in
  plan) [[ $# -eq 1 ]] || usage ;;
  compare) [[ $# -eq 2 && -n $2 ]] || usage ;;
  *) usage ;;
esac

work=
trap 'rm -rf "${work:-}"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

if [[ -z ${CI_VERDICT:-} ]]; then
  if [[ "$(uname -s) $(uname -m)" != "Linux x86_64" ]]; then
    echo "ci-plan: only the Linux x86_64 binary is pinned; set CI_VERDICT to an installed ci-verdict" >&2
    exit 2
  fi
  work=$(mktemp -d)
  archive="ci-verdict-x86_64-unknown-linux-musl-v$CI_VERDICT_VERSION.tar.gz"
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 5 --max-time 60 -o "$work/$archive" \
    "https://github.com/tinkworks/ci-verdict/releases/download/v$CI_VERDICT_VERSION/$archive"
  if ! echo "$CI_VERDICT_SHA256  $work/$archive" | sha256sum --check --status; then
    echo "ci-plan: $archive doesn't have the pinned SHA-256 $CI_VERDICT_SHA256" >&2
    exit 1
  fi
  tar -xzf "$work/$archive" -C "$work" ci-verdict
  CI_VERDICT="$work/ci-verdict"
fi

plan=$("$CI_VERDICT" plan --paths -)
if [[ $1 == plan ]]; then
  printf '%s\n' "$plan"
  exit 0
fi

result=$2
run=$(jq -r '.checks.test.run' <<<"$plan")
case $run/$result in
  true/*) level=notice text="the plan runs test (it ended: $result)" ;;
  false/success) level=notice text="the plan would skip test, and test passed" ;;
  false/failure) level=warning text="the plan would skip test, but test failed: is it a file ci-verdict.toml misses, a flaky test or a red main?" ;;
  false/*) level=notice text="the plan would skip test, and this run says nothing about it (it ended: $result)" ;;
  *) echo "ci-plan: no answer for test in the plan: $plan" >&2; exit 1 ;;
esac
echo "::$level title=ci-plan::$text"
# The reason names a changed file, so it goes in a code block of JSON and never in the annotation.
{
  echo "## ci-plan: $text"
  echo
  echo '````json'
  jq . <<<"$plan"
  echo '````'
} >>"${GITHUB_STEP_SUMMARY:-/dev/stdout}"
