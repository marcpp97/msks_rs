#!/bin/sh
# Runs inside the chroot after the packages are installed.
set -eu
npm install -g @anthropic-ai/claude-code
# Docker daemon: start it from the image's init, off by default to save RAM.
# `rc-service docker start` is not available (no OpenRC); run `dockerd &` when needed.
mkdir -p /etc/docker
echo '{"storage-driver":"overlay2"}' > /etc/docker/daemon.json
for m in overlay br_netfilter veth; do echo "$m" >> /etc/msks/modules; done
