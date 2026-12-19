#!/bin/sh
# Runs inside the chroot after the packages are installed.
set -eu
# The package ships a native binary (bin/claude.exe); Node is only needed to
# install it, so add it for this step and remove it before the check below.
apk add --no-cache --virtual .node nodejs npm
npm install -g @anthropic-ai/claude-code
apk del .node
rm -rf /root/.npm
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
# The agent `msks agent` opens by default in this image.
echo claude > /etc/msks/agent
# Its definition (see docs/images.md): how msks starts, resumes and prepares it.
mkdir -p /etc/msks/agents.d
cat > /etc/msks/agents.d/claude <<'DEF'
command=claude
auto=--dangerously-skip-permissions
resume=--continue
skills=.claude/skills
mcp=claude
seed=claude
DEF
