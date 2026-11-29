#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
dist=$tmp/dist
out=$tmp/layout
mkdir -p "$dist"
for arch in aarch64 x86_64; do
  for file in "droidc-$arch-linux-android" "droidc-$arch-linux-musl" \
    "cgshim-$arch.so" "ifshim-$arch.so" "usbshim-$arch.so"; do
    printf '%s\n' "$file" > "$dist/$file"
  done
done

export DROIDC_ARTIFACT_VERSION=1.2.3 DROIDC_ARTIFACT_REVISION=0123456789
export DROIDC_ARTIFACT_SOURCE=https://github.com/droidc-dev/droidc
export DROIDC_ARTIFACT_CREATED=2026-01-02T03:04:05Z DROIDC_ARTIFACT_LICENSES=MIT
"$root/scripts/pack-engine-artifact.sh" "$dist" "$out"

jq -e '.imageLayoutVersion == "1.0.0"' "$out/oci-layout" > /dev/null
jq -e '
  .schemaVersion == 2 and .mediaType == "application/vnd.oci.image.index.v1+json" and
  ([.manifests[].platform] | sort_by(.architecture)) ==
    [{"os":"android","architecture":"amd64"},{"os":"android","architecture":"arm64"}] and
  .annotations == {
    "org.opencontainers.image.version":"1.2.3",
    "org.opencontainers.image.revision":"0123456789",
    "org.opencontainers.image.source":"https://github.com/droidc-dev/droidc",
    "org.opencontainers.image.created":"2026-01-02T03:04:05Z",
    "org.opencontainers.image.licenses":"MIT"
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

for platform in arm64 amd64; do
  case "$platform" in
    arm64) arch=aarch64 ;;
    amd64) arch=x86_64 ;;
  esac
  descriptor=$(jq -c --arg platform "$platform" '.manifests[] | select(.platform.architecture == $platform)' "$out/index.json")
  check_descriptor "$descriptor"
  manifest=$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$descriptor")
  jq -e --slurpfile index "$out/index.json" '
    .schemaVersion == 2 and .mediaType == "application/vnd.oci.image.manifest.v1+json" and
    .artifactType == "application/vnd.droidc.engine.v1" and .annotations == $index[0].annotations and
    .config.mediaType == "application/vnd.oci.empty.v1+json" and
    ([.layers[].mediaType] | all(. == "application/octet-stream")) and
    ([.layers[].annotations["org.opencontainers.image.title"]] | sort) ==
      (["libdroidc.so","libdroidc-guest.so","libcgshim.so","libifshim.so","libusbshim.so"] | sort)
  ' "$manifest" > /dev/null
  config=$(jq -c '.config' "$manifest")
  check_descriptor "$config"
  [ "$(cat "$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$config")")" = '{}' ]
  for pair in "libdroidc.so:droidc-$arch-linux-android" "libdroidc-guest.so:droidc-$arch-linux-musl" \
    "libcgshim.so:cgshim-$arch.so" "libifshim.so:ifshim-$arch.so" "libusbshim.so:usbshim-$arch.so"; do
    title=${pair%%:*}
    file=${pair#*:}
    layer=$(jq -c --arg title "$title" '.layers[] | select(.annotations["org.opencontainers.image.title"] == $title)' "$manifest")
    check_descriptor "$layer"
    cmp "$dist/$file" "$out/blobs/sha256/$(jq -r '.digest | ltrimstr("sha256:")' <<< "$layer")"
  done
done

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
echo "Engine OCI layout checks passed"
