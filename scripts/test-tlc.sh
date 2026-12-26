#!/usr/bin/env bash
# Tests scripts/tlc.sh: a check that could not run must fail, and each property of a model must
# catch the mutant that breaks the rule it protects (a mutant that passes means the property, or
# the checker, no longer checks it).
# Needs what scripts/tlc.sh needs. The mutants' perl substitutions keep `$` in single quotes.
# shellcheck disable=SC2016
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
MODELS="$HERE/../verification/tla"
work=
trap 'rm -rf "${work:-}"' EXIT
work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/test-tlc.XXXXXX")
failures=0

# copy <name>: a fresh copy of the models in $work/<name>.
copy() {
  mkdir -p "$work/$1"
  cp "$MODELS"/*.tla "$MODELS"/*.cfg "$work/$1/"
}

# edit <file> <perl substitution>: fails when it changes nothing.
edit() {
  cp "$1" "$work/before"
  perl -0pi -e "$2" "$1"
  ! cmp -s "$work/before" "$1"
}

# expect <name> <exit code> <text> [model...]: tlc.sh on the copy must end so and say so.
expect() {
  local name=$1 want=$2 text=$3 rc=0
  shift 3
  TLA_SPECS_DIR="$work/$name" "$HERE/tlc.sh" "$@" >"$work/$name.log" 2>&1 || rc=$?
  if [ "$rc" -eq "$want" ] && grep -qF -- "$text" "$work/$name.log"; then
    echo "ok   $name: $text"
  else
    echo "FAIL $name: exit $rc, expected $want and \"$text\":" >&2
    tail -20 "$work/$name.log" >&2
    failures=$((failures + 1))
  fi
}

# mutant <name> <spec> <model> <text the checker must print> <perl substitution on the PlusCal>
mutant() {
  copy "$1"
  if edit "$work/$1/$2.tla" "$5"; then
    expect "$1" 1 "$4" "$3"
  else
    echo "FAIL $1: the substitution matched nothing" >&2
    failures=$((failures + 1))
  fi
}

# broken <name> <exit code> <text> <file> <perl substitution>: MCPublishCrates with one file broken.
broken() {
  copy "$1"
  if edit "$work/$1/$4" "$5"; then
    expect "$1" "$2" "$3" MCPublishCrates
  else
    echo "FAIL $1: the substitution matched nothing" >&2
    failures=$((failures + 1))
  fi
}

copy unchanged
expect unchanged 0 'No error has been found.' MCPublishCrates

# What could not be checked fails.
P=PublishCrates
M=MCPublishCrates
broken config-empty 1 'gives the constant `Crates` no value' "$M.cfg" 's/.*//s'
broken config-no-properties 1 'did not report an invariant or property that it checked' "$M.cfg" 's/INVARIANTS.*//s'
broken config-commented-out 1 'did not report an invariant or property that it checked' "$M.cfg" 's/INVARIANTS(.*)/INVARIANTS (*$1*)/s'
broken config-nested-comment 1 'did not report an invariant or property that it checked' "$M.cfg" \
  's/INVARIANTS(.*)/(* (* nested *) INVARIANTS$1*)/s'
# The config names one, but no invariant or action property comes of it: a state predicate as a
# property is about the first state only.
broken property-not-checked 1 'did not report an invariant or property that it checked' "$M.cfg" \
  's/INVARIANTS.*/PROPERTY Init/s'
broken config-no-spec 1 "tlc model failed: $M" "$M.cfg" 's/SPECIFICATION Spec//'
broken unknown-invariant 1 'NoSuchInvariant' "$M.cfg" 's/AtMostOnce/NoSuchInvariant/'
broken unknown-property 1 'NoSuchProperty' "$M.cfg" 's/EventuallyPublished/NoSuchProperty/'
broken properties-do-not-parse 1 "tlc model failed: $M" "$M.tla" 's/AtMostOnce ==/AtMostOnce == (/'
broken pluscal-does-not-parse 2 'does not translate' "$P.tla" 's/end while;/end whle;/'
broken no-translation-markers 2 'does not translate' "$P.tla" 's/end algorithm;//'
broken no-initial-state 1 "tlc model failed: $M" "$P.tla" 's/pre \\in Closed,/pre \\in {},/'
copy unknown-model
expect unknown-model 1 'no MCNoSuchModel.cfg' MCNoSuchModel
mkdir "$work/no-models"
expect no-models 2 'no MC*.cfg'

# Downloads that fail or differ from the pins, from an empty tools directory.
copy tool-missing
mkdir "$work/fake"
printf '#!/bin/sh\nexit 22\n' >"$work/fake/curl"
chmod +x "$work/fake/curl"
TLALA='' PATH="$work/fake:$PATH" RETRY_DELAYS=0 TLA_TOOLS_DIR="$work/tools" \
  expect tool-missing 2 'no tlala: tlala 0.1.3 could not be fetched' MCPublishCrates
copy tool-replaced
printf '#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\necho other >"$2"\n' >"$work/fake/curl"
TLALA='' PATH="$work/fake:$PATH" RETRY_DELAYS=0 TLA_TOOLS_DIR="$work/tools" \
  expect tool-replaced 2 'could not be fetched' MCPublishCrates

# PublishCrates: one mutant per invariant and property.
mutant fault-budget-ignored "$P" "$M" 'Invariant TypeOK is violated' \
  's/await faults < MaxFaults;/await faults <= MaxFaults;/'
mutant uploads-again "$P" "$M" 'Invariant AtMostOnce is violated' \
  's/if cur \\in registry then/if cur \\in pre then/'
mutant uploads-published "$P" "$M" 'Invariant PrePublishedUntouched is violated' \
  's/todo \\cap index = \{\}/todo \\cap (index \\ pre) = {}/; s/if cur \\in registry then/if cur \\in registry \\ pre then/'
mutant any-order "$P" "$M" 'Invariant DependenciesFirst is violated' \
  's/Ready\(left\) == .*?\n/Ready(left) == left\n/; s/await Deps\[cur\] \\subseteq index;/await TRUE;/'
mutant index-ahead "$P" "$M" 'Invariant IndexFollowsRegistry is violated' \
  's/with c \\in registry \\ index do/with c \\in Crates \\ index do/'
mutant succeeds-early "$P" "$M" 'Invariant SuccessMeansComplete is violated' \
  's/elsif excludes \\cup \{named\} = Crates then/elsif TRUE then/'
mutant script-may-stop "$P" "$M" 'Temporal property EventuallyPublished is violated' \
  's/fair process Script/process Script/'

# HelperTokens: one mutant per rule of the token flow.
H=HelperTokens
C=MCHelperTokens
E=MCHelperTokensEviction
U=MCHelperTokensEvictionUids
mutant token-kept-in-store "$H" "$C" 'Invariant SingleUse is violated' \
  's/    store\[method\] := \{b \\in store\[method\] : b.id \/= reqId\};\n//'
mutant take-after-rate-limit "$H" "$C" 'Invariant SingleUse is violated' \
  's/(RateLimit:\n    either\n        )Done\(\);/${1}store[method] := store[method] \\cup (IF tok = NoToken THEN {} ELSE {tok});\n        Done();/'
mutant take-after-busy "$H" "$C" 'Invariant SingleUse is violated' \
  's/(if mutex \/= "free" then\n        )Done\(\);/${1}store[method] := store[method] \\cup (IF tok = NoToken THEN {} ELSE {tok});\n        Done();/'
mutant no-fact-check "$H" "$C" 'Invariant NoActOnChangedTarget is violated' \
  's/ \/\\ gen\[tok.pid\] = tok.gen then/ then/'
mutant no-expiry-check "$H" "$C" 'Invariant NoExpiredToken is violated' \
  's/ \/\\ at < tok.expires//'
mutant no-uid-check "$H" "$C" 'Invariant BoundToUid is violated' \
  's/ \/\\ tok.uid = uid//'
mutant one-store "$H" "$C" 'Invariant NoCrossMethodToken is violated' \
  's/store\[m\] := after;/store["terminate"] := Put(store["terminate"], b);/'
mutant no-eviction "$H" "$E" 'Invariant AtMostFourLive is violated' \
  's/IF Cardinality\(mine\) >= MaxLive/IF Cardinality(mine) > MaxLive/'
mutant binds-wrong-uid "$H" "$C" 'Invariant BoundToUid is violated' \
  's/(with b = \[id \|-> nextId, method \|-> m, uid \|-> )u,/${1}(CHOOSE x \\in Uids : TRUE),/'
mutant binds-wrong-target "$H" "$C" 'Invariant NoActOnChangedTarget is violated' \
  's/(with b = \[id \|-> nextId, method \|-> m, uid \|-> u, pid \|-> )p,/${1}(CHOOSE x \\in Pids : TRUE),/'
mutant eviction-drops-other-uids "$H" "$U" 'Invariant EvictsOldest is violated' \
  's/\(live \\ \{Oldest\(mine\)\}\)/(mine \\ {Oldest(mine)})/'
mutant evicts-newest "$H" "$E" 'Invariant EvictsOldest is violated' \
  's/b.created < c.created \\\/ \(b.created = c.created/b.created > c.created \\\/ (b.created = c.created/'
mutant busy-check-skipped "$H" "$C" 'Invariant OneChangeInFlight is violated' \
  's/if mutex \/= "free" then/if FALSE then/'
# DaemonLifecycle: one mutant per invariant and property. The two liveness mutants break only
# their own property: a slot that never reaches Done once its socket is released, and a client
# that is never served.
L=DaemonLifecycle
ML=MCDaemonLifecycle
copy daemon-unchanged
expect daemon-unchanged 0 'No error has been found.' $ML MCDaemonLifecycleTraces
mutant tick-budget-ignored "$L" "$ML" 'Invariant TypeOK is violated' \
  's/ticks < MaxTicks;/ticks <= MaxTicks;/'
mutant lock-ignored "$L" "$ML" 'Invariant SingleInstance is violated' \
  's/if lock = None then/if TRUE then/'
mutant tick-after-stop "$L" "$ML" 'Invariant NoTickAfterShutdown is violated' \
  's/await tick\[self\] = "none";/await TRUE;/'
mutant watch-starts-before-lock "$L" "$ML" 'Invariant OnlyTheLockHolderTicks is violated' \
  's/if lock = None then\n        lock := self;\n        socket := self;\n        watch\[self\] := "running";\n    else/watch[self] := "running";\n    if lock = None then\n        lock := self;\n        socket := self;\n    else/'
mutant shutdown-never-finishes "$L" "$ML" 'Temporal property ShutdownCompletes is violated' \
  's/lock := None;\nend process;/lock := None;\nStuck:\n    await FALSE;\nend process;/'
mutant client-never-served "$L" "$ML" 'Temporal property Reconnects is violated' \
  's/conns := conns \\cup \{self\};/skip;/g'

# Trace validation: a recorded event the model cannot take is a deadlock at that event: a tick
# before the daemon started, a tick in a daemon the lock refused, a dial before the spawn.
T=DaemonLifecycleTraces
MT=MCDaemonLifecycleTraces
mutant trace-tick-before-start "$T" "$MT" 'Deadlock reached' \
  's/(\[p \|-> 1, e \|-> "start"\],)/[p |-> 11, e |-> "tick"],\n        $1/'
mutant trace-tick-in-refused-daemon "$T" "$MT" 'Deadlock reached' \
  's/(\[p \|-> 2, e \|-> "refused"\],)/$1\n        [p |-> 12, e |-> "tick"],/'
mutant trace-dial-before-spawn "$T" "$MT" 'Deadlock reached' \
  's/\[p \|-> 21, e \|-> "spawn", s \|-> 1\],\n        \[p \|-> 21, e \|-> "poll"\],\n        \[p \|-> 1, e \|-> "start"\]/[p |-> 21, e |-> "dial"],\n        [p |-> 1, e |-> "start"]/'

if [ "$failures" -gt 0 ]; then
  echo "$failures test(s) failed" >&2
  exit 1
fi
echo "scripts/tlc.sh: all tests passed"
