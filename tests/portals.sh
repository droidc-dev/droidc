#!/usr/bin/env bash
# The desktop portal answers in a real guest (droidc#305, #399): droidc keeps `systemd --user` in a
# systemd image, as in Selkie, and a GTK app opens without waiting for a portal. GTK asks
# xdg-desktop-portal for several portals as it starts, and waits 25 s for each that gets no answer. An
# app on its own, with no desktop session, also gets the Settings and FileChooser portals and follows the
# dark style. An image with no desktop's backend, as one made for a single app may be, has every portal
# whose question the host asks (#407). So has one without a portal of its own, from droidc's bundle (#411).
#
# All of it runs with the portal's unit as Ubuntu ships it and as upstream does (Fedora too), which
# refuses to start without a session. The two run at once.
#
# Usage: tests/portals.sh DROIDC SHIM_DIR BUNDLE
#   DROIDC    a droidc binary the guest can run (the static musl build)
#   SHIM_DIR  has cgshim*.so, which `systemd --user` needs there
#   BUNDLE    what scripts/build-portal-bundle.sh made
#
# Needs docker. The guest is a container without FUSE and with a plain directory for /sys/fs/cgroup,
# which is how a guest sees both on Android.
set -euo pipefail

[[ $# -eq 3 ]] || { sed -n '10,14p' "$0"; exit 2; }
D=$(readlink -f "$1")
SHIM=$(readlink -f "$(find "$2" -maxdepth 1 -name '*cgshim*.so' | head -n1)")
BUNDLE=$(readlink -f "$3")
HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE=droidc-portals-test
WORK=$(mktemp -d)
RUN=/run/user/1000
# Under the 25 s a call waits for a portal that never answers.
LIMIT=15
FAILED=0
UNITS=(ubuntu upstream)

cleanup() {
  local unit
  for unit in "${UNITS[@]}"; do
    docker rm -f "droidc-portals-$unit-late" "droidc-portals-$unit-app" \
      "droidc-portals-$unit-alone" >/dev/null 2>&1 || true
  done
  docker rm -f droidc-portals-bare >/dev/null 2>&1 || true
  # The guest's own user made these.
  docker run --rm -v "$WORK:/w" "$IMAGE" find /w -mindepth 1 -delete >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  FAILED=1
}

# guest NAME: a guest, once its keeper is ready. One called upstream-* has the upstream portal's unit, and
# *-alone has no backend of the portal's. In bare there is no portal at all, only droidc's bundle.
guest() {
  local name=droidc-portals-$1 unit=() image=$IMAGE
  docker rm -f "$name" >/dev/null 2>&1 || true
  [[ $1 != upstream-* ]] ||
    unit=(-v "$HERE/portals/upstream-unit.conf:/usr/lib/systemd/user/xdg-desktop-portal.service.d/upstream.conf:ro")
  [[ $1 != *-alone ]] || unit+=(--tmpfs /usr/share/xdg-desktop-portal)
  [[ $1 != bare ]] || { image=$IMAGE-bare; unit+=(-v "$BUNDLE:/usr/lib/droidc/portal.tar.zst:ro"); }
  mkdir -p "$WORK/$1/cgroup" "$WORK/$1/root"
  chmod -R 0777 "$WORK/$1"
  docker run -d --name "$name" --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /run:mode=1777,exec --tmpfs /tmp:mode=1777,exec \
    -v "$WORK/$1/cgroup:/sys/fs/cgroup" -v "$WORK/$1/root:/droot" \
    -v "$D:/usr/bin/droidc:ro" -v "$SHIM:/usr/lib/droidc/cgshim.so:ro" "${unit[@]}" "$image" \
    sh -c "install -d -m 700 -o 1000 -g 1000 $RUN && exec setpriv --reuid=1000 --regid=1000 --clear-groups \
      env HOME=/tmp XDG_RUNTIME_DIR=$RUN DROIDC_JOURNAL=stderr \
      droidc --root /droot user-services --systemd on --stay" >/dev/null
  for _ in $(seq 120); do
    docker exec "$name" test -f "$RUN/droidc/state.json" 2>/dev/null && return 0
    sleep 0.5
  done
  docker logs "$name" 2>&1 | tail -n 60
  echo "FAIL: the keeper in $name never got ready" >&2
  exit 1
}

# in_guest NAME [K=V ...] argv: runs as the guest's user, on its bus.
in_guest() {
  local name=droidc-portals-$1
  shift
  docker exec -i -u 1000 "$name" env HOME=/tmp XDG_RUNTIME_DIR=$RUN \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$RUN/bus" GDK_BACKEND=wayland GSK_RENDERER=cairo "$@"
}

wait_for() {
  for _ in $(seq 60); do
    docker exec "droidc-portals-$1" test -S "$RUN/$2" && return 0
    sleep 0.5
  done
  fail "$2 never came up in guest $1"
}

# portals NAME WHEN: the Settings portal, which GTK asks for first, and the FileChooser portal answer.
portals() {
  local out portal
  for portal in Settings FileChooser; do
    if out=$(in_guest "$1" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
      --object-path /org/freedesktop/portal/desktop \
      --method org.freedesktop.DBus.Properties.Get "org.freedesktop.portal.$portal" version 2>&1); then
      echo "ok: $2, the $portal portal is version $out"
    else
      fail "$2, no $portal portal: $out"
    fi
  done
}

# app NAME WHEN DISPLAY [DARK]: a libadwaita app opens its window without waiting for a portal, and is dark,
# as the guest's settings ask for, or as DARK (True, False) says. Started as Selkie starts an app on its own.
app() {
  local out
  out=$(in_guest "$1" env -u DBUS_SESSION_BUS_ADDRESS WAYLAND_DISPLAY="$3" droidc --root /droot supervise --systemd on -- \
    timeout "$LIMIT" gtk-app 2>&1) || true
  if grep -q '^mapped after' <<<"$out" && ! grep -q 'Cannot get portal .* Timeout' <<<"$out"; then
    echo "ok: $2, a GTK app $(grep '^mapped after' <<<"$out")"
  else
    fail "$2, a GTK app opened no window in ${LIMIT}s: $out"
  fi
  if grep -q "^dark: ${4:-True}" <<<"$out"; then
    echo "ok: $2, a libadwaita app is $([[ ${4:-True} == True ]] && echo dark || echo light)"
  else
    fail "$2, a libadwaita app does not follow the style (dark: ${4:-True}): $out"
  fi
}

# runs NAME WHEN UNIT OTHER: UNIT runs, and OTHER, which would have the same bus name, does not.
runs() {
  if in_guest "$1" systemctl --user is-active -q "$3" && ! in_guest "$1" systemctl --user is-active -q "$4"; then
    echo "ok: $2, $3 runs"
  else
    fail "$2, $3 does not run, or $4 does: $(in_guest "$1" systemctl --user --no-pager --no-legend \
      --plain list-units --all '*portal*' || true)"
  fi
}

# host_display NAME: the host's compositor, where an app on its own is shown.
host_display() {
  in_guest "$1" sh -c 'weston --backend=headless --socket=wayland-0 --idle-time=0 >/tmp/weston.log 2>&1 &'
  wait_for "$1" wayland-0
}

# picker NAME WHEN: with host-link up, an app's Open dialog goes to the host (Android's picker).
picker() {
  in_guest "$1" sh -c 'sleep 60 | droidc --root /droot supervise --systemd on -- droidc --root /droot host-link \
    >/tmp/host-link.out 2>/tmp/host-link.log &'
  for _ in $(seq 60); do
    in_guest "$1" grep -q 'file chooser: registered' /tmp/host-link.log && break
    sleep 0.5
  done
  in_guest "$1" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.portal.FileChooser.OpenFile \
    '' 'Pick one' '{}' >/dev/null || true
  for _ in $(seq 20); do
    if in_guest "$1" grep -q '"kind":"file-chooser".*Pick one' /tmp/host-link.out; then
      echo "ok: $2, an Open dialog is Android's picker"
      return
    fi
    sleep 0.5
  done
  fail "$2, an Open dialog did not reach the host: $(in_guest "$1" cat /tmp/host-link.out /tmp/host-link.log || true)"
}

# ask NAME ARG...: asks the desktop portal for something the person has to answer (portal-ask.py), and goes
# on. What came of it is for `response`.
ask() {
  local name=$1
  shift
  in_guest "$name" sh -c 'rm -f /tmp/ask.out; portal-ask "$@" >/tmp/ask.out 2>&1 &' sh "$@"
}

# response NAME WANT: waits for the last ask's response to be WANT.
response() {
  for _ in $(seq 20); do
    in_guest "$1" grep -qx "response: $2" /tmp/ask.out && return 0
    sleep 0.5
  done
  return 1
}

# asked NAME KIND COUNT: waits for the host's COUNTth line of KIND, and prints it.
asked() {
  local line
  for _ in $(seq 20); do
    line=$(in_guest "$1" grep "\"kind\":\"$2\"" /tmp/host-link.out | sed -n "$3p") || true
    [[ -z $line ]] || { echo "$line"; return; }
    sleep 0.5
  done
  return 1
}

# answer NAME LINE JSON: answers the host's LINE with its id and the fields in JSON.
answer() {
  local id
  id=$(grep -o '"id":"[^"]*"' <<<"$2" | head -n1 | cut -d'"' -f4)
  in_guest "$1" tee /tmp/host-link.in <<<"${3/ID/$id}" >/dev/null
}

docker build -q -t "$IMAGE" -f "$HERE/portals/Containerfile" "$HERE/portals" >/dev/null
docker build -q -t "$IMAGE-bare" - >/dev/null <<EOF
FROM $IMAGE
RUN rm -rf /usr/libexec/xdg-*portal* /usr/libexec/xdg-permission-store /usr/share/xdg-desktop-portal \\
  /usr/share/dbus-1/services/*portal* /usr/lib/systemd/user/xdg-*portal* /usr/lib/systemd/user/xdg-permission-store*
EOF

PORTAL=xdg-desktop-portal.service
OUTSIDE=droidc-outside-session-

# The portal is asked for before there is any display, by a terminal say, and an app is opened later.
late() {
  local g=$1-late out
  guest "$g"
  out=$(in_guest "$g" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.DBus.Introspectable.Introspect 2>&1) || true
  if grep -q 'interface name="org.freedesktop.portal' <<<"$out"; then
    echo "ok: with no display, the portal answers"
  else
    fail "with no display, the portal does not answer: $(tail -n 3 <<<"$out")"
  fi
  host_display "$g"
  app "$g" "on its own, with a portal from before the display" wayland-0
  portals "$g" "outside a session, with a portal from before the display"
}

# An app on its own, then a session, then an app on its own again.
around() {
  local g=$1-app backend
  guest "$g"
  host_display "$g"
  app "$g" "on its own" wayland-0
  portals "$g" "outside a session"
  runs "$g" "outside a session" "$OUTSIDE$PORTAL" "$PORTAL"

  in_guest "$g" droidc --root /droot session set --name GNOME --renderer wayland \
    --exec '["weston","--backend=headless","--socket=wayland-1","--idle-time=0"]' >/dev/null
  # As Selkie starts one: the supervisor finds the keeper's bus itself.
  in_guest "$g" sh -c 'unset DBUS_SESSION_BUS_ADDRESS; WAYLAND_DISPLAY=wayland-0 droidc --root /droot supervise --session --systemd on \
    >/tmp/session.log 2>&1 &'
  wait_for "$g" wayland-1
  for _ in $(seq 60); do
    in_guest "$g" systemctl --user is-active -q graphical-session.target && break
    sleep 0.5
  done
  app "$g" "in a session" wayland-1
  portals "$g" "in a session"
  for backend in "" gnome gtk; do
    runs "$g" "in a session" "xdg-desktop-portal${backend:+-$backend}.service" \
      "${OUTSIDE}xdg-desktop-portal${backend:+-$backend}.service"
  done

  in_guest "$g" pkill -f 'socket=wayland-1'
  for _ in $(seq 60); do
    in_guest "$g" systemctl --user is-active -q graphical-session.target || break
    sleep 0.5
  done
  app "$g" "after a session" wayland-0
  portals "$g" "after a session"
  runs "$g" "after a session" "$OUTSIDE$PORTAL" "$PORTAL"
  picker "$g" "after a session"
}

# An image with no desktop's backend: the host asks the portals' questions.
alone() {
  local g=$1 out line want note
  [[ $g == bare ]] || g+=-alone
  guest "$g"
  host_display "$g"
  # shellcheck disable=SC2016  # the guest's shell expands these
  in_guest "$g" sh -c 'mkdir -p /tmp/.local/share/applications && cd /tmp/.local/share/applications
    for app in One Two; do
      printf "[Desktop Entry]\nType=Application\nName=Viewer %s\nExec=touch /tmp/opened-%s\nMimeType=x-scheme-handler/http;\n" \
        $app $app >org.example.$app.desktop
    done
    printf "[MIME Cache]\nx-scheme-handler/http=org.example.One.desktop;org.example.Two.desktop;\n" >mimeinfo.cache
    mkfifo /tmp/host-link.in && sleep 300 >/tmp/host-link.in &'
  in_guest "$g" sh -c 'DROIDC_HOST_ANSWERS=access,choose-app DROIDC_GSETTINGS=true droidc --root /droot supervise --systemd on -- \
    droidc --root /droot host-link </tmp/host-link.in >/tmp/host-link.out 2>/tmp/host-link.log &'
  for _ in $(seq 60); do
    in_guest "$g" grep -q 'file chooser: registered' /tmp/host-link.log && break
    sleep 0.5
  done

  out=$(in_guest "$g" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.DBus.Introspectable.Introspect 2>&1) || true
  for want in Camera FileChooser Inhibit Location Notification OpenURI Print ScreenCast Settings Wallpaper; do
    if grep -q "interface name=\"org.freedesktop.portal.$want\"" <<<"$out"; then
      echo "ok: with no desktop's backend, there is a $want portal"
    else
      fail "with no desktop's backend, there is no $want portal: $(in_guest "$g" cat \
        /tmp/.config/xdg-desktop-portal/portals.conf /tmp/host-link.log || true)"
    fi
  done

  out=$(in_guest "$g" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.DBus.Properties.Get \
    org.freedesktop.portal.ScreenCast AvailableSourceTypes 2>&1) || true
  if [[ $out == '(<uint32 '[1-9]* ]]; then
    echo "ok: an app reads that there is a screen to share"
  else
    fail "an app reads no screen to share: $out"
  fi

  in_guest "$g" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop --method org.freedesktop.portal.FileChooser.OpenFile \
    '' 'Pick one' '{}' >/dev/null || true
  if asked "$g" file-chooser 1 | grep -q 'Pick one'; then
    echo "ok: with no desktop's backend, an Open dialog is Android's picker"
  else
    fail "with no desktop's backend, an Open dialog did not reach the host: $(in_guest "$g" cat /tmp/host-link.out)"
  fi

  # Android's look, and not the dark style of the guest's own settings, which are left alone here.
  in_guest "$g" tee /tmp/host-link.in <<<'{"kind":"appearance","dark":false}' >/dev/null
  sleep 1
  app "$g" "with no desktop's backend, Android being light" wayland-0 False
  in_guest "$g" tee /tmp/host-link.in <<<'{"kind":"appearance","dark":true}' >/dev/null
  sleep 1
  app "$g" "with no desktop's backend, Android being dark" wayland-0 True

  # An app holds the screen on, until it is gone.
  ask "$g" inhibit
  asked "$g" keep-awake 1 | grep -q '"on":true' || fail "an app's inhibitor did not reach the host"
  in_guest "$g" pkill -f 'portal-ask inhibit'
  if asked "$g" keep-awake 2 | grep -q '"on":false'; then
    echo "ok: the screen stays on for an app, and not longer"
  else
    fail "the screen stays on without the app: $(in_guest "$g" cat /tmp/ask.out /tmp/host-link.out)"
  fi

  # A button of a notification pressed on the host reaches the app, with what was typed.
  ask "$g" notify
  note=$(asked "$g" notify 1 | jq -c '[.title, .actions[0].reply, .key]') || true
  [[ $note == '["Ada",true,"portal:'* ]] || fail "the host got no notification from an app: $note"
  jq -nc --argjson n "$note" '{kind: "notification-action", key: $n[2], action: "0", text: "hi"}' |
    in_guest "$g" tee /tmp/host-link.in >/dev/null
  if response "$g" "answer hi"; then
    echo "ok: a reply typed on the host reaches the app"
  else
    fail "a reply typed on the host did not reach the app: $(in_guest "$g" cat /tmp/ask.out /tmp/host-link.out)"
  fi

  # A question nobody answered is asked again, and a yes isn't.
  ask "$g" camera
  line=$(asked "$g" access 1) || fail "the camera's question did not reach the host"
  grep -q '"what":"camera"' <<<"$line" || fail "the camera's question is another: $line"
  answer "$g" "$line" '{"kind":"access-result","id":"ID","cancelled":true}'
  response "$g" 1 || fail "a question nobody answered is not a no to the app: $(in_guest "$g" cat /tmp/ask.out)"
  ask "$g" camera
  line=$(asked "$g" access 2) || fail "a question nobody answered was kept as a no"
  answer "$g" "$line" '{"kind":"access-result","id":"ID","allowed":true}'
  response "$g" 0 || fail "the app did not get the host's yes: $(in_guest "$g" cat /tmp/ask.out)"
  ask "$g" camera
  response "$g" 0 || fail "the host's yes was not kept: $(in_guest "$g" cat /tmp/ask.out)"
  if [[ $(in_guest "$g" grep -c '"kind":"access"' /tmp/host-link.out) -eq 2 ]]; then
    echo "ok: the host is asked for the camera until it says yes"
  else
    fail "the host was not asked for the camera twice: $(in_guest "$g" cat /tmp/host-link.out)"
  fi

  ask "$g" open http://example.org/
  line=$(asked "$g" choose-app 1) || fail "the choice of an app did not reach the host"
  for want in One Two; do
    grep -q "\"name\":\"Viewer $want\"" <<<"$line" || fail "the choice of an app lacks Viewer $want: $line"
  done
  answer "$g" "$line" '{"kind":"choose-app-result","id":"ID","app":"org.example.Two"}'
  for _ in $(seq 20); do
    in_guest "$g" test -e /tmp/opened-Two && break
    sleep 0.5
  done
  if in_guest "$g" test -e /tmp/opened-Two && ! in_guest "$g" test -e /tmp/opened-One; then
    echo "ok: the app chosen on the host opens the link"
  else
    fail "the app chosen on the host did not open the link: $(in_guest "$g" cat \
      /tmp/ask.out /tmp/host-link.log || true)"
  fi
}

# Each in a shell of its own, whose FAILED is its status: what, and the portal's unit, or an image without one.
runs=()
for what in late around alone; do
  for unit in "${UNITS[@]}"; do runs+=("$what $unit"); done
done
runs+=("alone bare")
declare -A pids
for run in "${runs[@]}"; do
  ($run; exit "$FAILED") >"$WORK/$run.log" 2>&1 &
  pids[$run]=$!
done
for run in "${runs[@]}"; do
  read -r what unit <<<"$run"
  status=0
  wait "${pids[$run]}" || status=$?
  echo "== $([[ $unit == bare ]] && echo "droidc's bundle" || echo "$unit's portal unit"): $(case $what in
    late) echo "a portal from before the display" ;;
    around) echo "before, in and after a session" ;;
    alone) echo "no desktop's backend" ;;
  esac)"
  cat "$WORK/$run.log"
  [[ $status -eq 0 ]] && continue
  FAILED=1
  name=droidc-portals-$unit
  [[ $unit == bare ]] || name+=-${what/around/app}
  echo "== $name: the keeper's log (end)"
  docker logs "$name" 2>&1 | tail -n 80 | cut -c1-300
done
[[ $FAILED -eq 0 ]] || exit 1
echo "portals: all passed"
