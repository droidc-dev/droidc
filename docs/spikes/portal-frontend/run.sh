#!/usr/bin/env bash
# What the upstream portal frontend does in a guest with no desktop's backend: which portals it
# offers for which backend interfaces, who it says is calling, and whether it runs from a bundle on
# an image that has none. The results are in README.md. Needs docker.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE=droidc-spike-portal-frontend

# --- in the guest ---

portals() {
  gdbus introspect --session -d org.freedesktop.portal.Desktop -o /org/freedesktop/portal/desktop |
    sed -n 's/^  interface org\.freedesktop\.\(host\.\)\{0,1\}portal\.\([A-Za-z]*\) .*/\2/p' | sort | xargs
}

# frontend INTERFACE...: the frontend, with the mock as the only backend, for those interfaces.
frontend() {
  local dir=$XDG_DATA_HOME/xdg-desktop-portal/portals i list=
  for i in "$@"; do list+="org.freedesktop.impl.portal.$i;"; done
  mkdir -p "$dir" "$XDG_CONFIG_HOME/xdg-desktop-portal"
  printf '[portal]\nDBusName=org.freedesktop.impl.portal.desktop.mock\nInterfaces=%s\n' "$list" >"$dir/mock.portal"
  printf '[preferred]\ndefault=mock\n' >"$XDG_CONFIG_HOME/xdg-desktop-portal/portals.conf"
  python3 /spike/mock.py backend &
  sleep 1
  /usr/libexec/xdg-desktop-portal 2>/dev/null &
  sleep 3
}

app() {
  weston --backend=headless --socket=wayland-0 --idle-time=0 >/dev/null 2>&1 &
  sleep 1.5
  WAYLAND_DISPLAY=wayland-0 GSK_RENDERER=cairo python3 /spike/app.py 2>/dev/null
}

desktop_file() {
  mkdir -p "$XDG_DATA_HOME/applications"
  printf '[Desktop Entry]\nType=Application\nName=Bare\nExec=python3\n' \
    >"$XDG_DATA_HOME/applications/org.example.Bare.desktop"
}

in_guest() {
  local case=$1
  shift
  case $case in
    offers)
      frontend "$@"
      echo "backend [$*]: $(portals)"
      ;;
    camera)
      frontend Access
      if [[ $1 = granted ]]; then
        gdbus call --session -d org.freedesktop.impl.portal.PermissionStore \
          -o /org/freedesktop/impl/portal/PermissionStore \
          -m org.freedesktop.impl.portal.PermissionStore.SetPermission devices true camera '' "['yes']" >/dev/null
      fi
      gdbus call --session -d org.freedesktop.portal.Desktop -o /org/freedesktop/portal/desktop \
        -m org.freedesktop.portal.Camera.AccessCamera '{}' >/dev/null
      sleep 1
      echo "camera: asked, permission store: $1"
      ;;
    dialog)
      [[ $1 = no-desktop-file ]] || desktop_file
      frontend FileChooser
      app
      ;;
    direct)
      python3 /spike/mock.py frontend &
      sleep 1
      app
      ;;
  esac
}

# On an image with musl and no portal: the frontend, from /bundle with its own loader.
in_bare_image() {
  r() { local p=$1; shift; /bundle/ld.so --library-path /bundle/lib "/bundle/bin/$p" "$@"; }
  export HOME=/tmp XDG_CURRENT_DESKTOP=mock XDG_RUNTIME_DIR=/tmp/rt DBUS_SESSION_BUS_ADDRESS=unix:path=/tmp/rt/bus
  mkdir -p /tmp/rt /tmp/.local/share/xdg-desktop-portal/portals /tmp/.config/xdg-desktop-portal
  printf '[portal]\nDBusName=x.y\nInterfaces=org.freedesktop.impl.portal.FileChooser;\n' \
    >/tmp/.local/share/xdg-desktop-portal/portals/mock.portal
  printf '[preferred]\ndefault=mock\n' >/tmp/.config/xdg-desktop-portal/portals.conf
  echo '<busconfig><type>session</type><listen>unix:path=/tmp/rt/bus</listen><auth>EXTERNAL</auth>
    <policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/>
    <allow own="*"/></policy></busconfig>' >/tmp/bus.conf
  r dbus-daemon --config-file=/tmp/bus.conf 2>/dev/null &
  sleep 1
  r xdg-permission-store &
  sleep 1
  r xdg-desktop-portal 2>/dev/null &
  sleep 3
  echo "bundle on $(sed -n "s/^ID=//p" /etc/os-release), libc $(basename /lib/ld-*): $(r gdbus introspect --session \
    -d org.freedesktop.portal.Desktop -o /org/freedesktop/portal/desktop |
    sed -n 's/^  interface org\.freedesktop\.portal\.\([A-Za-z]*\) .*/\1/p' | sort | xargs)"
}

make_bundle() {
  mkdir -p /bundle/lib /bundle/bin
  local b l
  for b in /usr/libexec/xdg-desktop-portal /usr/libexec/xdg-permission-store; do
    cp "$b" /bundle/bin/
    ldd "$b" | grep -o '/[^ ]*' | while read -r l; do cp -L "$l" /bundle/lib/; done
  done
  cp -L /bundle/lib/ld-linux-*.so.* /bundle/ld.so
  echo "bundle: $(du -cb /bundle/bin /bundle/lib | awk 'END { printf "%.1f MB", $1 / 1e6 }'), $(find /bundle/lib -type f | wc -l) libraries"
  # Only to look at it from in there.
  for b in /usr/bin/dbus-daemon /usr/bin/gdbus; do
    cp "$b" /bundle/bin/
    ldd "$b" | grep -o '/[^ ]*' | while read -r l; do cp -L "$l" /bundle/lib/; done
  done
}

case ${1:-} in
  --guest)
    shift
    in_guest "$@"
    exit
    ;;
  --make-bundle)
    make_bundle
    exit
    ;;
esac

# --- on the host ---

[[ ${1:-} = --no-build ]] || docker build -q -t "$IMAGE" -f "$HERE/Containerfile" "$HERE" >/dev/null
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

guest() {
  docker run --rm --network none -v "$HERE:/spike:ro" "$IMAGE" sh -c '
    export HOME=/tmp/h XDG_RUNTIME_DIR=/tmp/rt XDG_DATA_HOME=/tmp/h/data XDG_CONFIG_HOME=/tmp/h/config XDG_CURRENT_DESKTOP=mock
    mkdir -p -m 700 $HOME $XDG_RUNTIME_DIR
    # The direct case has no xdg-desktop-portal, only a service file that makes the name activatable.
    if [ "$1" = direct ]; then f=/usr/share/dbus-1/services/org.freedesktop.portal.Desktop.service
      if [ "$2" = activatable ]; then sed -i "/SystemdService/d;s|^Exec=.*|Exec=/bin/false|" $f; else rm $f; fi; fi
    exec timeout 40 dbus-run-session -- /spike/run.sh --guest "$@"' sh "$@" 2>/dev/null || true
}

n=0
run() {
  local label=$1
  shift
  n=$((n + 1))
  { echo "== $label"; "$@"; } >"$WORK/$(printf %02d "$n")" 2>&1 &
}
run "what each backend interface makes the frontend offer" guest offers
run "" guest offers FileChooser Wallpaper Print ScreenCast
run "" guest offers Access FileChooser Wallpaper Print ScreenCast
run "" guest offers AppChooser
run "" guest offers Access AppChooser Background
run "the camera portal's question" guest camera unset
run "" guest camera granted
run "GTK's file dialog, no desktop file" guest dialog no-desktop-file
run "GTK's file dialog, with a desktop file" guest dialog desktop-file
run "no frontend, FileChooser served directly, name not activatable" guest direct plain
run "the same, name activatable" guest direct activatable
bundle() {
  mkdir "$WORK/bundle"
  docker run --rm --network none -v "$HERE:/spike:ro" -v "$WORK/bundle:/bundle" "$IMAGE" /spike/run.sh --make-bundle
  # Alpine has no bash: the same functions, as sh reads them.
  { sed -n '/^in_bare_image()/,/^}/p' "$HERE/run.sh"; echo in_bare_image; } >"$WORK/bundle/bare.sh"
  docker run --rm --network none -v "$WORK/bundle:/bundle:ro" docker.io/library/alpine:3.23 sh /bundle/bare.sh
}
run "the frontend from a bundle, on Alpine" bundle
wait
sed '/^== $/d' "$WORK"/[0-9]*
