#!/usr/bin/env bash
# Checks the TLA+ design models, for .github/workflows/tlc.yml and for developers. No Java: dive
# translates the PlusCal and tlala, which answers as TLC does, checks the result.
#
#   scripts/tlc.sh                    # every verification/tla/MC*.cfg
#   scripts/tlc.sh MCPublishCrates    # the named models only
#
# A model is a frozen MC<Name>.tla (constants and properties) with its MC<Name>.cfg, extending a
# PlusCal spec in verification/tla. The PlusCal translation is not committed: the script copies the
# specs to a scratch directory and translates every algorithm there, so what is checked always
# matches the algorithm. A failing model does not stop the others; the script then exits 1. It
# exits 2 when it could not check at all: no tool, no model, a spec that does not translate.
#
# The tools are release binaries, kept in TLA_TOOLS_DIR (default ~/.cache/spectra/tla-tools) and
# checked against the pinned sha256 before every run. A release file can be replaced upstream
# (#1350). Then, and where there is no binary that runs, the script builds the same dive from
# its crates.io package, which cannot change: that needs cargo. tlala has only its binaries, which
# are static on Linux; TLALA names another one.
#
# TLA_SPECS_DIR (default verification/tla) and TLA_WORKERS (default: one per core) are for
# scripts/test-tlc.sh and busy machines.
set -euo pipefail

# Exact pins. Before a bump, compare with Java's TLC: docs/development/testing.md, "TLA+ models".
TLALA_VERSION=0.1.2
TLALA_URL="https://github.com/tinkworks/tlala/releases/download/v$TLALA_VERSION"
DIVE_VERSION=0.2.1
DIVE_CRATE_SHA256=e7f12df0466bc725cc09842297d5604580b223650d23e4aba2a4ccad14f9967f
DIVE_URL="https://github.com/jeffreykentjr/dive/releases/download/v$DIVE_VERSION"

# The release archive and its sha256 per platform; no dive archive: build from the crates.io package.
tlala_file='' tlala_sha='' dive_file='' dive_sha=''
case "$(uname -s) $(uname -m)" in
  "Linux x86_64")
    tlala_file=tlala-x86_64-unknown-linux-musl-v$TLALA_VERSION.tar.gz
    tlala_sha=beb17682953549527e102ed385a9b82013494675fa57313474cc4e7470c9b948
    dive_file=dive-v$DIVE_VERSION-x86_64-unknown-linux-gnu.tar.gz
    dive_sha=8abcda6054362f0a34fd7a72c026d3b058650e901ea4d29b196c6ffdb77d737b
    ;;
  "Linux aarch64")
    tlala_file=tlala-aarch64-unknown-linux-musl-v$TLALA_VERSION.tar.gz
    tlala_sha=f3f1e5e7c3291b699c037f4e5ee09ea9480ff8e0bdb0a520692f0633b6e85c76
    dive_file=dive-v$DIVE_VERSION-aarch64-unknown-linux-gnu.tar.gz
    dive_sha=0170fb6275727a0455186ad8f0fcaf0068b26eaacd9101980c9230793a3d9c87
    ;;
  "Darwin arm64")
    tlala_file=tlala-aarch64-apple-darwin-v$TLALA_VERSION.tar.gz
    tlala_sha=0b090851d215e1f0df02ceed946ecdf04044a104e34ca5c85470fbc31305cd32
    ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
specs=${TLA_SPECS_DIR:-$root/verification/tla}
tools=${TLA_TOOLS_DIR:-$HOME/.cache/spectra/tla-tools}

work=
trap 'rm -rf "${work:-}"' EXIT
work=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/tlc.XXXXXX")
mkdir -p "$work/bin" "$work/specs"

die() {
  echo "tlc.sh: $*" >&2
  exit 2
}

# fetch <url> <sha256> <file>: leaves the file only when it has that sha256. A kept copy is
# checked too, and downloaded again when it differs.
fetch() {
  local url=$1 want=$2 file=$3 got
  if [ -f "$file" ] && got=$(sha256sum "$file") && [ "${got%% *}" = "$want" ]; then
    return 0
  fi
  rm -f "$file"
  mkdir -p "$(dirname "$file")" || return 1
  "$root/scripts/retry.sh" curl --proto '=https' -fsSL -o "$work/download" "$url" || return 1
  got=$(sha256sum "$work/download") || return 1
  if [ "${got%% *}" != "$want" ]; then
    echo "tlc.sh: $url has sha256 ${got%% *}, pinned $want" >&2
    return 1
  fi
  mv "$work/download" "$file"
}

# runs <binary>: the binary in $work/bin is there and starts.
runs() {
  [ -x "$work/bin/$1" ] && "$work/bin/$1" --help >/dev/null
}

# tool <binary> <crate> <version> <crate sha256> <release url> <archive> <archive sha256>:
# puts the pinned binary in $work/bin.
tool() {
  local bin=$1 crate=$2 version=$3 crate_sha=$4 url=$5 archive=$6 sha=$7
  local built="$tools/$crate-$version-${crate_sha:0:12}"
  mkdir -p "$work/$bin"
  if [ -n "$archive" ] && fetch "$url/$archive" "$sha" "$tools/$archive"; then
    tar -xzf "$tools/$archive" -C "$work/$bin" || die "cannot unpack $archive"
    find "$work/$bin" -type f -name "$bin" -exec mv {} "$work/bin/$bin" \;
  fi
  # No usable binary: none for this platform, replaced upstream, or built for a newer glibc.
  if ! runs "$bin"; then
    if [ ! -x "$built/bin/$bin" ]; then
      echo "tlc.sh: building $crate $version from crates.io" >&2
      fetch "https://static.crates.io/crates/$crate/$crate-$version.crate" "$crate_sha" \
        "$tools/$crate-$version.crate" || die "no $bin: $crate $version could not be fetched"
      tar -xzf "$tools/$crate-$version.crate" -C "$work/$bin" || die "cannot unpack $crate"
      (cd "$root" && CARGO_TARGET_DIR="$work/$bin/target" cargo install --quiet --locked \
        --path "$work/$bin/$crate-$version" --root "$built") || die "no $bin: the build failed"
    fi
    cp "$built/bin/$bin" "$work/bin/$bin"
    runs "$bin" || die "$bin $version does not run"
  fi
}

# tlala_tool: puts $TLALA, or the pinned release's binary, in $work/bin.
tlala_tool() {
  if [ -n "${TLALA:-}" ]; then
    cp "$TLALA" "$work/bin/tlala" || die "no tlala: $TLALA"
  else
    [ -n "$tlala_file" ] || die "no tlala: no binary for $(uname -s) $(uname -m); build it and set TLALA"
    fetch "$TLALA_URL/$tlala_file" "$tlala_sha" "$tools/$tlala_file" ||
      die "no tlala: tlala $TLALA_VERSION could not be fetched"
    tar -xzf "$tools/$tlala_file" -C "$work/bin" tlala || die "cannot unpack $tlala_file"
  fi
  runs tlala || die "tlala does not run"
}

# checked_names <cfg>: how many invariants and properties the config names. tlala, as TLC, passes a
# config that names none.
checked_names() {
  perl -0777 -ne '
    s/\(\*.*?\*\)//gs; s/\\\*[^\n]*//g;
    my ($on, $n) = (0, 0);
    for (split) {
      if (/^(INVARIANTS?|PROPERTY|PROPERTIES)$/) { $on = 1 }
      elsif (/^(SPECIFICATION|INIT|NEXT|CONSTANTS?|(ACTION_)?CONSTRAINTS?|SYMMETRY|VIEW|ALIAS|POSTCONDITION|CHECK_DEADLOCK)$/) { $on = 0 }
      elsif ($on) { $n++ }
    }
    print $n' "$1"
}

# check <model>: 0 only when the checker says it finished, found no error, and saw a state.
check() {
  local model=$1 log="$work/$1.log" names
  if [ ! -f "$work/specs/$model.cfg" ] || [ ! -f "$work/specs/$model.tla" ]; then
    echo "no $model.cfg and $model.tla in $specs" >&2
    return 1
  fi
  names=$(checked_names "$work/specs/$model.cfg") || return 1
  if [ "${names:-0}" -eq 0 ]; then
    echo "$model.cfg names no invariant and no property" >&2
    return 1
  fi
  # Without --workers, a thread for each core.
  "$work/bin/tlala" check "$work/specs/$model.tla" --config "$work/specs/$model.cfg" \
    ${TLA_WORKERS:+--workers "$TLA_WORKERS"} 2>&1 | tee "$log" || return 1
  if ! grep -q '^Model checking completed\. No error has been found\.' "$log" ||
    ! grep -qE '(^|[^0-9,])[1-9][0-9,]* distinct states found' "$log"; then
    echo "$model: tlala did not report a completed check with at least one state" >&2
    return 1
  fi
}

if [ $# -gt 0 ]; then
  models=("$@")
else
  models=()
  for cfg in "$specs"/MC*.cfg; do
    [ -e "$cfg" ] || die "no MC*.cfg in $specs"
    models+=("$(basename "$cfg" .cfg)")
  done
fi

tlala_tool
tool dive dive-cli "$DIVE_VERSION" "$DIVE_CRATE_SHA256" "$DIVE_URL" "$dive_file" "$dive_sha"

cp "$specs"/*.tla "$specs"/*.cfg "$work/specs/"
for spec in "$work/specs"/*.tla; do
  if grep -qE -- '--(fair )?algorithm' "$spec"; then
    (cd "$work/specs" && "$work/bin/dive" translate --compat=tlc --write -nocfg -noold \
      "$(basename "$spec")") || die "$(basename "$spec"): the PlusCal does not translate"
  fi
done

failed=()
for model in "${models[@]}"; do
  echo "::group::tlc $model"
  if ! check "$model"; then
    failed+=("$model")
  fi
  echo "::endgroup::"
done

if [ ${#failed[@]} -gt 0 ]; then
  printf 'tlc model failed: %s\n' "${failed[@]}" >&2
  exit 1
fi
