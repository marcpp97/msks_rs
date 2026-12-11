#!/bin/bash
# Runs scripts/bench.sh in a container with KVM. The repo and the Python
# reference are mounted read-only; the image archive is mounted read-only too.
#
#   IMAGE=/path/to/workspace-debian-<v>.tar.zst scripts/run.sh
#
# Optional: IMPLS ("rust python" x3 by default), CPUS, MEM, EGRESS,
# CACHE_DIR (cargo/uv/cloud-hypervisor cache; default /tmp/msksbench/cache).
# Needs Docker, /dev/kvm and roughly 15 GiB of free disk for the Debian image
# (state dirs are removed after each pass).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
: "${IMAGE:?set IMAGE to the image archive (scripts/build-python-image.sh output)}"
[ -f "$IMAGE" ] || { echo "no such file: $IMAGE" >&2; exit 1; }
[ -d "$here/reference/msks-python" ] || { echo "missing $here/reference/msks-python (git clone https://github.com/mcdonc/msks)" >&2; exit 1; }
cache=${CACHE_DIR:-/tmp/msksbench/cache}; mkdir -p "$cache"
exec docker run --rm --name msksbench --memory "${CONTAINER_MEM:-6g}" \
  --device /dev/kvm --device /dev/net/tun \
  --cap-add NET_ADMIN --cap-add NET_RAW --sysctl net.ipv4.ip_forward=1 \
  -e DIAG="${DIAG:-}" -e IMPLS="${IMPLS:-rust python rust python rust python}" -e EGRESS="${EGRESS:-true}" \
  -e CPUS="${CPUS:-2}" -e MEM="${MEM:-1024}" -e IMAGE_FILE="$(basename "$IMAGE")" \
  -v "$here:/src:ro" \
  -v "$here/reference/msks-python:/ref:ro" \
  -v "$(dirname "$(realpath "$IMAGE")"):/images:ro" \
  -v "$cache:/cache" \
  -v "$here/scripts/bench.sh:/bench.sh:ro" \
  rust:1-bookworm bash /bench.sh
