#!/usr/bin/env bash
# Runs `spectra startup` and `spectra services` against a real systemd (CI job `linux-systemd`).
#
#   scripts/startup-systemd-check.sh host <spectra>
#       As a non-root administrator (group sudo, wheel or admin) with passwordless sudo and a
#       running `systemctl --user` manager; needs jq. <spectra> has spectra-helper next to it.
#       Lists, disables and enables throwaway user and system units, the system one through the
#       privileged helper, which it installs and removes again. Use a disposable machine.
#
#   scripts/startup-systemd-check.sh container <image> <spectra>
#       Needs docker. Boots systemd in a privileged container of <image> (an apt distro, e.g.
#       ubuntu:20.04 for systemd 245) and runs `host` in it. The binaries must be static (musl).
#       http_proxy and https_proxy are passed to the image build when set.
set -euo pipefail

NAME="spectra-startup-check"
SYSTEM_UNIT=/etc/systemd/system/spectra-startup-check.service

usage() { sed -n '2,/^set /{/^#/p;}' "$0" >&2; exit 2; }
fail() { echo "FAIL: $*" >&2; exit 1; }

# expect <exit code> <command...>: runs it, output in $OUT.
expect() {
  local want=$1 got=0
  shift
  OUT=$("$@" 2>&1) || got=$?
  [ "$got" = "$want" ] || fail "$* exited $got, not $want: $OUT"
}

# item <scope> <unit> <jq condition>
item() {
  "$SPECTRA" startup list --json --scope "$1" |
    jq -e --arg l "$2" "[.items[] | select(.label == \$l)] | length == 1 and (.[0] | $3)" >/dev/null ||
    fail "$1 unit $2 is not: $3"
}

# state <enabled|disabled> <active|inactive> <user|system> <unit>
state() {
  local ctl=(systemctl "--$3")
  [ "$("${ctl[@]}" is-enabled "$4" || true)" = "$1" ] || fail "$4 is not $1"
  [ "$("${ctl[@]}" is-active "$4" || true)" = "$2" ] || fail "$4 is not $2"
}

cleanup() {
  systemctl --user disable --now "$NAME.service" "$NAME.timer" >/dev/null 2>&1 || true
  rm -f "${USER_DIR:?}/${NAME:?}.service" "${USER_DIR:?}/${NAME:?}.timer"
  systemctl --user daemon-reload || true
  sudo systemctl disable --now "$NAME.service" >/dev/null 2>&1 || true
  sudo rm -f "${SYSTEM_UNIT:?}"
  sudo systemctl daemon-reload || true
  "$SPECTRA" install-helper uninstall >/dev/null 2>&1 || true
}

host() {
  SPECTRA=$1
  USER_DIR=${HOME:?}/.config/systemd/user
  [ "$(id -u)" != 0 ] || fail "run this as an administrator, not as root"
  [ ! -e /usr/local/lib/spectra/spectra-helper ] || fail "spectra-helper is already installed; use a disposable machine"
  systemctl --version | sed -n 1p
  trap cleanup EXIT

  mkdir -p "$USER_DIR"
  local service='[Service]\nExecStart=/bin/sleep 1000\n[Install]\nWantedBy=%s\n'
  # shellcheck disable=SC2059 # the format is the constant above.
  printf "$service" default.target >"$USER_DIR/$NAME.service"
  printf '[Timer]\nOnCalendar=yearly\n[Install]\nWantedBy=timers.target\n' >"$USER_DIR/$NAME.timer"
  # shellcheck disable=SC2059
  printf "$service" multi-user.target | sudo install -m 644 /dev/stdin "$SYSTEM_UNIT"
  systemctl --user daemon-reload
  sudo systemctl daemon-reload

  echo "== listing"
  expect 0 "$SPECTRA" startup list --json
  jq -e 'all(.sources[]; .status == "ok") and (.sources | length == 2)' <<<"$OUT" >/dev/null || fail "a manager was not read: $OUT"
  jq -e '[.items[] | [.scope, .label]] | length == (unique | length)' <<<"$OUT" >/dev/null || fail "startup lists a unit twice"
  expect 0 "$SPECTRA" services --json
  jq -e '[.jobs[] | [.domain, .label]] | length > 0 and length == (unique | length)' <<<"$OUT" >/dev/null || fail "services lists a unit twice"

  echo "== user units"
  item user "$NAME.service" '.disabled and (.loaded | not) and .trigger == "on_demand"'
  expect 0 "$SPECTRA" startup enable "$NAME.service"
  state enabled active user "$NAME.service"
  item user "$NAME.service" '(.disabled | not) and .running and .trigger == "login" and .program == "/bin/sleep"'
  expect 0 "$SPECTRA" startup disable "$NAME.service"
  state disabled inactive user "$NAME.service"
  expect 0 "$SPECTRA" startup enable "$NAME.timer"
  item user "$NAME.timer" '(.disabled | not) and .loaded and .trigger == "calendar"'
  expect 0 "$SPECTRA" startup disable "$NAME.timer"
  state disabled inactive user "$NAME.timer"
  expect 3 "$SPECTRA" startup disable "$NAME-missing.service"

  echo "== system units without the helper"
  # The user unit of the same name would be changed instead of refused.
  rm -f "${USER_DIR:?}/${NAME:?}.service"
  systemctl --user daemon-reload
  expect 3 "$SPECTRA" startup enable "$NAME.service"
  grep -qF "sudo systemctl enable --now -- $NAME.service" <<<"$OUT" || fail "no sudo command: $OUT"
  expect 3 "$SPECTRA" startup enable "$NAME.service" --scope system --yes
  grep -qF "sudo spectra install-helper" <<<"$OUT" || fail "no helper hint: $OUT"
  state disabled inactive system "$NAME.service"

  echo "== system units through the helper"
  expect 0 "$SPECTRA" install-helper
  for _ in $(seq 1 30); do
    [ -S /var/run/spectra-helper.sock ] && break
    sleep 1
  done
  # sg: this shell predates the spectra group.
  expect 0 sg spectra -c "'$SPECTRA' startup enable $NAME.service --scope system --yes"
  state enabled active system "$NAME.service"
  item system "$NAME.service" '(.disabled | not) and .running and .trigger == "boot"'
  expect 3 sg spectra -c "'$SPECTRA' startup disable $NAME.service --scope system </dev/null"
  state enabled active system "$NAME.service"
  expect 0 sg spectra -c "'$SPECTRA' startup disable $NAME.service --scope system --yes"
  state disabled inactive system "$NAME.service"
  expect 3 sg spectra -c "'$SPECTRA' startup disable systemd-journald.service --scope system --yes"
  sudo chmod 666 "$SYSTEM_UNIT"
  expect 3 sg spectra -c "'$SPECTRA' startup enable $NAME.service --scope system --yes"
  grep -qF "writable by group or others" <<<"$OUT" || fail "a world-writable unit was not refused for its mode: $OUT"
  state disabled inactive system "$NAME.service"
  OUT=$(sudo journalctl -u spectra-helper.service --no-pager)
  grep -F '"systemd.system.disable"' <<<"$OUT" | grep -F "$NAME.service" >/dev/null || fail "the change is not in the helper's journal"
  echo "startup checks passed"
}

container() {
  local image=$1 spectra=$2 tag="spectra-startup-check:${1//[:\/]/-}" bin root
  bin=$(cd "$(dirname "$spectra")" && pwd)
  root=$(cd "$(dirname "$0")/.." && pwd)
  docker build --network host --build-arg http_proxy --build-arg https_proxy -t "$tag" - <<EOF
FROM $image
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq systemd dbus dbus-user-session libpam-systemd sudo jq
RUN useradd -m -s /bin/bash -G sudo tester && echo 'tester ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/tester
CMD ["/sbin/init"]
EOF
  CONTAINER=$(docker run -d --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock \
    -v "$bin/spectra:/opt/spectra/spectra:ro" -v "$bin/spectra-helper:/opt/spectra/spectra-helper:ro" \
    -v "$root/scripts/startup-systemd-check.sh:/opt/spectra/check.sh:ro" "$tag")
  trap 'docker rm -f "$CONTAINER" >/dev/null' EXIT
  local uid ready=0
  uid=$(docker exec "$CONTAINER" id -u tester)
  for _ in $(seq 1 30); do
    if docker exec "$CONTAINER" sh -c "loginctl enable-linger tester 2>/dev/null; test -S /run/user/$uid/bus"; then
      ready=1
      break
    fi
    sleep 1
  done
  [ "$ready" = 1 ] || fail "$image: no user manager after 30 tries"
  docker exec -u tester -e USER=tester -e HOME=/home/tester -e XDG_RUNTIME_DIR="/run/user/$uid" \
    -e DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" "$CONTAINER" \
    bash /opt/spectra/check.sh host /opt/spectra/spectra
}

case "${1:-}" in
  host) [ $# = 2 ] || usage; host "$2" ;;
  container) [ $# = 3 ] || usage; container "$2" "$3" ;;
  *) usage ;;
esac
