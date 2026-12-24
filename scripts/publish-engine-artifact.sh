#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <oci-layout> <repository> <staging-tag> [tag ...]" >&2
  exit 1
fi

layout=$1
repository=$2
staging=$3
shift 3

# An OCI layout's index.json is the artifact index, not a tagged root descriptor.
digest=$(sha256sum "$layout/index.json" | cut -d ' ' -f 1)
size=$(wc -c < "$layout/index.json")
cp "$layout/index.json" "$layout/blobs/sha256/$digest"
jq -n --arg digest "sha256:$digest" --argjson size "$size" \
  '{schemaVersion:2,manifests:[{mediaType:"application/vnd.oci.image.index.v1+json",
    digest:$digest,size:$size,annotations:{"org.opencontainers.image.ref.name":"engine"}}]}' \
  > "$layout/index.json"

# The registry sometimes answers "not found" for a blob it was just given. Copying again is safe: what
# arrived is skipped, and no alias points at the staging tag yet.
for wait in 5 15 45 stop; do
  oras cp --from-oci-layout "$layout:engine" "$repository:$staging" && break
  [ "$wait" != stop ] || exit 1
  sleep "${ENGINE_RETRY_WAIT:-$wait}"
done
cosign sign --yes --registry-referrers-mode legacy "$repository@sha256:$digest"
cosign verify --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  --certificate-identity 'https://github.com/droidc-dev/droidc/.github/workflows/release.yml@refs/heads/main' \
  "$repository@sha256:$digest" > /dev/null
for tag in "$@"; do
  oras tag "$repository@sha256:$digest" "$tag"
done
echo "Published $repository@sha256:$digest"
