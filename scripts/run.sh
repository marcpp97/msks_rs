#!/bin/bash
# Runs bench.sh in a container with KVM. Repo mounts are read-only.
exec docker run --rm --name msksbench --memory 6g \
  --device /dev/kvm --device /dev/net/tun \
  --cap-add NET_ADMIN --cap-add NET_RAW --sysctl net.ipv4.ip_forward=1 \
  -e IMPLS="${IMPLS:-rust python rust python}" -e EGRESS="${EGRESS:-true}" \
  -v /tmp/msksbench/src:/src:ro \
  -v /home/marc/proyectos/msks-rs/reference/msks-python:/ref:ro \
  -v /tmp/msksbench/images2:/images:ro \
  -v /tmp/msksbench/cache:/cache \
  -v /tmp/msksbench/bench.sh:/bench.sh:ro \
  rust:1-bookworm bash /bench.sh
