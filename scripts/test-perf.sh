#!/usr/bin/env bash
# Tests what scripts/perf.sh passes and fails, with a fake spectra, hyperfine and perf-report: the
# real ones take minutes to build. ci.yml's `perf` job runs those.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
fail=0
tmp="$(mktemp -d "${TMPDIR:-/tmp}/test-perf.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/tools"

# A spectra whose `load` takes $1 seconds by its version. Its daemon ends by itself when $2 is `dies`.
fake_spectra() {
  cat >"$tmp/spectra-$1-$2" <<SH
#!/usr/bin/env bash
case "\$*" in
  version) echo "$1" ;;
  "daemon run --no-notify")
    mkdir -p "\$SPECTRA_DAEMON_DIR"
    echo "\$\$" >"\$SPECTRA_DAEMON_DIR/pid"
    echo "\$\$" >>"$tmp/daemons"
    exec sleep 60 ;;
  "daemon status --json")
    [ "$2" = lives ] || [ ! -e "\$HOME/timed" ] || exit 3
    echo "{\"pid\":\$(cat "\$SPECTRA_DAEMON_DIR/pid")}" ;;
esac
SH
  chmod +x "$tmp/spectra-$1-$2"
}

# Writes hyperfine 2.0's format, one run of each command, all as slow as the spectra on PATH says.
cat >"$tmp/tools/hyperfine" <<'SH'
#!/usr/bin/env bash
touch "$HOME/timed"
names=()
while [ $# -gt 0 ]; do
  case $1 in
    --export-json) out=$2; shift ;;
    -n) names+=("$2"); shift ;;
  esac
  shift
done
printf '%s\n' "${names[@]}" | jq -R . | jq -s --argjson s "$(spectra version)" \
  '{schema_version: 2, results: map({command: "x", name: ., measurements: [{time_wall_clock: {value: $s, unit: "second"}}]})}' >"$out"
SH
# Exits with $VERDICT, or 9 when it isn't given 12 files of each side.
cat >"$tmp/tools/perf-report" <<'SH'
#!/usr/bin/env bash
main=0 change=0
for arg in "$@"; do
  case $arg in */main-*.json) main=$((main + 1)) ;; */change-*.json) change=$((change + 1)) ;; esac
done
[ "$main $change" = "12 12" ] || exit 9
exit "$VERDICT"
SH
chmod +x "$tmp"/tools/*

# expect NAME CODE TEXT VERDICT MAIN CHANGE     MAIN can be --ceiling
expect() {
  local name=$1 want=$2 text=$3 verdict=$4 main=$5 change=$tmp/spectra-$6 got=0
  [[ $main == --ceiling ]] || main=$tmp/spectra-$main
  PATH="$tmp/tools:$PATH" VERDICT=$verdict bash "$HERE/perf.sh" "$main" "$change" >"$tmp/out" 2>&1 || got=$?
  if [[ $got == "$want" ]] && grep -qF "$text" "$tmp/out"; then
    echo "PASS: $name"
  else
    echo "FAIL: $name: exit $got, want $want with '$text'"
    cat "$tmp/out"
    fail=1
  fi
}

fake_spectra 0.010 lives
fake_spectra 0.100 lives
fake_spectra 0.915 lives
fake_spectra 0.010 dies

expect "nothing slower" 0 "10 ms, ceiling 100 ms" 0 0.010-lives 0.010-lives
expect "load at its ceiling" 0 "100 ms, ceiling 100 ms" 0 0.010-lives 0.100-lives
expect "a limit crossed" 4 "10 ms, ceiling 100 ms" 4 0.010-lives 0.010-lives
expect "load as slow as in #1363, and main too" 1 "over its ceiling" 0 0.915-lives 0.915-lives
expect "perf-report without an answer" 2 "10 ms, ceiling 100 ms" 2 0.010-lives 0.010-lives
expect "a daemon that went away" 1 "the daemon of change stopped" 0 0.010-lives 0.010-dies
expect "ceiling: fast" 0 "10 ms, ceiling 100 ms" 9 --ceiling 0.010-lives
expect "ceiling: as slow as in #1363" 1 "915 ms, ceiling 100 ms" 9 --ceiling 0.915-lives
expect "ceiling: a daemon that went away" 1 "the daemon of change stopped" 9 --ceiling 0.010-dies

while read -r pid; do
  if kill -0 "$pid" 2>/dev/null; then
    echo "FAIL: daemon $pid still runs"
    fail=1
  fi
done <"$tmp/daemons"

# The names in the limits are the names perf.sh gives its commands: perf-report refuses others.
if diff <(jq -r '.limits[].name' "$HERE/perf-limits.json" | sort) <(sed -n 's/^ *-n "\([^"]*\)".*/\1/p' "$HERE/perf.sh" | sort -u); then
  echo "PASS: every command has a limit"
else
  echo "FAIL: scripts/perf-limits.json and scripts/perf.sh name different commands"
  fail=1
fi
exit "$fail"
