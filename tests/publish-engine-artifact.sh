#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export REAL_ORAS
REAL_ORAS=$(command -v oras)
export TEST_DEST="$tmp/registry" TEST_LOG="$tmp/log"
mkdir -p "$tmp/bin" "$tmp/dist"
for arch in aarch64 x86_64 armv7; do
  for file in "droidc-$arch-linux-android" "droidc-$arch-linux-musl" \
    "cgshim-$arch.so" "ifshim-$arch.so" "usbshim-$arch.so" "procshim-$arch.so" "bufshim-$arch.so" "xrshim-$arch.so"; do
    printf '%s\n' "$file" > "$tmp/dist/$file"
  done
done
for arch in aarch64 x86_64; do
  for file in "droidc-launch-$arch" "guesthook-$arch.so" "portal-$arch.tar.zst"; do
    printf '%s\n' "$file" > "$tmp/dist/$file"
  done
done

cat > "$tmp/bin/oras" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "oras $*" >> "$TEST_LOG"
case $1 in
  cp)
    if [ -e "${TEST_CP_FAIL_ONCE:-/nonexistent}" ]; then rm "$TEST_CP_FAIL_ONCE"; exit 1; fi
    exec "$REAL_ORAS" cp --from-oci-layout --to-oci-layout "$3" "$TEST_DEST:${4##*:}" ;;
  tag) exec "$REAL_ORAS" tag --oci-layout "$TEST_DEST@${2#*@}" "$3" ;;
  *) exit 1 ;;
esac
EOF
cat > "$tmp/bin/cosign" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "cosign $*" >> "$TEST_LOG"
if [ "$1" = sign ] && [ "${TEST_SIGN_FAIL:-}" = 1 ]; then exit 1; fi
EOF
chmod +x "$tmp/bin/oras" "$tmp/bin/cosign"
export PATH="$tmp/bin:$PATH"

export DROIDC_HOST_LINK_PROTOCOL=1 DROIDC_SELKIE_MIN_VERSION=0.1.0-mvp.1
"$root/scripts/pack-engine-artifact.sh" "$tmp/dist" "$tmp/source"
cp "$tmp/source/index.json" "$tmp/index.json"
digest=$(sha256sum "$tmp/index.json" | cut -d ' ' -f 1)
"$root/scripts/publish-engine-artifact.sh" "$tmp/source" example.test/engine sha-test main
"$REAL_ORAS" manifest fetch --oci-layout "$TEST_DEST:main" > "$tmp/fetched.json"
cmp "$tmp/index.json" "$tmp/fetched.json"
grep -Fx "cosign sign --yes --registry-referrers-mode legacy example.test/engine@sha256:$digest" "$TEST_LOG"
grep -F "cosign verify --certificate-oidc-issuer https://token.actions.githubusercontent.com" "$TEST_LOG"
grep -Fx "oras tag example.test/engine@sha256:$digest main" "$TEST_LOG"

rm -rf "$TEST_DEST"
: > "$TEST_LOG"
"$root/scripts/pack-engine-artifact.sh" "$tmp/dist" "$tmp/failure"
if TEST_SIGN_FAIL=1 "$root/scripts/publish-engine-artifact.sh" "$tmp/failure" example.test/engine staging main; then
  echo "Expected signing failure" >&2
  exit 1
fi
if grep -q '^oras tag ' "$TEST_LOG"; then
  echo "Published an alias after signing failed" >&2
  exit 1
fi

# A registry that fails once is asked again.
rm -rf "$TEST_DEST"
: > "$TEST_LOG"
touch "$tmp/once"
"$root/scripts/pack-engine-artifact.sh" "$tmp/dist" "$tmp/again"
TEST_CP_FAIL_ONCE="$tmp/once" ENGINE_RETRY_WAIT=0 "$root/scripts/publish-engine-artifact.sh" "$tmp/again" example.test/engine staging main
[ "$(grep -c '^oras cp ' "$TEST_LOG")" = 2 ]
echo "Engine publication checks passed"
