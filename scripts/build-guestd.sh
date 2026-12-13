#!/bin/bash
# Build the guest agent (msks-guestd) as a static binary for the images.
#
#   scripts/build-guestd.sh            # -> .cache/guestd/msks-guestd
#
# Needs the musl target once: `rustup target add x86_64-unknown-linux-musl`.
# build-image.sh and publish-images.sh fail without this file.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
target=${GUESTD_TARGET:-x86_64-unknown-linux-musl}
cd "$repo"
if ! rustup target list --installed 2>/dev/null | grep -qx "$target"; then
  echo "the Rust target $target is missing: rustup target add $target" >&2
  exit 1
fi
CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} CARGO_INCREMENTAL=0 \
  cargo build --release -p msks-guestd --target "$target"
mkdir -p .cache/guestd
install -m 755 "target/$target/release/msks-guestd" .cache/guestd/msks-guestd
file_out=$(file .cache/guestd/msks-guestd 2>/dev/null || true)
case $file_out in *"statically linked"*|*"static-pie"*) ;; *) echo "warning: not a static binary: $file_out" >&2 ;; esac
ls -l .cache/guestd/msks-guestd
