#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
dist=$tmp/dist
out=$tmp/layout
mkdir -p "$dist"
for arch in aarch64 x86_64 armv7; do
  for file in "droidc-$arch-linux-android" "droidc-$arch-linux-musl" \
    "cgshim-$arch.so" "ifshim-$arch.so" "usbshim-$arch.so" "procshim-$arch.so" "bufshim-$arch.so" "xrshim-$arch.so"; do
    printf '%s\n' "$file" > "$dist/$file"
  done
done
for arch in aarch64 x86_64; do
  for file in "droidc-launch-$arch" "guesthook-$arch.so" "portal-$arch.tar.zst"; do
    printf '%s\n' "$file" > "$dist/$file"
  done
done

export DROIDC_ARTIFACT_VERSION=1.2.3 DROIDC_ARTIFACT_REVISION=0123456789
export DROIDC_ARTIFACT_SOURCE=https://github.com/droidc-dev/droidc
export DROIDC_ARTIFACT_CREATED=2026-01-02T03:04:05Z DROIDC_ARTIFACT_LICENSES=MIT
export DROIDC_HOST_LINK_PROTOCOL=0 DROIDC_SELKIE_MIN_VERSION=1.2.0
"$root/scripts/pack-engine-artifact.sh" "$dist" "$out"

jq -e '.imageLayoutVersion == "1.0.0"' "$out/oci-layout" > /dev/null
jq -e '
  .schemaVersion == 2 and .mediaType == "application/vnd.oci.image.index.v1+json" and
  ([.manifests[].platform] | sort_by(.architecture)) ==
    [{"os":"android","architecture":"amd64"},{"os":"android","architecture":"arm","variant":"v7"},{"os":"android","architecture":"arm64"}] and
  .annotations == {
    "org.opencontainers.image.version":"1.2.3",
    "org.opencontainers.image.revision":"0123456789",
    "org.opencontainers.image.source":"https://github.com/droidc-dev/droidc",
    "org.opencontainers.image.created":"2026-01-02T03:04:05Z",
    "org.opencontainers.image.licenses":"MIT",
    "io.github.droidc.host-link.protocol":"0",
    "io.github.droidc.selkie.min-version":"1.2.0"
  }' "$out/index.json" > /dev/null

check_descriptor() {
  local descriptor=$1 digest size blob
  digest=$(jq -r '.digest' <<< "$descriptor")
  size=$(jq -r '.size' <<< "$descriptor")
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]]
  blob=$out/blobs/sha256/${digest#sha256:}
  [ "$(sha256sum "$blob" | cut -d ' ' -f 1)" = "${digest#sha256:}" ]
  [ "$(wc -c < "$blob")" -eq "$size" ]
}

for platform in arm64 amd64 arm; do
  case "$platform" in
    arm64) arch=aarch64 ;;
    amd64) arch=x86_64 ;;
    arm) arch=armv7 ;;
  esac
  descriptor=$(jq -c --arg platform "$platform" '.manifests[] | select(.platform.architecture == $platform)' "$out/index.json")
  check_descriptor "$descriptor"
  manifest=$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$descriptor")
  # The direct launcher, its hook and the portal are 64-bit only.
  launch=yes
  pairs=("libdroidc-launch.so:droidc-launch-$arch" "libguesthook.so:guesthook-$arch.so" "libportal.so:portal-$arch.tar.zst")
  if [ "$arch" = armv7 ]; then
    launch=no
    pairs=()
  fi
  jq -e --slurpfile index "$out/index.json" --arg launch "$launch" '
    .schemaVersion == 2 and .mediaType == "application/vnd.oci.image.manifest.v1+json" and
    .artifactType == "application/vnd.droidc.engine.v1" and .annotations == $index[0].annotations and
    .config.mediaType == "application/vnd.oci.empty.v1+json" and
    ([.layers[].mediaType] | all(. == "application/octet-stream")) and
    ([.layers[].annotations["org.opencontainers.image.title"]] | sort) ==
      (["libdroidc.so","libdroidc-guest.so","libcgshim.so","libifshim.so","libusbshim.so","libprocshim.so","libbufshim.so","libxrshim.so"]
        + (if $launch == "yes" then ["libdroidc-launch.so","libguesthook.so","libportal.so"] else [] end) | sort)
  ' "$manifest" > /dev/null
  config=$(jq -c '.config' "$manifest")
  check_descriptor "$config"
  [ "$(cat "$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$config")")" = '{}' ]
  for pair in "libdroidc.so:droidc-$arch-linux-android" "libdroidc-guest.so:droidc-$arch-linux-musl" \
    "libcgshim.so:cgshim-$arch.so" "libifshim.so:ifshim-$arch.so" "libusbshim.so:usbshim-$arch.so" "libprocshim.so:procshim-$arch.so" "libbufshim.so:bufshim-$arch.so" "libxrshim.so:xrshim-$arch.so" \
    ${pairs[@]+"${pairs[@]}"}; do
    title=${pair%%:*}
    file=${pair#*:}
    layer=$(jq -c --arg title "$title" '.layers[] | select(.annotations["org.opencontainers.image.title"] == $title)' "$manifest")
    check_descriptor "$layer"
    cmp "$dist/$file" "$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$layer")"
  done
done

export DROIDC_HOST_LINK_PROTOCOL=42
for min_version in unset empty; do
  if [ "$min_version" = unset ]; then
    unset DROIDC_SELKIE_MIN_VERSION
  else
    export DROIDC_SELKIE_MIN_VERSION=
  fi
  optional_out=$tmp/layout-$min_version
  "$root/scripts/pack-engine-artifact.sh" "$dist" "$optional_out"
  jq -e '.annotations["io.github.droidc.host-link.protocol"] == "42" and
    (.annotations | has("io.github.droidc.selkie.min-version") | not)' "$optional_out/index.json" > /dev/null
  while IFS= read -r digest; do
    jq -e --slurpfile index "$optional_out/index.json" '.annotations == $index[0].annotations' \
      "$optional_out/blobs/sha256/$digest" > /dev/null
  done < <(jq -r '.manifests[].digest | ltrimstr("sha256:")' "$optional_out/index.json")
done

for protocol in unset '' -1 1.0 abc '1 2' '+1'; do
  if [ "$protocol" = unset ]; then
    unset DROIDC_HOST_LINK_PROTOCOL
  else
    export DROIDC_HOST_LINK_PROTOCOL=$protocol
  fi
  if "$root/scripts/pack-engine-artifact.sh" "$dist" "$tmp/invalid" 2>"$tmp/error"; then
    echo "Expected invalid host-link protocol to be rejected: $protocol" >&2
    exit 1
  fi
  grep -q 'DROIDC_HOST_LINK_PROTOCOL must be set to a plain non-negative integer' "$tmp/error"
  [ ! -e "$tmp/invalid" ]
done
export DROIDC_HOST_LINK_PROTOCOL=0

if "$root/scripts/pack-engine-artifact.sh" "$dist" "$out" 2>/dev/null; then
  echo "Expected nonempty output directory to be rejected" >&2
  exit 1
fi
rm "$dist/usbshim-x86_64.so"
if "$root/scripts/pack-engine-artifact.sh" "$dist" "$tmp/missing" 2>/dev/null; then
  echo "Expected missing input to be rejected" >&2
  exit 1
fi
[ ! -e "$tmp/missing" ]
printf 'usbshim\n' > "$dist/usbshim-x86_64.so"
rm "$dist/droidc-launch-aarch64"
if "$root/scripts/pack-engine-artifact.sh" "$dist" "$tmp/missing" 2>"$tmp/error"; then
  echo "Expected a missing direct launcher to be rejected" >&2
  exit 1
fi
grep -q 'Missing engine file: .*/droidc-launch-aarch64' "$tmp/error"
[ ! -e "$tmp/missing" ]
echo "Engine OCI layout checks passed"
