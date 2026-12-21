#!/usr/bin/env bash
# Whether a pull request needs CodeQL (ci.yml's `codeql-scope` job, #1348).
#
#   git -c core.quotePath=false diff -z --no-renames --name-only BASE HEAD | scripts/codeql-scope.sh
#
# Reads NUL-separated paths: git prints a path with a non-ASCII byte, a quote, a backslash or a
# control character C-quoted unless it is told not to, and -z leaves every byte as it is. A path
# that starts with a double quote is a quoted one that got through anyway: it can't be classified,
# so it counts as in scope. Prints `codeql=true|false`: whether any changed path is one CodeQL reads. ci.yml's
# `codeql-analysis` job analyzes two languages with build-mode none: Rust, which it extracts from
# every cargo project in the checkout (the sources, manifests and lockfiles, the toolchain pin and
# cargo config), and Actions (the workflows and every action.yml). agent/ is Java, which the job
# does not analyze. Pushes to main and manual runs don't call this: they always run CodeQL. The
# workflow fails safe: if this script fails, CodeQL runs.
set -euo pipefail

affects_codeql() {
  case $1 in
    '"'*) return 0 ;;
    crates/* | desktop/* | .github/* | .cargo/*) return 0 ;;
    Cargo.toml | Cargo.lock | rust-toolchain.toml | scripts/codeql-scope.sh) return 0 ;;
    *.rs | */Cargo.toml | */Cargo.lock | action.yml | action.yaml | */action.yml | */action.yaml) return 0 ;;
    *) return 1 ;;
  esac
}

if [[ $# -gt 0 ]]; then
  echo "usage: scripts/codeql-scope.sh < changed-paths (NUL-separated)" >&2
  exit 2
fi

codeql=false
while IFS= read -r -d '' path || [[ -n $path ]]; do
  if affects_codeql "$path"; then
    codeql=true
  fi
done
echo "codeql=$codeql"
