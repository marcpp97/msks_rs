#!/bin/bash
# Build the guest agent (msks-guestd) as a static binary for the images.
#
#   scripts/build-guestd.sh            # -> .cache/guestd/msks-guestd
#
# Default: inside Docker (image rust:alpine, musl is its native target), so the
# host needs neither rustup nor the musl target and nothing is installed on it.
# The container runs as your uid; cargo's registry and the build output live in
# .cache/guestd-build/ (kept between runs, safe to delete).
#   GUESTD_BUILD=local  build with the host's cargo instead (needs the target:
#                       rustup target add x86_64-unknown-linux-musl)
#   GUESTD_IMAGE=...    another builder image (default rust:alpine)
# build-image.sh and publish-images.sh fail without the output file.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
out=.cache/guestd/msks-guestd
mkdir -p .cache/guestd

if [ "${GUESTD_BUILD:-docker}" = local ]; then
  target=${GUESTD_TARGET:-x86_64-unknown-linux-musl}
  if ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
    echo "the Rust target $target is missing: rustup target add $target" >&2
    exit 1
  fi
  CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} CARGO_INCREMENTAL=0 \
    cargo build --release -p msks-guestd --target "$target"
  install -m 755 "target/$target/release/msks-guestd" "$out"
else
  command -v docker >/dev/null || { echo "docker not found (or GUESTD_BUILD=local)" >&2; exit 1; }
  work=.cache/guestd-build
  mkdir -p "$work/cargo" "$work/target"
  # Sources are mounted read-only; only the cache directory is writable.
  docker run --rm --user "$(id -u):$(id -g)" \
    -e CARGO_HOME=/work/cargo -e CARGO_TARGET_DIR=/work/target \
    -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-1}" -e CARGO_INCREMENTAL=0 \
    -v "$repo":/src:ro -v "$repo/$work":/work -w /src \
    "${GUESTD_IMAGE:-rust:alpine}" \
    sh -c 'RUSTUP_TOOLCHAIN=$(rustup toolchain list | cut -d" " -f1 | head -n1) cargo build --release --locked -p msks-guestd'
  install -m 755 "$work/target/release/msks-guestd" "$out"
fi

file_out=$(file "$out" 2>/dev/null || true)
case $file_out in *"statically linked"*|*"static-pie"*|"") ;; *) echo "warning: not a static binary: $file_out" >&2 ;; esac
ls -l "$out"
