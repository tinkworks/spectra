#!/usr/bin/env bash
# ci.yml's `ci-ok` gate: passes only when every job it needs succeeded.
#
#   RESULTS='${{ toJSON(needs) }}' scripts/ci-ok.sh
#
# One skip is accepted: `codeql-analysis` skipped because `codeql-scope` succeeded and found no
# path CodeQL reads (its output `codeql` is "false", #1348). Any other skip fails the gate:
# required jobs never skip on their own, so a skip means a job they need failed. A CodeQL that
# failed, was cancelled, or skipped for any other reason fails it too.
set -euo pipefail

: "${RESULTS:?RESULTS must hold the needs context as JSON}"
jq -r 'to_entries[] | "\(.key): \(.value.result)"' <<<"$RESULTS"
jq -e '
  (.["codeql-scope"].result == "success" and .["codeql-scope"].outputs.codeql == "false") as $no_codeql
  | all(to_entries[]; .value.result == "success"
      or (.key == "codeql-analysis" and .value.result == "skipped" and $no_codeql))
' <<<"$RESULTS" >/dev/null
