#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "Usage: $0 <dist-dir> <out-oci-layout-dir>" >&2
  exit 1
fi

dist=$1
out=$2
protocol=${DROIDC_HOST_LINK_PROTOCOL:-}
if [[ ! $protocol =~ ^[0-9]+$ ]]; then
  echo "DROIDC_HOST_LINK_PROTOCOL must be set to a plain non-negative integer" >&2
  exit 1
fi
root=$(cd "$(dirname "$0")/.." && pwd)
version=${DROIDC_ARTIFACT_VERSION:-$(sed -n '/^\[workspace.package\]/,/^\[/{s/^version = "\(.*\)"/\1/p;}' "$root/Cargo.toml")}
revision=${DROIDC_ARTIFACT_REVISION:-$(git -C "$root" rev-parse HEAD)}
source=${DROIDC_ARTIFACT_SOURCE:-https://github.com/droidc-dev/droidc}
created=${DROIDC_ARTIFACT_CREATED:-$(date -u +%Y-%m-%dT%H:%M:%SZ)}
# droidc's own, and what is in the portal bundle, which has the texts and says where the sources are.
portal_licenses="LGPL-2.1-or-later AND BSD-3-Clause AND Zlib AND GPL-3.0-or-later WITH GCC-exception-3.1"
licenses=${DROIDC_ARTIFACT_LICENSES:-MIT AND $portal_licenses}

for arch in aarch64 x86_64 armv7; do
  for file in "droidc-$arch-linux-android" "droidc-$arch-linux-musl" \
    "cgshim-$arch.so" "ifshim-$arch.so" "usbshim-$arch.so" "procshim-$arch.so" "bufshim-$arch.so" "xrshim-$arch.so"; do
    if [ ! -f "$dist/$file" ]; then
      echo "Missing engine file: $dist/$file" >&2
      exit 1
    fi
  done
done
# The direct launcher and its hook (docs/design/direct-launcher.md), and the portal for images without one
# (bundles/portal): 64-bit only.
for arch in aarch64 x86_64; do
  for file in "droidc-launch-$arch" "guesthook-$arch.so" "portal-$arch.tar.zst"; do
    if [ ! -f "$dist/$file" ]; then
      echo "Missing engine file: $dist/$file" >&2
      exit 1
    fi
  done
done

if [ -e "$out" ] && { [ ! -d "$out" ] || [ -n "$(ls -A "$out")" ]; }; then
  echo "Output must be an empty directory: $out" >&2
  exit 1
fi
mkdir -p "$out/blobs/sha256"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

jq -n --arg version "$version" --arg revision "$revision" --arg source "$source" \
  --arg created "$created" --arg licenses "$licenses" --arg protocol "$protocol" \
  --arg selkie_min_version "${DROIDC_SELKIE_MIN_VERSION:-}" \
  '{"org.opencontainers.image.version":$version,"org.opencontainers.image.revision":$revision,
    "org.opencontainers.image.source":$source,"org.opencontainers.image.created":$created,
    "org.opencontainers.image.licenses":$licenses,"io.github.droidc.host-link.protocol":$protocol}
    + (if $selkie_min_version == "" then {} else {"io.github.droidc.selkie.min-version":$selkie_min_version} end)' \
  > "$tmp/annotations.json"

blob_descriptor() {
  local file=$1 media_type=$2 title=${3:-} digest size
  digest=$(sha256sum "$file" | cut -d ' ' -f 1)
  size=$(wc -c < "$file")
  cp "$file" "$out/blobs/sha256/$digest"
  jq -n --arg mediaType "$media_type" --arg digest "sha256:$digest" \
    --argjson size "$size" --arg title "$title" \
    '{mediaType:$mediaType,digest:$digest,size:$size}
     + (if $title == "" then {} else {annotations:{"org.opencontainers.image.title":$title}} end)'
}

printf '{}' > "$tmp/config"
blob_descriptor "$tmp/config" application/vnd.oci.empty.v1+json > "$tmp/config.json"
: > "$tmp/manifests.jsonl"
for arch in aarch64 x86_64 armv7; do
  variant=
  case "$arch" in
    aarch64) platform=arm64 ;;
    x86_64) platform=amd64 ;;
    # 32-bit ARM with hard float, as Docker and Debian's armhf name it.
    armv7) platform=arm variant=v7 ;;
  esac
  : > "$tmp/layers.jsonl"
  blob_descriptor "$dist/droidc-$arch-linux-android" application/octet-stream libdroidc.so >> "$tmp/layers.jsonl"
  blob_descriptor "$dist/droidc-$arch-linux-musl" application/octet-stream libdroidc-guest.so >> "$tmp/layers.jsonl"
  for shim in cgshim ifshim usbshim procshim bufshim xrshim; do
    blob_descriptor "$dist/$shim-$arch.so" application/octet-stream "lib$shim.so" >> "$tmp/layers.jsonl"
  done
  if [ "$arch" != armv7 ]; then
    {
      blob_descriptor "$dist/droidc-launch-$arch" application/octet-stream libdroidc-launch.so
      blob_descriptor "$dist/guesthook-$arch.so" application/octet-stream libguesthook.so
      # No library, but an APK takes only files named like one.
      blob_descriptor "$dist/portal-$arch.tar.zst" application/octet-stream libportal.so
    } >> "$tmp/layers.jsonl"
  fi
  jq -n --slurpfile config "$tmp/config.json" --slurpfile layers "$tmp/layers.jsonl" \
    --slurpfile annotations "$tmp/annotations.json" \
    '{schemaVersion:2,mediaType:"application/vnd.oci.image.manifest.v1+json",
      artifactType:"application/vnd.droidc.engine.v1",config:$config[0],layers:$layers,
      annotations:$annotations[0]}' > "$tmp/manifest.json"
  blob_descriptor "$tmp/manifest.json" application/vnd.oci.image.manifest.v1+json \
    | jq -c --arg arch "$platform" --arg variant "$variant" \
      '. + {platform:({os:"android",architecture:$arch} + (if $variant == "" then {} else {variant:$variant} end))}' \
      >> "$tmp/manifests.jsonl"
done

jq -n --slurpfile manifests "$tmp/manifests.jsonl" --slurpfile annotations "$tmp/annotations.json" \
  '{schemaVersion:2,mediaType:"application/vnd.oci.image.index.v1+json",
    manifests:$manifests,annotations:$annotations[0]}' > "$out/index.json"
printf '{"imageLayoutVersion":"1.0.0"}\n' > "$out/oci-layout"
