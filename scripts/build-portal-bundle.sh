#!/usr/bin/env bash
# The portal frontend for images without one (bundles/portal), for this machine's architecture. Needs docker.
set -euo pipefail

[[ $# -eq 1 ]] || { echo "Usage: $0 <out.tar.zst>" >&2; exit 2; }
out=$(realpath "$1")
root=$(cd "$(dirname "$0")/.." && pwd)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

# PORTAL_BUILD_ARGS: more for docker, as behind a proxy.
read -ra more <<<"${PORTAL_BUILD_ARGS:-}"
docker build --provenance=false "${more[@]}" --output "type=local,dest=$dir/bundle" \
  -f "$root/bundles/portal/Containerfile" "$root/bundles/portal"
chmod -R u+rwX,go+rX,go-w "$dir/bundle"
# The same files give the same archive.
tar -C "$dir/bundle" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 \
  --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime -cf - . | zstd -q -19 -f -o "$out"
echo "$(cat "$dir/bundle/VERSION"): $(du -cb "$dir/bundle/bin" "$dir/bundle/lib" | awk 'END { printf "%.1f MB", $1 / 1e6 }'), $(wc -c <"$out") bytes packed"
