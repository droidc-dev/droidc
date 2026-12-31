#!/usr/bin/env bash
# Flatpaks in a real guest whose bwrap is droidc's (droidc#344): Flatpak lists and ends them, and the
# portals know which app asks. Chromium and Electron exit without Flatpak's Spawn portal, and GTK 4 apps
# without the image loaders glycin starts through it. The session's font configuration stays outside (#332).
#
# Usage: tests/flatpak.sh DROIDC SHIM_DIR [LAUNCHER]
#   DROIDC    a droidc binary the guest can run (the static musl build)
#   SHIM_DIR  has cgshim*.so, which `systemd --user` needs there, and procshim*.so
#   LAUNCHER  droidc-launch, to run the sandboxes under the direct launcher instead of proot
#
# Needs docker. The guest is a container without user namespaces and with a plain directory for
# /sys/fs/cgroup, as on Android, and a spawn-server beside it runs its sandboxes.
set -euo pipefail

[[ $# -eq 2 || $# -eq 3 ]] || { sed -n '6,10p' "$0"; exit 2; }
D=$(readlink -f "$1")
SHIMS=()
for shim in cgshim procshim; do
  so=$(find "$2" -maxdepth 1 -name "*$shim*.so" | head -n1)
  [[ -n $so ]] || { echo "no $shim*.so in $2" >&2; exit 2; }
  SHIMS+=(-v "$(readlink -f "$so"):/usr/lib/droidc/$shim.so:ro")
done
LAUNCHER=proot
if [[ $# -eq 3 ]]; then
  LAUNCHER=/usr/bin/droidc-launch
  SHIMS+=(-v "$(readlink -f "$3"):$LAUNCHER:ro")
fi
HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE=droidc-flatpak-test
GUEST=droidc-flatpak
WORK=$(mktemp -d)
RUN=/run/user/1000
FAILED=0

cleanup() {
  docker rm -f "$GUEST" >/dev/null 2>&1 || true
  # The guest's own user made these.
  docker run --rm -v "$WORK:/w" "$IMAGE" find /w -mindepth 1 -delete >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT

ok() {
  echo "ok: $*"
}

fail() {
  echo "FAIL: $*" >&2
  FAILED=1
}

USER_ENV=(HOME=/home/ubuntu XDG_RUNTIME_DIR="$RUN" DBUS_SESSION_BUS_ADDRESS="unix:path=$RUN/bus"
  DROIDC_SPAWNER=flatpak-test)

# in_guest argv: runs as the guest's user, on its bus.
in_guest() {
  docker exec -u 1000 "$GUEST" env "${USER_ENV[@]}" "$@"
}

# background LOG argv: the same, left running. The shell stays: Flatpak starts bwrap without most of the
# environment, and droidc looks for its spawner's name in the parents', which a session's programs have.
background() {
  local log=$1
  shift
  # shellcheck disable=SC2016 # for the guest's shell
  docker exec -d -u 1000 "$GUEST" env "${USER_ENV[@]}" \
    sh -c 'log=/tmp/$1; shift; "$@" >"$log" 2>&1; echo "exit status $?" >>"$log"' sh "$log" "$@"
}

# eventually SECONDS argv: until it succeeds.
eventually() {
  local end=$((SECONDS + $1))
  shift
  until "$@" >/dev/null 2>&1; do
    [[ $SECONDS -lt $end ]] || return 1
    sleep 0.5
  done
}

docker build -q -t "$IMAGE" -f "$HERE/flatpak/Containerfile" "$HERE/flatpak" >/dev/null

mkdir -p "$WORK/cgroup" "$WORK/root"
chmod -R 0777 "$WORK"
docker rm -f "$GUEST" >/dev/null 2>&1 || true
docker run -d --init --name "$GUEST" --security-opt seccomp=unconfined --security-opt apparmor=unconfined \
  --cap-add SYS_PTRACE --tmpfs /run:mode=1777,exec --tmpfs /tmp:mode=1777,exec \
  -v "$WORK/cgroup:/sys/fs/cgroup" -v "$WORK/root:/droot" \
  -v "$D:/usr/bin/droidc:ro" -v "$D:/usr/bin/bwrap:ro" "${SHIMS[@]}" "$IMAGE" sleep infinity >/dev/null
docker exec "$GUEST" install -d -m 700 -o 1000 -g 1000 "$RUN"
background spawner.log env PROOT_NO_SECCOMP=1 DROIDC_SANDBOX_DIR=/tmp \
  droidc spawn-server --socket flatpak-test -- "$LAUNCHER" -r / -w / -b /dev -b /proc -b /sys -b /tmp -b /run
background keeper.log env DROIDC_JOURNAL=stderr droidc --root /droot user-services --systemd on --stay
if ! eventually 60 docker exec "$GUEST" test -f "$RUN/droidc/state.json"; then
  docker exec "$GUEST" tail -n 60 /tmp/keeper.log
  echo "FAIL: the guest never got ready" >&2
  exit 1
fi
background backend.log python3 /ctx/backend.py
in_guest flatpak --user remote-add --no-gpg-verify test file:///repo
in_guest flatpak --user install -y --noninteractive test org.droidc.One org.droidc.Two >"$WORK/install.log" 2>&1 ||
  { cat "$WORK/install.log"; exit 1; }

echo "== an app"
# As a session starts it: with droidc's own font configuration, which the sandbox does not have.
FONTS=/run/droidc/fontconfig-test/fonts.conf
in_guest install -D -m 644 /dev/null "$FONTS"
background one.log env FONTCONFIG_FILE="$FONTS" SESSION_FONTS="$FONTS" flatpak run org.droidc.One stay one
eventually 60 docker exec "$GUEST" grep -q ^done /tmp/one.log || fail "the app never got through its checks"
said=$(docker exec "$GUEST" cat /tmp/one.log)
# expect WHAT ANSWER DESCRIPTION
expect() {
  if grep -qxF "$1: $2" <<<"$said"; then ok "$3"; else fail "$3: $said"; fi
}
expect sandbox org.droidc.One "the app gets a sandbox of its own, which is the same app"
expect started "a pid" "the app learns the pid of what the portal started"
expect image 2x2 "the app loads an image through glycin"
expect fonts "a configuration" "the app has its runtime's font configuration"
expect "session fonts" "no configuration" "and would have none with the session's"

echo "== which app asks"
background two.log flatpak run org.droidc.Two stay two
eventually 60 docker exec "$GUEST" grep -q ^notification /tmp/two.log || true
# Under proot an app can write to the file that says who it is.
in_guest timeout 60 flatpak run org.droidc.One lie >/dev/null 2>&1 || true
in_guest gdbus call --session --dest org.freedesktop.portal.Desktop --object-path /org/freedesktop/portal/desktop \
  --method org.freedesktop.portal.Notification.AddNotification host "{'title': <'test'>}" >/dev/null || true
notes=$(docker exec "$GUEST" cat /tmp/backend.log)
for want in "stay one from 'org.droidc.One'" "stay two from 'org.droidc.Two'" "lie from 'org.droidc.One'" "host from ''"; do
  if grep -qxF "$want" <<<"$notes"; then ok "a notification: $want"; else fail "no notification '$want' in: $notes"; fi
done

echo "== flatpak ps and kill"
listed() {
  local apps
  apps=$(in_guest flatpak ps --columns=application) && grep -qx "$1" <<<"$apps"
}
gone() {
  ! listed "$1"
}
for app in org.droidc.One org.droidc.Two; do
  if listed "$app"; then ok "flatpak ps lists $app"; else fail "flatpak ps does not list $app"; fi
done
if in_guest flatpak kill org.droidc.One && eventually 15 gone org.droidc.One &&
  ! docker exec "$GUEST" pgrep -f 'bin/app stay one' >/dev/null; then
  ok "flatpak kill ends an app"
else
  fail "flatpak kill does not end org.droidc.One: $(docker exec "$GUEST" pgrep -af 'bin/app' || true)"
fi
if listed org.droidc.Two; then ok "and no other"; else fail "org.droidc.Two went with it"; fi

if [[ $FAILED -ne 0 ]]; then
  for log in spawner keeper two backend; do
    echo "== the $log log (end)"
    docker exec "$GUEST" tail -n 40 "/tmp/$log.log" 2>&1 | cut -c1-300 || true
  done
  exit 1
fi
echo "flatpak: all passed"
