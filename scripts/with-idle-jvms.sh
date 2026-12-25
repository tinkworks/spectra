#!/usr/bin/env bash
# Runs a command while idle JVMs are up, for the tests that compare Spectra with the JDK's tools:
#
#   scripts/with-idle-jvms.sh cargo test -p kae-spectra-jvm live_jvms -- --ignored --nocapture --test-threads=1
#
# One JVM per JDK home in JDK_HOMES (space-separated), else the java on PATH. The first home's
# tools go first on PATH. Stops only the JVMs it started.
set -euo pipefail

[ $# -gt 0 ] || { echo "usage: $0 <command> [args...]" >&2; exit 2; }

read -r -a homes <<< "${JDK_HOMES:-}"
if [ ${#homes[@]} -eq 0 ]; then
  bins=("$(dirname "$(command -v javac)")")
else
  bins=()
  for home in "${homes[@]}"; do bins+=("$home/bin"); done
  export PATH="${bins[0]}:$PATH"
fi

work="$(mktemp -d)"
pids=()
cleanup() {
  for pid in ${pids[@]+"${pids[@]}"}; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "$work"
}
trap cleanup EXIT

cat > "$work/Idle.java" <<'JAVA'
public class Idle {
    public static void main(String[] args) throws Exception {
        System.out.println("ready");
        Thread.sleep(Long.MAX_VALUE);
    }
}
JAVA

for i in "${!bins[@]}"; do
  mkdir "$work/$i"
  "${bins[i]}/javac" -d "$work/$i" "$work/Idle.java"
  "${bins[i]}/java" -Xmx64m -XX:NativeMemoryTracking=summary -cp "$work/$i" Idle > "$work/$i.out" &
  pids+=($!)
done
for i in "${!bins[@]}"; do
  tries=0
  until grep -q ready "$work/$i.out"; do
    tries=$((tries + 1))
    if [ "$tries" -gt 300 ] || ! kill -0 "${pids[i]}" 2>/dev/null; then
      echo "the JVM of ${bins[i]} did not start" >&2
      exit 1
    fi
    sleep 0.1
  done
done

"$@"
