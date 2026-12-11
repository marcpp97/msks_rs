#!/bin/sh
# Runs inside the chroot after the packages are installed.
set -eu
npm install -g @anthropic-ai/claude-code
# Anthropic's Alpine notes: libgcc, libstdc++ and the system ripgrep, not the bundled one.
echo 'export USE_BUILTIN_RIPGREP=0' > /etc/profile.d/claude.sh
# Fail the build, with the whole output, if the CLI does not even print a version.
out=$(USE_BUILTIN_RIPGREP=0 claude --version 2>&1) && rc=0 || rc=$?
echo "claude --version (exit $rc):"; echo "$out"
echo "$out" | grep -Eq '[0-9]+\.[0-9]+\.[0-9]+' && [ "$rc" = 0 ] || { echo "claude does not run in this image" >&2; exit 1; }
# Docker daemon: start it from the image's init, off by default to save RAM.
# `rc-service docker start` is not available (no OpenRC); run `dockerd &` when needed.
mkdir -p /etc/docker
echo '{"storage-driver":"overlay2"}' > /etc/docker/daemon.json
for m in overlay br_netfilter veth; do echo "$m" >> /etc/msks/modules; done
