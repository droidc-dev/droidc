#!/usr/bin/env bash
# X11 programs in a GNOME session (droidc#342). Android hides process 1 from apps, and GNOME Shell then
# can't tell that it runs in no systemd unit: it left Xwayland running but serving nobody, so every program
# that connected waited for ever. X11 has to work, and where it can't, nothing may wait for it.
#
# The same session also looks at Android's network through droidc's NetworkManager, as GNOME Shell's menu
# shows it (#340).
#
# Usage: tests/x11.sh DROIDC SHIM_DIR
#   DROIDC    a droidc binary the guest can run (the static musl build)
#   SHIM_DIR  has cgshim*.so and procshim*.so
#
# Needs docker. The guest is a container with a plain directory for /sys/fs/cgroup and a /proc that shows
# its user only their own processes, which is how a guest sees both on Android.
set -euo pipefail

[[ $# -eq 2 ]] || { sed -n '9,11p' "$0"; exit 2; }
D=$(readlink -f "$1")
CGSHIM=$(readlink -f "$(find "$2" -maxdepth 1 -name '*cgshim*.so' | head -n1)")
PROCSHIM=$(readlink -f "$(find "$2" -maxdepth 1 -name '*procshim*.so' | head -n1)")
HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE=droidc-x11-test
WORK=$(mktemp -d)
RUN=/run/user/1000
# How long an X11 program gets to come back, connected or not.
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

# in_guest NAME argv: runs as the guest's user.
in_guest() {
  local name=droidc-x11-$1
  shift
  docker exec -u 1000:1000 "$name" env HOME=/tmp XDG_RUNTIME_DIR=$RUN "$@"
}

# wait_for NAME WHAT argv: until the command succeeds in the guest.
wait_for() {
  local name=$1 what=$2
  shift 2
  for _ in $(seq 120); do
    in_guest "$name" "$@" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  fail "$what never came in guest $name"
  return 1
}

# session NAME [K=V ...]: a guest with a GNOME session, started as Selkie does.
session() {
  local name=$1 c=droidc-x11-$1
  shift
  docker rm -f "$c" >/dev/null 2>&1 || true
  GUESTS+=("$c")
  mkdir -p "$WORK/$name/cgroup" "$WORK/$name/root"
  chmod -R 0777 "$WORK/$name"
  # SYS_ADMIN is for the guest's root, which mounts its /proc again; the user has no capabilities.
  docker run -d --name "$c" --cap-add SYS_ADMIN \
    --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
    --tmpfs /run:mode=1777,exec --tmpfs /tmp:mode=1777,exec \
    -v "$WORK/$name/cgroup:/sys/fs/cgroup" -v "$WORK/$name/root:/droot" -v "$D:/usr/bin/droidc:ro" \
    -v "$CGSHIM:/usr/lib/droidc/cgshim.so:ro" -v "$PROCSHIM:/usr/lib/droidc/procshim.so:ro" "$IMAGE" \
    sh -c "mount -o remount,hidepid=2 /proc && install -d -m 700 -o 1000 -g 1000 $RUN || exit 1
      setpriv --reuid=1000 --regid=1000 --clear-groups env HOME=/tmp XDG_RUNTIME_DIR=$RUN $* \
        droidc --root /droot user-services --systemd on --stay
      echo the keeper ended" >/dev/null
  wait_for "$name" "the keeper" test -f "$RUN/droidc/state.json" || return 1
  if in_guest "$name" test -e /proc/1; then
    fail "guest $name sees process 1, so it proves nothing"
  fi
  in_guest "$name" sh -c \
    'weston --backend=headless --socket=wayland-0 --idle-time=0 >/tmp/weston.log 2>&1 &'
  wait_for "$name" "the host's compositor" test -S "$RUN/wayland-0"
  in_guest "$name" droidc --root /droot session set --name GNOME --renderer wayland \
    --exec '["gnome-shell","--unsafe-mode","--headless","--virtual-monitor","1024x768"]' >/dev/null
  in_guest "$name" env "$@" LIBGL_ALWAYS_SOFTWARE=1 WAYLAND_DISPLAY=wayland-0 sh -c \
    'droidc --root /droot supervise --session --systemd on >/tmp/session.log 2>&1 &'
  wait_for "$name" "the desktop" test -S "$RUN/wayland-1"
}

# Where a program started in the session gets its display from: a terminal of Selkie's, and a unit of the
# user manager (which the bus's services are).
terminal() {
  local name=$1
  shift
  in_guest "$name" droidc --root /droot supervise -- timeout "$LIMIT" "$@" 2>&1
}
unit() {
  local name=$1
  shift
  in_guest "$name" env "DBUS_SESSION_BUS_ADDRESS=unix:path=$RUN/bus" \
    systemd-run --user --quiet --wait --collect --pipe timeout "$LIMIT" "$@" 2>&1
}

# network_menus NAME: GNOME Shell's quick settings follow Android from one network to the next.
network_menus() {
  local name=$1 link network out
  exec {link}> >(docker exec -i -u 1000:1000 "droidc-x11-$name" env HOME=/tmp XDG_RUNTIME_DIR=$RUN \
    droidc --root /droot supervise -- droidc --root /droot host-link >/dev/null 2>&1)
  for network in "wifi Android Wi-Fi" "cellular Mobile Broadband" "vpn Android VPN"; do
    echo '{"kind":"network","connected":true,"validated":true,"transport":"'"${network%% *}"'"}' >&"$link"
    for _ in $(seq 20); do
      sleep 0.5
      # Eval answers only in --unsafe-mode.
      out=$(in_guest "$name" env "DBUS_SESSION_BUS_ADDRESS=unix:path=$RUN/bus" \
        gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
        --method org.gnome.Shell.Eval 'Main.panel.statusArea.quickSettings._network.quickSettingsItems
          .filter(i => i.visible).map(i => i.subtitle).join()' 2>&1) || true
      [[ $out == "(true, '\"${network#* }\"')" ]] && break
    done
    if [[ $out == "(true, '\"${network#* }\"')" ]]; then
      echo "ok: the network menu shows ${network#* }"
    else
      fail "the network menu shows no ${network#* }: $out"
    fi
  done
  # The network goes before the link does: libnm takes a NetworkManager that vanishes apart in an order
  # the shell can't follow, whoever's it is.
  echo '{"kind":"network","connected":false}' >&"$link"
  sleep 1
  exec {link}>&-
  if out=$(in_guest "$name" grep -B1 -A3 'ui/status/network.js' /tmp/session.log); then
    fail "GNOME Shell's network menu threw: $out"
  fi
}

docker build -q -t "$IMAGE" -f "$HERE/x11/Containerfile" "$HERE/x11" >/dev/null

echo "== a GNOME session"
if session gnome; then
  wait_for gnome "the session's X display" grep -q ^DISPLAY= "$RUN/droidc/session.env" || true
  for from in terminal unit; do
    if out=$($from gnome xprop -root _NET_WM_NAME _NET_SUPPORTING_WM_CHECK) &&
      grep -q 'window id' <<<"$out"; then
      echo "ok: from a $from, X11 works, with a window manager"
    else
      fail "from a $from, no X11 in ${LIMIT}s: $out"
    fi
  done
  # Mutter's second display is its own.
  display=$(terminal gnome printenv DISPLAY | tail -n1 || true)
  want=$(in_guest gnome sed -n 's/.*Using public X11 display \(:[0-9]*\),.*/\1/p' /tmp/session.log)
  if [[ -n $want && $display == "$want" ]]; then
    echo "ok: a terminal's DISPLAY is the session's, $display"
  else
    fail "a terminal's DISPLAY is '$display', the session's is '$want'"
  fi
  network_menus gnome
fi

echo "== a GNOME session whose X11 fails"
if session broken DROIDC_PROCSHIM= DROIDC_X11_WAIT=5; then
  wait_for broken "the warning" grep -q 'takes no clients' /tmp/session.log || true
  in_guest broken grep -q 'Failed to init X11 display' /tmp/session.log ||
    fail "its X11 didn't fail, so it proves nothing"
  # The warning comes first.
  sleep 2
  for from in terminal unit; do
    started=$SECONDS
    if out=$($from broken xprop -root); then
      fail "from a $from, X11 works after all: $out"
    elif [[ $((SECONDS - started)) -lt $LIMIT ]] && grep -q 'unable to open display' <<<"$out"; then
      echo "ok: from a $from, an X11 program says at once that there is no display"
    else
      fail "from a $from, an X11 program waited $((SECONDS - started))s: $out"
    fi
    if [[ $($from broken printenv WAYLAND_DISPLAY | tail -n1) == wayland-1 ]]; then
      echo "ok: from a $from, the Wayland display is still there"
    else
      fail "from a $from, no Wayland display"
    fi
  done
fi

if [[ $FAILED -ne 0 ]]; then
  for g in "${GUESTS[@]}"; do
    echo "== $g: the session's log (end)"
    docker exec "$g" tail -n 60 /tmp/session.log 2>&1 | cut -c1-300 || true
    echo "== $g: the keeper's log (end)"
    docker logs "$g" 2>&1 | tail -n 40 | cut -c1-300
  done
  exit 1
fi
echo "x11: all passed"
