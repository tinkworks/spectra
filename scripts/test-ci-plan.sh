#!/usr/bin/env bash
# Tests ci-verdict.toml (which changes need ci.yml's macOS `test` job) and scripts/ci-plan.sh. Uses the
# pinned ci-verdict, or the one CI_VERDICT names.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
fail=0

pass_or_fail() {
  if [[ $2 == "$3" ]]; then
    echo "PASS: $1 -> $2"
  else
    echo "FAIL: $1 -> $3, want $2"
    fail=1
  fi
}

# plan WANT PATH...: whether a change to exactly those paths runs `test`.
plan() {
  local want=$1 got
  shift
  got=$(printf '%s\0' "$@" | bash "$HERE/ci-plan.sh" plan | jq -r .checks.test.run) || got=error
  pass_or_fail "plan $*" "$want" "$got"
}

plan false docs/index.md README.md mkdocs.yml
plan false .github/workflows/tlc.yml
plan false scripts/dist.sh scripts/release-tap.sh packaging/homebrew/spectra.rb
plan false THIRD_PARTY_NOTICES scripts/release-check.sh
plan false verification/tla/README.md
plan true crates/base/src/lib.rs
plan true desktop/src/main.rs
plan true contract/cases/diff/json/expected.stdout
plan true docs/index.md crates/sys/src/lib.rs
plan true .github/workflows/ci.yml
plan true .github/actions/rust-toolchain/action.yml
plan true ci-verdict.toml
# Files outside crates/ that tests read.
plan true docs/reference/command-schemas.md
plan true packaging/release/spectra-release.pub
plan true verification/tla/DaemonLifecycleTraces.tla
# Run by another script, not named in ci.yml.
plan true scripts/cargo-heal.sh
# Nothing covers it, so it runs.
plan true some-new-file
plan true 'crates/x/ü.rs'

# Every script ci.yml's `test` job names runs `test` when it changes.
scripts=$(awk '/^  [a-z][a-z0-9-]*:$/ { on = ($0 == "  test:") } on && !/^ *#/' "$ROOT/.github/workflows/ci.yml" |
  grep -oE 'scripts/[A-Za-z0-9_./-]+\.sh' | sort -u)
[[ -n $scripts ]] || { echo "FAIL: found no script in ci.yml's test job"; fail=1; }
for script in $scripts; do
  plan true "$script"
done

# compare WANT RESULT PATH: the annotation for a run of `test` that ended so.
compare() {
  local want=$1 result=$2 path=$3 got
  got=$(printf '%s\0' "$path" | GITHUB_STEP_SUMMARY=/dev/null bash "$HERE/ci-plan.sh" compare "$result") || got=error
  pass_or_fail "compare $result $path" "$want" "${got%% title=*}/$(grep -oE 'runs test|would skip test' <<<"$got" || true)"
}

compare '::notice/would skip test' success docs/index.md
compare '::warning/would skip test' failure docs/index.md
compare '::notice/would skip test' cancelled docs/index.md
compare '::notice/runs test' failure crates/base/src/lib.rs

if bash "$HERE/ci-plan.sh" compare </dev/null >/dev/null 2>&1; then
  echo "FAIL: compare without a result should fail"
  fail=1
fi
exit "$fail"
