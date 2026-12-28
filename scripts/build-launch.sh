#!/usr/bin/env bash
# Builds the direct launcher for one architecture and prints the path of the binary.
#
#   scripts/build-launch.sh [x86_64|aarch64]
#
# The launcher is freestanding and linked at a fixed address well away from where the kernel puts
# anything else. Its seccomp filter lets system calls through by that address (crates/droidc-launch/
# src/filter.rs), and the address has to be the same in every process of a guest's tree. Segments are
# aligned to 64 KB so the same binary loads on 4 KB and 16 KB kernels.
set -euo pipefail

arch="${1:-$(uname -m)}"
case "$arch" in
  x86_64 | aarch64) ;;
  arm64) arch=aarch64 ;;
  *) echo "build-launch: no launcher for $arch" >&2; exit 1 ;;
esac
target="$arch-unknown-none"
cd "$(dirname "$0")/.."

# A target directory of its own: these flags must not reach the rest of the workspace's cache.
dir="${CARGO_TARGET_DIR:-target}/launch"
# Nor may a caller's flags or compiler wrapper (a coverage run's) reach this build.
unset CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER
RUSTFLAGS="-C relocation-model=pic -C link-arg=--image-base=0x1000000000 -C link-arg=-zmax-page-size=65536 -C link-arg=--no-pie -C panic=abort" \
  cargo build --quiet --release -p droidc-launch --bin droidc-launch --target "$target" --target-dir "$dir" >&2
case "$dir" in
  /*) ;;
  *) dir="$PWD/$dir" ;;
esac
echo "$dir/$target/release/droidc-launch"
