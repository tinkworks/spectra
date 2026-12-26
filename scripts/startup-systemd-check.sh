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

# finding <kind> <unit>: $OUT has a finding of that kind with the unit first.
finding() {
  jq -e --arg k "$1" --arg u "$2" 'any(.witness.findings[]; .kind == $k and .nodes[0] == $u)' <<<"$OUT" >/dev/null ||
    fail "services check has no $1 for $2: $OUT"
}

GRAPH_UNITS=(a.service b.service needs.service noprog.service noenv.service nodir.service nouser.service
  lost.service gone.socket broken.timer lone.timer nodevice.service nointerp.service requisite.service clash.service clashed.service special.socket tray.service session.service lines.service 'esc\x2dapp.service')

# user_unit <suffix> <line...>
user_unit() {
  local file="$USER_DIR/$NAME-$1"
  shift
  printf '%s\n' "$@" >"$file"
}

graph_units() {
  local u run=('[Service]' 'ExecStart=/bin/true')
  user_unit a.service '[Unit]' "After=$NAME-b.service" "${run[@]}" '[Install]' 'WantedBy=default.target'
  user_unit b.service '[Unit]' "After=$NAME-a.service" "${run[@]}" '[Install]' 'WantedBy=default.target'
  user_unit needs.service '[Unit]' "Requires=$NAME-missing.service" "${run[@]}" '[Install]' 'WantedBy=default.target'
  user_unit lost.service "${run[@]}" '[Install]' "WantedBy=$NAME-never.target"
  user_unit never.target '[Unit]' 'Description=never'
  user_unit gone.socket '[Socket]' "ListenStream=%t/$NAME.sock" '[Install]' 'WantedBy=sockets.target'
  user_unit noprog.service '[Service]' "ExecStart=/opt/$NAME/none" '[Install]' 'WantedBy=default.target'
  user_unit noenv.service "${run[@]}" "EnvironmentFile=/opt/$NAME/none" '[Install]' 'WantedBy=default.target'
  user_unit nodir.service "${run[@]}" "WorkingDirectory=/opt/$NAME/none" '[Install]' 'WantedBy=default.target'
  user_unit nouser.service "${run[@]}" "User=$NAME-none" '[Install]' 'WantedBy=default.target'
  # A timer whose service, which is not enabled, has no program, and one with no service at all.
  user_unit broken.service '[Service]' "ExecStart=/opt/$NAME/none"
  user_unit broken.timer '[Timer]' 'OnCalendar=yearly' '[Install]' 'WantedBy=timers.target'
  user_unit lone.timer '[Timer]' 'OnCalendar=yearly' '[Install]' 'WantedBy=timers.target'
  # A device that is not there, and a script whose interpreter is not.
  user_unit nodevice.service '[Unit]' "Requires=dev-$NAME.device" "After=dev-$NAME.device" "${run[@]}" '[Install]' 'WantedBy=default.target'
  printf '#!/opt/%s/none\n' "$NAME" >"$USER_DIR/$NAME-script"
  chmod +x "$USER_DIR/$NAME-script"
  user_unit nointerp.service '[Service]' "ExecStart=$USER_DIR/$NAME-script" '[Install]' 'WantedBy=default.target'
  # A requisite that nothing starts, and two units of which only one can stay active.
  user_unit idle.service "${run[@]}"
  user_unit requisite.service '[Unit]' "Requisite=$NAME-idle.service" "After=$NAME-idle.service" "${run[@]}" '[Install]' 'WantedBy=default.target'
  user_unit clash.service '[Unit]' "Conflicts=$NAME-clashed.service" "${run[@]}" '[Install]' 'WantedBy=default.target'
  user_unit clashed.service "${run[@]}" '[Install]' 'WantedBy=default.target'
  # A socket on a file that is not there.
  user_unit special.socket '[Socket]' "ListenSpecial=/opt/$NAME/none" '[Install]' 'WantedBy=sockets.target'
  user_unit special.service "${run[@]}"
  # Sound: a unit of a session target that systemd does not know, which host() starts.
  user_unit desktop.target '[Unit]' 'Description=desktop'
  user_unit session.service '[Service]' 'ExecStart=/bin/sleep 1000' '[Install]' "WantedBy=$NAME-desktop.target"
  # Sound ones: a desktop session's unit that names its target as a requisite, line breaks in an argument, and an escaped name with a
  # drop-in.
  user_unit lines.service '[Service]' "ExecStart=-/opt/$NAME/none \"a\\n\\nRequires=$NAME-missing.service\"" \
    "EnvironmentFile=-/opt/$NAME/none" "WorkingDirectory=-/opt/$NAME/none" '[Install]' 'WantedBy=default.target'
  user_unit tray.service '[Unit]' 'Requisite=graphical-session.target' 'After=graphical-session.target' "${run[@]}" '[Install]' 'WantedBy=graphical-session.target'
  user_unit 'esc\x2dapp.service' "${run[@]}" '[Install]' 'WantedBy=default.target'
  mkdir -p "$USER_DIR/$NAME-esc\\x2dapp.service.d"
  printf '[Unit]\nDescription=drop-in\n' >"$USER_DIR/$NAME-esc\\x2dapp.service.d/o.conf"
  systemctl --user daemon-reload
  for u in "${GRAPH_UNITS[@]}"; do
    systemctl --user enable "$NAME-$u" 2>/dev/null
  done
}

remove_graph_units() {
  local u
  systemctl --user stop "$NAME-desktop.target" "$NAME-session.service" >/dev/null 2>&1 || true
  for u in "${GRAPH_UNITS[@]}"; do
    systemctl --user disable "$NAME-$u" >/dev/null 2>&1 || true
    rm -f "${USER_DIR:?}/${NAME:?}-$u"
  done
  rm -f "${USER_DIR:?}/${NAME:?}-never.target" "${USER_DIR:?}/${NAME:?}-broken.service" "${USER_DIR:?}/${NAME:?}-idle.service" "${USER_DIR:?}/${NAME:?}-special.service" "${USER_DIR:?}/${NAME:?}-desktop.target" "${USER_DIR:?}/${NAME:?}-script"
  rm -rf "${USER_DIR:?}/${NAME:?}-esc\\x2dapp.service.d"
  systemctl --user daemon-reload || true
}

cleanup() {
  remove_graph_units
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

  echo "== service graph"
  # A cycle, a requirement that is not installed, a socket with no service, and a unit hooked to a
  # target nothing starts; systemd itself refuses the two it is asked to start.
  graph_units
  systemctl --user start "$NAME-desktop.target"
  local got=0
  OUT=$("$SPECTRA" services check --json --domain user) || got=$?
  [ "$got" = 1 ] || fail "services check exited $got, not 1: $OUT"
  finding cycle "$NAME-a.service"
  finding cannot-start "$NAME-needs.service"
  local u
  for u in noprog.service noenv.service nodir.service nouser.service nointerp.service broken.service lone.timer; do
    finding cannot-start "$NAME-$u"
  done
  for u in nodevice.service requisite.service clash.service special.socket; do
    jq -e --arg u "systemctl show $NAME-$u" 'any(.unsupported[]; .source == $u)' <<<"$OUT" >/dev/null ||
      fail "services check does not list what is open about $NAME-$u: $OUT"
  done
  jq -e '[(.witness.findings[].nodes[], .unsupported[].source) | select(test("-check-(tray|session|desktop|lines|esc)"))] == []' <<<"$OUT" >/dev/null ||
    fail "services check doubts a sound unit: $OUT"
  finding dangling-socket "$NAME-gone.socket"
  finding unreachable "$NAME-lost.service"
  if systemctl --user start "$NAME-needs.service" 2>/dev/null; then fail "systemd started $NAME-needs.service"; fi
  if systemctl --user start "$NAME-requisite.service" 2>/dev/null; then fail "systemd started $NAME-requisite.service"; fi
  if systemctl --user start "$NAME-special.socket" 2>/dev/null; then fail "systemd started $NAME-special.socket"; fi
  if systemctl --user start "$NAME-lone.timer" 2>/dev/null; then fail "systemd started $NAME-lone.timer"; fi
  if systemctl --user start "$NAME-gone.socket" 2>/dev/null; then fail "systemd started $NAME-gone.socket"; fi
  remove_graph_units
  OUT=$("$SPECTRA" services check --json --domain user) || true
  jq -e --arg n "$NAME" '[.witness.findings[]?.nodes[] | select(startswith($n))] == []' <<<"$OUT" >/dev/null ||
    fail "findings about units that are gone: $OUT"
  got=0
  OUT=$("$SPECTRA" services check --json) || got=$?
  jq -e '.outcome | IN("proved", "refuted", "unsupported")' <<<"$OUT" >/dev/null || fail "services check exited $got: $OUT"
  jq -e 'all(.unsupported[]; .construct | endswith("systemd manager") | not)' <<<"$OUT" >/dev/null || fail "the system manager was not read: $OUT"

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
