#!/usr/bin/env bash
# End-to-end check used by CI: switch / status / run / second switch / rollback / gc against
# real registries. Usage: tests/ci-integration.sh /path/to/droidc ROOT_DIR
set -euo pipefail
D=$(readlink -f "$1"); ROOT=$2
export DROIDC_L2S_PREFIX=${DROIDC_L2S_PREFIX:-.proot.l2s.}   # Ubuntu's proot is upstream proot-me
J() { "$D" --root "$ROOT" --json "$@" | tee -a "$ROOT.log" | tail -n1; }
fail() { echo "FAIL: $*" >&2; exit 1; }
mkdir -p "$(dirname "$ROOT")"; : > "$ROOT.log"
ROOT_REAL=$(readlink -f "$ROOT")

# Run a command inside the current deployment. proot first (what Selkie uses; Ubuntu's 5.1.0 is not
# reliable on GitHub runners), else `droidc enter` as root (namespaces + chroot, what Selkie uses with
# root).
run_in() {
  if [ "${USE_CHROOT:-0}" != 1 ] && PROOT_NO_SECCOMP=1 proot -r "$ROOT/current/rootfs" -w / "$@"; then return 0; fi
  echo "(proot failed, using droidc enter)" >&2
  USE_CHROOT=1
  sudo "$D" --root "$ROOT_REAL" enter -- "$@"
}

echo "== platform"; "$D" --json platform | tail -n1

echo "== switch (centos-bootc:stream10, link2symlink)"
R1=$(J switch quay.io/centos-bootc/centos-bootc:stream10 --insecure-allow-unsigned --links link2symlink)
echo "$R1" | jq -e '.ok == true and .data.changed == true' >/dev/null || fail "switch: $R1"
ID1=$(echo "$R1" | jq -r .data.id)
echo "$R1" | jq '.data.deployment.stats'
S=$(J status)
[ "$(echo "$S" | jq -r .data.current.id)" = "$ID1" ] || fail "status current"
[ "$(echo "$S" | jq -r .data.current.insecure)" = "true" ] || fail "insecure flag"
grep -q 'CentOS Stream' "$ROOT/current/rootfs/usr/lib/os-release" || fail "os-release"
grep -q '"10' "$ROOT/current/rootfs/usr/lib/os-release" || fail "os-release version"
[ "$(readlink "$ROOT/current")" = "deployments/$ID1" ] || fail "current is not a relative link"

echo "== run in the deployment (proot)"
OUT=$(run_in /usr/bin/cat /etc/os-release)
echo "$OUT" | grep -q 'CentOS Stream' || fail "proot cat"
run_in /usr/bin/true || fail "proot true (hard-linked binary)"

# The direct launcher (crates/droidc-launch) on the same deployment: the image's own shell, rpm and
# dnf, started from `shell-spec --launcher direct` the way Selkie starts them. No proot, no root.
if [ -n "${DROIDC_LAUNCH_BIN:-}" ]; then
  echo "== run in the deployment (direct launcher)"
  LAUNCH=$(readlink -f "$DROIDC_LAUNCH_BIN")
  SPEC=$(J shell-spec --launcher direct)
  echo "$SPEC" | jq -e '.ok and .data.launcher.kind == "direct" and .data.launcher.requires_root == false
    and .data.launcher.link2symlink == true and .data.launcher.hook == "/usr/lib/droidc/guesthook.so"
    and (.data.launcher.patched | length >= 2) and (.data.shims | index("/usr/bin/sudo"))' >/dev/null \
    || fail "shell-spec --launcher direct: $SPEC"
  echo "$SPEC" | jq -c '.data.launcher'
  # Patched copies of the loader and libc are bound over the image's own, which stay as they were.
  while IFS=$'\t' read -r host guest; do
    [ -f "$host" ] || fail "direct: no patched copy at $host"
    case "$host" in "$ROOT_REAL"/direct/*) ;; *) fail "direct: $host is not in the side cache" ;; esac
    if cmp -s "$host" "$(readlink -f "$ROOT/current/rootfs$guest")"; then fail "direct: $guest was not patched"; fi
    case "$guest" in /usr/lib64/* | /usr/lib/*) ;; *) fail "direct: $guest is not where the guest sees its loader and libc" ;; esac
    # The guest reads the patched copy through that name.
    direct_plain=("$LAUNCH" --link2symlink -r "$ROOT/current/rootfs" -b "$host:$guest" -b /proc)
    [ "$("${direct_plain[@]}" -- /usr/bin/sha256sum "$guest" | cut -d ' ' -f 1)" = "$(sha256sum "$host" | cut -d ' ' -f 1)" ] \
      || fail "direct: the guest does not read the patched $guest"
  done < <(echo "$SPEC" | jq -r '.data.launcher.patched[] as $g | .data.binds[] | select(.guest == $g) | [.host, .guest] | @tsv')
  # New hard links get the prefix this proot reads (see DROIDC_L2S_PREFIX above); Selkie's are Termux's.
  DIRECT=("$LAUNCH" --link2symlink --l2s-prefix "$DROIDC_L2S_PREFIX" -0 -r "$(echo "$SPEC" | jq -r .data.rootfs)" -w /)
  while IFS=$'\t' read -r host guest; do
    DIRECT+=(-b "$host:$guest")
  done < <(echo "$SPEC" | jq -r '.data.binds[] | [.host, .guest] | @tsv')
  DIRECT+=(-b /dev -b /proc -b /sys)
  if [ -n "${DROIDC_GUESTHOOK:-}" ]; then
    DIRECT+=(-b "$(readlink -f "$DROIDC_GUESTHOOK"):/usr/lib/droidc/guesthook.so" --hook /usr/lib/droidc/guesthook.so)
  fi
  direct() { "${DIRECT[@]}" -- "$@"; }
  OUT=$(direct /usr/bin/cat /etc/os-release) || fail "direct cat"
  echo "$OUT" | grep -q 'CentOS Stream' || fail "direct cat: $OUT"
  direct /usr/bin/true || fail "direct true (hard-linked binary)"
  [ "$(direct /bin/sh -c 'id -u; readlink /proc/self/exe')" = "0
$(direct /usr/bin/readlink -f /usr/bin/readlink)" ] || fail "direct: identity and /proc/self/exe"
  N=$(direct /bin/sh -c 'rpm -qa | wc -l') || fail "direct rpm -qa"
  [ "$N" -gt 100 ] || fail "direct rpm -qa: $N packages"
  OUT=$(direct /usr/bin/rpm -q glibc bash) || fail "direct rpm -q"
  echo "$OUT" | grep -q '^glibc-' || fail "direct rpm -q: $OUT"
  # dnf (Python) wants its log directory; a new container's /var has none yet.
  direct /usr/bin/mkdir -p /var/log || fail "direct mkdir"
  OUT=$(direct /usr/bin/dnf --version) || fail "direct dnf --version: $OUT"
  echo "$OUT" | head -n1
  OUT=$(direct /usr/bin/dnf repolist --cacheonly) || fail "direct dnf repolist"
  echo "$OUT" | grep -q 'baseos' || fail "direct dnf repolist: $OUT"
  # State written through the launcher lands in the container's /var, outside the deployment.
  OUT=$(direct /bin/sh -c 'mkdir -p /var/tmp/direct && echo written > /var/tmp/direct/probe && mv /var/tmp/direct/probe /var/tmp/direct/moved && cat /var/tmp/direct/moved') \
    || fail "direct write"
  [ "$OUT" = written ] || fail "direct write: $OUT"
  [ "$(cat "$ROOT/var/tmp/direct/moved")" = written ] || fail "direct: the write is not in the container's /var"
  # Hard links: made as proot's link2symlink makes them (Android refuses link(2) to an app), so that
  # the two launchers read each other's.
  OUT=$(direct /bin/sh -c 'cd /var/tmp/direct && echo linked > a && ln a b && ln b c && stat -c "%h %F" a c && rm a && stat -c %h b && cat c') \
    || fail "direct hard links"
  [ "$OUT" = "3 regular file
3 regular file
2
linked" ] || fail "direct hard links: $OUT"
  [ "$(readlink "$ROOT/var/tmp/direct/b")" = "$ROOT_REAL/var/tmp/direct/${DROIDC_L2S_PREFIX}a0001" ] \
    || fail "direct: a hard link is not a link2symlink chain: $(readlink "$ROOT/var/tmp/direct/b")"
  # (Ubuntu's proot has no link2symlink to compare with; Selkie's emulator test runs both launchers
  # on one tree.)
  OUT=$(direct /bin/sh -c 'cd /var/tmp/direct && rm b c && ls -A') || fail "direct: removing hard links"
  [ "$OUT" = moved ] || fail "direct: hard links left files behind: $OUT"
  rm -rf "$ROOT/var/tmp/direct" "$ROOT/var/log"
  # dnf and Flatpak, whole: tests/guest-packages.sh in the guest. Flatpak's sandboxes are started by
  # the spawner on the host, with this same launcher, as in Selkie.
  SPAWNER="droidc-ci-$$"
  PKG=("${DIRECT[@]}" -b "$D:/usr/bin/droidc" -b "$(readlink -f /etc/resolv.conf):/etc/resolv.conf"
    -b "$(readlink -f "$(dirname "$0")/guest-packages.sh"):/run/guest-packages.sh")
  while read -r shim; do PKG+=(-b "$D:$shim"); done < <(echo "$SPEC" | jq -r '.data.shims[]')
  "$D" spawn-server --socket "$SPAWNER" -- "${PKG[@]}" 2> "$ROOT.spawner.log" &
  SPAWNER_PID=$!
  OUT=$(env -i PATH=/usr/bin:/usr/sbin TERM=dumb DROIDC_SPAWNER="$SPAWNER" \
    ${https_proxy:+https_proxy="$https_proxy"} "${PKG[@]}" -- /bin/bash /run/guest-packages.sh 2>&1) \
    || { echo "$OUT"; tail -n 5 "$ROOT.spawner.log"; kill "$SPAWNER_PID"; fail "direct: dnf and Flatpak"; }
  kill "$SPAWNER_PID"; wait "$SPAWNER_PID" 2>/dev/null || true
  echo "$OUT"
  [ "$(echo "$OUT" | tail -n1)" = PACKAGES-OK ] || fail "direct: dnf and Flatpak"
  echo "direct launcher: $N packages listed"
fi

echo "== /usr is read-only in the guest (plain proot and Selkie's -i uid:gid); /etc is not"
G=(env PROOT_NO_SECCOMP=1 proot -r "$ROOT/current/rootfs" -w /)
if "${G[@]}" /usr/bin/true 2>/dev/null; then
  for ids in "" "-i $(id -u):$(id -g)"; do
    # shellcheck disable=SC2086 # $ids is an optional flag and its value on purpose
    for p in /usr/probe /usr/etc/probe; do
      if OUT=$("${G[@]}" $ids /usr/bin/touch "$p" 2>&1); then fail "proot $ids: touch $p succeeded"; fi
      echo "$OUT" | grep -q 'Permission denied' || fail "proot $ids: touch $p: $OUT"
    done
    # shellcheck disable=SC2086
    "${G[@]}" $ids /bin/sh -c 'touch /etc/probe && rm /etc/probe' || fail "proot $ids: /etc not writable"
  done
  [ ! -e "$ROOT/current/rootfs/usr/probe" ] || fail "/usr/probe was created"
  # Fake root (-0, Selkie's root mode) emulates root, which ignores the bits: not checked.
else
  echo "(proot does not run here: skipped)"
fi

echo "== shell-spec"
J shell-spec | jq -e '.ok and (.data.binds | length == 3) and (.data.shims | index("/usr/bin/sudo"))' >/dev/null || fail "shell-spec"

echo "== enter (root: namespaces + chroot, link2symlink chains via the root self-bind)"
J shell-spec --launcher chroot | jq -e '.ok and .data.launcher.kind == "chroot" and (.data.binds | length == 4) and (.data.shims | length == 0)' >/dev/null || fail "shell-spec chroot"
OUT=$(sudo "$D" --root "$ROOT_REAL" enter --env FOO=bar -- /bin/sh -c 'echo "pid=$$ foo=$FOO"; cat /etc/os-release; ls /run/droidc/root/deployments; echo "ptmx=$(readlink /dev/ptmx) cg=$(cat /proc/self/cgroup)"; ls /dev')
echo "$OUT" | grep -q 'pid=2 foo=bar' || fail "enter pid/env: $OUT"
echo "$OUT" | grep -q 'CentOS Stream' || fail "enter os-release"
echo "$OUT" | grep -qx 'ptmx=pts/ptmx cg=0::/' || fail "enter /dev/ptmx or cgroup namespace: $OUT"
! echo "$OUT" | grep -qE '^(sd[a-z]|nvme|loop|kmsg|mem)' || fail "enter: host /dev leaked: $OUT"
# without a pid namespace, init kills what the command left behind
sudo env DROIDC_ENTER_NO_NS=pid "$D" --root "$ROOT_REAL" enter -- /bin/sh -c '(setsid sleep 4245 &); exit 0'
pgrep -x sleep -a | grep -q 4245 && fail "enter left a process behind without a pid namespace"
sudo "$D" --root "$ROOT_REAL" enter -- /usr/bin/true || fail "enter true (link2symlink binary)"
RC=0; sudo "$D" --root "$ROOT_REAL" enter -- /bin/sh -c 'exit 3' || RC=$?
[ "$RC" = 3 ] || fail "enter exit status $RC"
[ -z "$(findmnt -rn -o TARGET | grep -F "$ROOT_REAL/" || true)" ] || fail "enter leaked mounts"

echo "== killing enter tears the guest down (with a pid namespace, and without one as on Android)"
guests() { pgrep -fc '^sleep 424[67]$' || true; }
for nons in "" pid; do
  sudo env DROIDC_ENTER_NO_NS=$nons "$D" --root "$ROOT_REAL" enter -- /bin/sh -c '(setsid sleep 4246 &); sleep 4247' 2>/dev/null &
  n=0; for i in $(seq 100); do n=$(guests); [ "$n" -ge 2 ] && break; sleep 0.1; done
  [ "$n" -ge 2 ] || fail "guest did not start (no ns: ${nons:-none})"
  sudo pkill -TERM -f -- "^$D --root $ROOT_REAL enter" || fail "no enter process to kill"
  for i in $(seq 100); do n=$(guests); [ "$n" = 0 ] && break; sleep 0.1; done
  [ "$n" = 0 ] || fail "killing enter left $n guest processes (no ns: ${nons:-none})"
  wait || true
done

echo "== fix-ownership (root), then non-root commands refuse, then --undo"
F=$(sudo "$D" --root "$ROOT_REAL" --json fix-ownership | tail -n1)
echo "$F" | jq -c '.data | {applied, via_l2s, xattr_errors, skipped}'
# sudo drops DROIDC_L2S_PREFIX: link2symlink chains must be followed anyway
echo "$F" | jq -e '.ok and .data.applied > 1000 and .data.via_l2s > 1000' >/dev/null || fail "fix-ownership: $F"
P=$(sudo "$D" --root "$ROOT_REAL" enter -- stat -L -c '%u %a' /usr/bin/passwd)
[ "$P" = "0 4755" ] || fail "passwd after fix-ownership: $P"
# root commands hand droidc's own files back to the root's owner
for f in lock policy.json "deployments/$ID1/deployment.json" blobs; do
  [ "$(stat -c %u "$ROOT_REAL/$f")" = "$(id -u)" ] || fail "$f not handed back after a root command"
done
J shell-spec --launcher chroot | jq -e '[.data.launcher.warnings[] | select(test("ownership"))] | length == 0' >/dev/null \
  || fail "ownership warning after fix-ownership"
NR=$(J upgrade || true)   # droidc exits 1 when it refuses (pipefail)
echo "$NR" | jq -e '.ok == false and .error.kind == "invalid"' >/dev/null || fail "non-root upgrade should refuse: $NR"
U=$(sudo "$D" --root "$ROOT_REAL" --json fix-ownership --undo | tail -n1)
echo "$U" | jq -e '.ok' >/dev/null || fail "undo: $U"
LEFT=$(sudo find "$ROOT_REAL" ! -user "$(id -u)" -print -quit)
[ -z "$LEFT" ] || fail "undo left files not owned by $(id -un): $LEFT"

echo "== upgrade is a no-op"
J upgrade | jq -e '.ok and .data.changed == false' >/dev/null || fail "upgrade no-op"

echo "== second switch (stream9: a different digest)"
R2=$(J switch quay.io/centos-bootc/centos-bootc:stream9 --insecure-allow-unsigned --links link2symlink)
echo "$R2" | jq -e '.ok and .data.changed' >/dev/null || fail "switch2: $R2"
ID2=$(echo "$R2" | jq -r .data.id)
[ "$ID1" != "$ID2" ] || fail "digests should differ"
S=$(J status)
[ "$(echo "$S" | jq -r .data.current.id)" = "$ID2" ] || fail "current after switch2"
[ "$(echo "$S" | jq -r .data.previous.id)" = "$ID1" ] || fail "previous after switch2"
grep -q 'CentOS Stream' "$ROOT/current/rootfs/usr/lib/os-release" || fail "os-release 2"

echo "== rollback"
J rollback | jq -e '.ok and .data.changed' >/dev/null || fail "rollback"
S=$(J status)
[ "$(echo "$S" | jq -r .data.current.id)" = "$ID1" ] || fail "current after rollback"
[ "$(echo "$S" | jq -r .data.previous.id)" = "$ID2" ] || fail "previous after rollback"
run_in /usr/bin/cat /etc/os-release | grep -q 'CentOS Stream' || fail "proot after rollback"

echo "== gc"
G=$(J gc); echo "$G" | jq -e '.ok' >/dev/null || fail "gc"
test -d "$ROOT/deployments/$ID1" -a -d "$ROOT/deployments/$ID2" || fail "gc removed a kept deployment"

echo "== named container: same image, no download, own state"
C=$(J --container dev switch quay.io/centos-bootc/centos-bootc:stream9 --insecure-allow-unsigned --links link2symlink)
echo "$C" | jq -e --arg id "$ID2" '.ok and .data.changed and .data.id == $id and .data.deployment.stats.download_bytes == 0' >/dev/null \
  || fail "switch in container dev: $C"
[ "$(readlink "$ROOT/containers/dev/current")" = "deployments/$ID2" ] || fail "dev current link"
grep -q 'CentOS Stream' "$ROOT/containers/dev/current/rootfs/usr/lib/os-release" || fail "dev os-release"
S=$(J --container dev status)
echo "$S" | jq -e --arg id "$ID2" '.data.container == "dev" and .data.current.id == $id and .data.previous == null' >/dev/null || fail "dev status: $S"
S=$(J status)
[ "$(echo "$S" | jq -r .data.current.id)" = "$ID1" ] || fail "default current changed by dev"
L=$(J container list)
echo "$L" | jq -e '[.data.containers[].name] == ["default","dev"]' >/dev/null || fail "container list: $L"
J --container dev shell-spec | jq -e '.data.env.DROIDC_CONTAINER == "dev" and (.data.rootfs | endswith("/containers/dev/current/rootfs"))' >/dev/null \
  || fail "dev shell-spec"
RM=$(J container rm dev)
echo "$RM" | jq -e '.ok and .data.removed == "dev"' >/dev/null || fail "container rm: $RM"
test ! -e "$ROOT/containers/dev" || fail "dev still there"
test -d "$ROOT/deployments/$ID2" || fail "rm dev touched the default container"
J status | jq -e --arg id "$ID2" '.data.previous.id == $id' >/dev/null || fail "default previous after rm dev"

echo "== switch --apply-ownership (root, activates the present stream9 deployment), upgrade keeps it"
A=$(sudo "$D" --root "$ROOT_REAL" --json switch quay.io/centos-bootc/centos-bootc:stream9 --insecure-allow-unsigned --links link2symlink --apply-ownership | tail -n1)
echo "$A" | jq -e --arg id "$ID2" '.ok and .data.changed and .data.id == $id and .data.ownership.ownership == "image" and .data.deployment.ownership == "image"' >/dev/null \
  || fail "switch --apply-ownership: $A"
P=$(sudo "$D" --root "$ROOT_REAL" enter -- stat -L -c '%u %a' /usr/bin/passwd)
[ "$P" = "0 4755" ] || fail "passwd after switch --apply-ownership: $P"
UP=$(sudo "$D" --root "$ROOT_REAL" --json upgrade | tail -n1)
echo "$UP" | jq -e '.ok and .data.changed == false and .data.ownership == null and .data.deployment.ownership == "image"' >/dev/null \
  || fail "root upgrade of an image-owned deployment: $UP"
sudo "$D" --root "$ROOT_REAL" --json fix-ownership --undo | tail -n1 | jq -e .ok >/dev/null || fail "final undo"

echo "== last line of every command is a result"
tail -n1 "$ROOT.log" | jq -e '.event == "result"' >/dev/null || fail "last line"
echo "OK"
