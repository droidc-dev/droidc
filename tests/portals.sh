#!/usr/bin/env bash
# The desktop portal answers in a real guest (droidc#305): droidc keeps `systemd --user` in a systemd
# image, as in Selkie, and a GTK app opens without waiting for a portal. GTK asks xdg-desktop-portal
# for several portals as it starts, and waits 25 s for each that gets no answer.
#
# Usage: tests/portals.sh DROIDC SHIM_DIR
#   DROIDC    a droidc binary the guest can run (the static musl build)
#   SHIM_DIR  has cgshim*.so, which `systemd --user` needs there
#
# Needs docker. The guest is a container without FUSE and with a plain directory for /sys/fs/cgroup,
# which is how a guest sees both on Android.
set -euo pipefail

[[ $# -eq 2 ]] || { sed -n '6,9p' "$0"; exit 2; }
D=$(readlink -f "$1")
SHIM=$(readlink -f "$(find "$2" -maxdepth 1 -name '*cgshim*.so' | head -n1)")
HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE=droidc-portals-test
WORK=$(mktemp -d)
RUN=/run/user/1000
# Under the 25 s a call waits for a portal that never answers.
LIMIT=15
FAILED=0
GUESTS=()

cleanup() {
  [[ ${#GUESTS[@]} -eq 0 ]] || docker rm -f "${GUESTS[@]}" >/dev/null 2>&1 || true
  # The guest's own user made these.
  docker run --rm -v "$WORK:/w" "$IMAGE" find /w -mindepth 1 -delete >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  FAILED=1
}

# guest NAME: a guest, once its keeper is ready.
guest() {
  local name=droidc-portals-$1
  docker rm -f "$name" >/dev/null 2>&1 || true
  GUESTS+=("$name")
  mkdir -p "$WORK/$1/cgroup" "$WORK/$1/root"
  chmod -R 0777 "$WORK/$1"
  docker run -d --name "$name" --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /run:mode=1777,exec --tmpfs /tmp:mode=1777,exec \
    -v "$WORK/$1/cgroup:/sys/fs/cgroup" -v "$WORK/$1/root:/droot" \
    -v "$D:/usr/bin/droidc:ro" -v "$SHIM:/usr/lib/droidc/cgshim.so:ro" "$IMAGE" \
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
  docker exec -u 1000 "$name" env HOME=/tmp XDG_RUNTIME_DIR=$RUN \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$RUN/bus" GDK_BACKEND=wayland GSK_RENDERER=cairo "$@"
}

wait_for() {
  for _ in $(seq 60); do
    docker exec "droidc-portals-$1" test -S "$RUN/$2" && return 0
    sleep 0.5
  done
  fail "$2 never came up in guest $1"
}

# settings NAME WHEN: the settings portal, which GTK asks for first, answers.
settings() {
  local out
  if out=$(in_guest "$1" gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
    --object-path /org/freedesktop/portal/desktop \
    --method org.freedesktop.DBus.Properties.Get org.freedesktop.portal.Settings version 2>&1); then
    echo "ok: $2, the settings portal is version $out"
  else
    fail "$2, no settings portal: $out"
  fi
}

# app NAME WHEN [K=V ...]: a GTK app opens its window without waiting for a portal.
app() {
  local name=$1 when=$2 out
  shift 2
  out=$(in_guest "$name" "$@" timeout "$LIMIT" gtk-app 2>&1) || true
  if grep -q '^mapped after' <<<"$out" && ! grep -q 'Cannot get portal .* Timeout' <<<"$out"; then
    echo "ok: $when, a GTK app $(grep '^mapped after' <<<"$out")"
  else
    fail "$when, a GTK app opened no window in ${LIMIT}s: $out"
  fi
}

docker build -q -t "$IMAGE" -f "$HERE/portals/Containerfile" "$HERE/portals" >/dev/null

echo "== a guest with no display (terminals only)"
guest none
t0=$SECONDS
out=$(in_guest none gdbus call --session --timeout "$LIMIT" --dest org.freedesktop.portal.Desktop \
  --object-path /org/freedesktop/portal/desktop --method org.freedesktop.DBus.Introspectable.Introspect 2>&1) || true
if grep -q 'interface name="org.freedesktop.portal' <<<"$out"; then
  echo "ok: with no display, the portal answers after $((SECONDS - t0))s"
else
  fail "with no display, the portal does not answer: $(tail -n 3 <<<"$out")"
fi

echo "== an app on its own, on the host's compositor"
guest app
in_guest app sh -c 'weston --backend=headless --socket=wayland-0 --idle-time=0 >/tmp/weston.log 2>&1 &'
wait_for app wayland-0
app app "on its own" WAYLAND_DISPLAY=wayland-0
settings app "outside a session"

echo "== a session, after an app on its own"
in_guest app droidc --root /droot session set --name GNOME --renderer wayland \
  --exec '["weston","--backend=headless","--socket=wayland-1","--idle-time=0"]' >/dev/null
# As Selkie starts one: the supervisor finds the keeper's bus itself.
in_guest app sh -c 'unset DBUS_SESSION_BUS_ADDRESS; WAYLAND_DISPLAY=wayland-0 droidc --root /droot supervise --session --systemd on \
  >/tmp/session.log 2>&1 &'
wait_for app wayland-1
for _ in $(seq 60); do
  in_guest app systemctl --user is-active -q graphical-session.target && break
  sleep 0.5
done
app app "in a session" WAYLAND_DISPLAY=wayland-1
settings app "in a session"
for backend in gnome gtk; do
  unit=xdg-desktop-portal-$backend.service
  if in_guest app systemctl --user is-active -q "$unit" &&
    ! in_guest app systemctl --user is-active -q "droidc-outside-session-$unit"; then
    echo "ok: in a session, the $backend backend is the image's own unit"
  else
    fail "in a session, the $backend backend is not the image's own unit: $(in_guest app systemctl --user \
      --no-pager --no-legend --plain list-units --all '*portal*' || true)"
  fi
done

echo "== an app on its own, after the session"
in_guest app pkill -f 'socket=wayland-1'
for _ in $(seq 60); do
  in_guest app systemctl --user is-active -q graphical-session.target || break
  sleep 0.5
done
app app "after a session" WAYLAND_DISPLAY=wayland-0
settings app "after a session"

if [[ $FAILED -ne 0 ]]; then
  for g in "${GUESTS[@]}"; do
    echo "== $g: the keeper's log (end)"
    docker logs "$g" 2>&1 | tail -n 80 | cut -c1-300
  done
  exit 1
fi
echo "portals: all passed"
