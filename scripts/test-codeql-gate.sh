#!/usr/bin/env bash
# Tests scripts/codeql-scope.sh (which pull requests run CodeQL) and scripts/ci-ok.sh (the gate
# that accepts CodeQL's skip from that filter and no other skip).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
fail=0

# scope WANT PATH...: the scope for a change touching exactly those paths.
scope() {
  local want="codeql=$1" got
  shift
  got=$(printf '%s\0' "$@" | bash "$HERE/codeql-scope.sh")
  if [[ $got == "$want" ]]; then
    echo "PASS: scope $* -> $want"
  else
    echo "FAIL: scope $* -> $got, want $want"
    fail=1
  fi
}

scope true crates/base/src/lib.rs
scope true crates/flow/fuzz/Cargo.toml
scope true desktop/src/app.rs
scope true .github/workflows/ci.yml
scope true .github/actions/rust-toolchain/action.yml
scope true Cargo.toml
scope true Cargo.lock
scope true rust-toolchain.toml
scope true .cargo/config.toml
scope true scripts/codeql-scope.sh
scope true scripts/testdata/check-cache-save/good/actions/tool/action.yml
scope true tools/new/Cargo.toml
scope true examples/demo.rs
scope true docs/index.md crates/sys/src/darwin.rs
scope false docs/index.md README.md mkdocs.yml
scope false agent/src/main/java/dev/spectra/Agent.java agent/spectra-agent.jar
scope false contract/cases/unsupported/vmmap/expected.stdout
scope false scripts/dist.sh scripts/test-codeql-gate.sh
scope false .config/nextest.toml
scope false

# A path of a real change as ci.yml's `codeql-scope` step reads it: git's own diff output, through
# the same command. A path git would quote (non-ASCII, quote, backslash, tab, newline) must still
# count; a quoted path used to match no pattern, so CodeQL was skipped.
scope_in_repo() {
  local path=$1 repo got
  repo=$(mktemp -d "${TMPDIR:-/tmp}/codeql-scope.XXXXXX")
  (
    cd "$repo"
    git init -q .
    git config user.email t@example.invalid
    git config user.name t
    git commit -q --allow-empty -m base
    mkdir -p "$(dirname "$path")"
    printf x >"$path"
    git add -A
    git commit -q -m change
  )
  got=$(cd "$repo" && git -c core.quotePath=false diff -z --no-renames --name-only HEAD^1 HEAD | bash "$HERE/codeql-scope.sh")
  rm -rf "$repo"
  if [[ $got == codeql=true ]]; then
    echo "PASS: git diff of ${path@Q} -> codeql=true"
  else
    echo "FAIL: git diff of ${path@Q} -> $got, want codeql=true"
    fail=1
  fi
}

scope_in_repo '.github/workflows/é.yml'
scope_in_repo 'dïr/action.yml'
scope_in_repo 'crates/x/ü.rs'
scope_in_repo $'crates/x/a\tb.rs'
scope_in_repo 'crates/x/a"b.rs'
scope_in_repo 'crates/x/a\b.rs'
scope_in_repo $'crates/x/a\nb.rs'
scope true '"crates/x/\303\274.rs"'
scope false 'docs/é.md'

if printf 'x\n' | bash "$HERE/codeql-scope.sh" --bogus >/dev/null 2>&1; then
  echo "FAIL: scope with an unknown argument should fail"
  fail=1
fi

# gate WANT SCOPE_RESULT SCOPE_CODEQL CODEQL_RESULT [JOB=RESULT...]: ci-ok on that needs context
# (`test` succeeded unless a JOB=RESULT overrides it). WANT is pass or fail.
gate() {
  local want=$1 scope_result=$2 scope_codeql=$3 codeql_result=$4 results got
  shift 4
  results=$(jq -n --arg sr "$scope_result" --arg sc "$scope_codeql" --arg cr "$codeql_result" '{
    "codeql-scope": {result: $sr, outputs: (if $sc == "" then {} else {codeql: $sc} end)},
    "codeql-analysis": {result: $cr, outputs: {}},
    "test": {result: "success", outputs: {}}
  }')
  for kv in "$@"; do
    results=$(jq --arg k "${kv%%=*}" --arg v "${kv#*=}" '.[$k] = {result: $v, outputs: {}}' <<<"$results")
  done
  if RESULTS=$results bash "$HERE/ci-ok.sh" >/dev/null 2>&1; then got=pass; else got=fail; fi
  if [[ $got == "$want" ]]; then
    echo "PASS: gate scope=$scope_result/$scope_codeql codeql=$codeql_result $* -> $want"
  else
    echo "FAIL: gate scope=$scope_result/$scope_codeql codeql=$codeql_result $* -> $got, want $want"
    fail=1
  fi
}

gate pass success true success
gate pass success false skipped
gate pass success false success
gate fail success true skipped
gate fail success "" skipped
gate fail failure "" skipped
gate fail skipped "" skipped
gate fail success false failure
gate fail success false cancelled
gate fail success true cancelled
gate fail success false skipped test=skipped
gate fail success false skipped test=failure
gate fail success true success test=cancelled
gate fail failure "" success

# The filter's skip is accepted only for codeql-analysis: another job skipped beside it fails.
if RESULTS='{"test":{"result":"skipped"}}' bash "$HERE/ci-ok.sh" >/dev/null 2>&1; then
  echo "FAIL: gate with no codeql-scope and a skipped job should fail"
  fail=1
fi
if RESULTS='{"codeql-analysis":{"result":"skipped"}}' bash "$HERE/ci-ok.sh" >/dev/null 2>&1; then
  echo "FAIL: gate with a skipped codeql-analysis and no codeql-scope should fail"
  fail=1
fi
if bash "$HERE/ci-ok.sh" >/dev/null 2>&1; then
  echo "FAIL: gate without RESULTS should fail"
  fail=1
fi
exit "$fail"
