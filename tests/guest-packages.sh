#!/bin/bash
# Package managers in a guest, for tests/ci-integration.sh (and, as a copy, Selkie's emulator test):
# installs Flatpak with dnf from the image's own repositories, checks what rpm unpacked, removes a
# package, then builds a small runtime and app, installs them from a local repository and runs the
# app in its sandbox. Runs as (fake) root in an RPM-based guest; needs the network for dnf only, and
# droidc's spawner (DROIDC_SPAWNER) for the sandbox. Prints PACKAGES-OK last.
set -euo pipefail
fail() { echo "FAIL: $*"; exit 1; }
mkdir -p /var/log /var/tmp /var/roothome
export HOME=/root LANG=C.UTF-8
unset XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS

echo "== dnf install"
usr_mode=$(stat -c %a /usr /usr/bin)
before=$(rpm -qa | sort)
dnf -y --setopt=install_weak_deps=False --setopt=retries=5 install flatpak tree > /var/tmp/dnf.log 2>&1 \
  || { tail -n 30 /var/tmp/dnf.log; fail "dnf install"; }
new=$(comm -13 <(echo "$before") <(rpm -qa | sort) | grep -v '^gpg-pubkey' || true)
grep -q '^flatpak-' <<< "$new" || fail "flatpak is not among the new packages: $new"
# Every file of every new package is where rpm says, with its contents and mode.
# shellcheck disable=SC2086 # one argument per package
rpm -V $new || fail "rpm -V"
[ "$(stat -c %a /usr /usr/bin)" = "$usr_mode" ] || fail "the modes of /usr changed"
tree --version >/dev/null || fail "tree"
dnf -y remove tree > /var/tmp/dnf.log 2>&1 || { tail -n 30 /var/tmp/dnf.log; fail "dnf remove"; }
[ ! -e /usr/bin/tree ] || fail "dnf remove left /usr/bin/tree"
echo "$(echo "$new" | wc -l) packages installed and verified"

echo "== flatpak: build, install, run, uninstall"
W=/var/tmp/flatpak-test; rm -rf $W; mkdir -p $W; cd $W
A=$(uname -m); RT=org.droidc.TestRuntime APP=org.droidc.TestApp
mkdir -p rt/usr/{bin,lib64,etc,share} rt/files app/files/bin app/export app/var
printf '[Runtime]\nname=%s\nruntime=%s\nsdk=%s\n' $RT "$RT/$A/1" "$RT/$A/1" > rt/metadata
printf '[Application]\nname=%s\nruntime=%s\nsdk=%s\ncommand=hello\n' $APP "$RT/$A/1" "$RT/$A/1" > app/metadata
for b in bash cat id mkdir readlink; do cp -L /usr/bin/$b rt/usr/bin/; done
cp -L /usr/sbin/ldconfig rt/usr/bin/
ln -s bash rt/usr/bin/sh
for l in $(ldd rt/usr/bin/{bash,cat,id} | grep -oE '/lib(64)?/[^ ]+' | sort -u); do cp -L "$l" rt/usr/lib64/; done
[ "$A" = x86_64 ] || cp -L /lib/ld-linux-* rt/usr/lib64/
[ "$A" = x86_64 ] || ln -s lib64 rt/usr/lib
cat > app/files/bin/hello <<'H'
#!/bin/sh
[ -e /.flatpak-info ] || exit 11
[ ! -e /usr/bin/dnf ] || exit 12
mkdir -p "$XDG_DATA_HOME" && echo kept > "$XDG_DATA_HOME/f" || exit 13
echo "hello $FLATPAK_ID $* $(cat "$XDG_DATA_HOME/f") $(readlink /proc/self/exe)"
H
chmod +x app/files/bin/hello
flatpak build-export --runtime repo rt 1 >/dev/null || fail "build-export runtime"
flatpak build-export repo app stable >/dev/null || fail "build-export app"
flatpak remote-add --no-gpg-verify droidc-test $W/repo || fail "remote-add"
flatpak install -y --noninteractive droidc-test $APP || fail "install"
OUT=$(flatpak list --columns=application)
grep -qx $APP <<< "$OUT" || fail "list: $OUT"
OUT=$(flatpak run $APP a b) || fail "run: $OUT"
[ "$OUT" = "hello $APP a b kept /usr/bin/readlink" ] || fail "run: $OUT"
flatpak uninstall -y --noninteractive $APP $RT || fail "uninstall"
OUT=$(flatpak list --columns=application)
if grep -q droidc <<< "$OUT"; then fail "still listed: $OUT"; fi
flatpak remote-delete droidc-test || fail "remote-delete"
cd /; rm -rf $W /var/tmp/dnf.log
echo PACKAGES-OK
