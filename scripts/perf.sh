#!/usr/bin/env bash
# Times a small set of spectra commands for two builds and says which differences are real (#1370).
#
#   scripts/perf.sh MAIN CHANGE [OUT]     two spectra binaries; OUT keeps hyperfine's files
#   scripts/perf.sh --ceiling BINARY      only: does `spectra load` through its daemon stay under 100 ms?
#
# Each round times the whole set once for each build with `hyperfine -N`, and chance decides which
# build goes first, so what else the machine does meets both. perf-report compares the rounds.
# Each build has a daemon and a home of its own; yours is neither asked nor written.
#
# #1363 was slow on macOS only, where comparing two builds costs too much of the one macOS job; it
# runs --ceiling on the binary it has.
#
# Exit 1: `spectra load` through the change's daemon takes over 100 ms, or a step failed.
# Otherwise perf-report's code: 4 is a metric SLOWER by more than scripts/perf-limits.json allows.
# Needs hyperfine, jq and, to compare, perf-report on PATH (docs/development/performance.md).
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROUNDS=12 # each side; 6 is the fewest that can decide four metrics, 20 the most perf-report reads
LOAD_LIMIT_MS=100

usage() {
  echo "usage: scripts/perf.sh MAIN CHANGE [OUT] | --ceiling BINARY" >&2
  exit 2
}
tools=(hyperfine jq)
case ${1:-} in
  --ceiling) [[ $# -eq 2 ]] || usage ;;
  -*) usage ;;
  *)
    [[ $# -eq 2 || $# -eq 3 ]] || usage
    tools+=(perf-report)
    ;;
esac
for tool in "${tools[@]}"; do
  command -v "$tool" >/dev/null || { echo "perf: $tool is not on PATH" >&2; exit 2; }
done

work=
pids=()
# shellcheck disable=SC2317,SC2329 # the trap runs it
cleanup() {
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "${work:-}"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
work=$(mktemp -d /tmp/spectra-perf.XXXXXX) # short: a socket's path has about 100 bytes

# become SIDE COMMAND...: replaces this shell with it, in that side's home, with its daemon and its
# binary (first on PATH). `as` runs it and comes back.
become() {
  local home=$work/$1
  shift
  exec env -u SPECTRA_NO_DAEMON HOME="$home" SPECTRA_DAEMON_DIR="$home/d" SPECTRA_DAEMON_LOG="$home/daemon.jsonl" \
    PATH="$home/bin:$PATH" "$@"
}
as() { (become "$@"); }

# daemon_pid SIDE: the pid of the daemon that answers there; empty when none does.
daemon_pid() { as "$1" spectra daemon status --json 2>/dev/null | jq -r '.pid // empty' 2>/dev/null || true; }

# start SIDE BINARY
start() {
  local side=$1 pid
  mkdir -p "$work/$side/bin"
  cp "$2" "$work/$side/bin/spectra"
  chmod +x "$work/$side/bin/spectra"
  become "$side" spectra daemon run --no-notify >"$work/$side/daemon.out" 2>&1 &
  pid=$!
  pids+=("$pid")
  for _ in {1..100}; do
    [[ $(daemon_pid "$side") == "$pid" ]] && return
    sleep 0.1
  done
  echo "perf: the daemon of $side doesn't answer:" >&2
  cat "$work/$side/daemon.out" >&2
  return 1
}

# still SIDE PID: fails unless that daemon answers. A `load` that finds none measures by itself and
# doesn't say so.
still() {
  [[ $(daemon_pid "$1") == "$2" ]] || { echo "perf: the daemon of $1 stopped during the runs" >&2; exit 1; }
}

# ceiling FILE...: whether the median `load` through the daemon in hyperfine's files is low enough.
ceiling() {
  local ms
  ms=$(jq -s '[.[].results[] | select((.name // .command) == "load, daemon") | (.times // [.measurements[].time_wall_clock.value])[]]
    | sort | (.[(length - 1) / 2 | floor] + .[length / 2 | floor]) / 2 * 1000 | . * 10 | round / 10' "$@")
  echo "spectra load through the daemon: $ms ms, ceiling $LOAD_LIMIT_MS ms"
  jq -en "$ms <= $LOAD_LIMIT_MS" >/dev/null && return
  echo "perf: spectra load through the daemon is over its ceiling (#1363)" >&2
  return 1
}

if [[ $1 == --ceiling ]]; then
  start change "$2"
  as change hyperfine -N --warmup 3 --runs "$ROUNDS" --style none --ignore-failure=3,4 --export-json "$work/load.json" \
    -n "load, daemon" "spectra load"
  still change "${pids[0]}"
  ceiling "$work/load.json"
  exit
fi

out=${3:-$work/out}
mkdir -p "$out"
rm -f "$out"/main-*.json "$out"/change-*.json

# round SIDE FILE: the set, once each. `load` exits 3 or 4 when it holds or backs off a job.
round() {
  as "$1" hyperfine -N --runs 1 --style none --ignore-failure=3,4 --export-json "$2" \
    -n "load, daemon" "spectra load" \
    -n "load, no daemon, -sample 0" "spectra load --no-daemon -sample 0" \
    -n "snapshot" "spectra snapshot" \
    -n "process" "spectra process"
}

start main "$1"
start change "$2"
echo "main:   $(as main spectra version)"
echo "change: $(as change spectra version)"

# The first round fills caches and gives each daemon its first CPU reading; it doesn't count.
round main "$work/warm-up.json"
round change "$work/warm-up.json"
for i in $(seq "$ROUNDS"); do
  order=(main change)
  ((RANDOM % 2)) && order=(change main)
  for side in "${order[@]}"; do
    round "$side" "$out/$side-$i.json"
  done
done

still main "${pids[0]}"
still change "${pids[1]}"

status=0
perf-report compare --limits "$HERE/perf-limits.json" --main "$out"/main-*.json --change "$out"/change-*.json || status=$?

# main's numbers can't show a slowness that main already has, so this one has a ceiling too.
ceiling "$out"/change-*.json || [[ $status -ne 0 ]] || status=1
exit "$status"
