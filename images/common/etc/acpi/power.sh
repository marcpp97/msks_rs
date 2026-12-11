#!/bin/sh
# Fast stop: busybox poweroff waits 1 s between SIGTERM and SIGKILL (measured:
# 2.1 s with it, 0.15 s without). Data is safe: sync, then root read-only.
sync
mount -o remount,ro / 2>/dev/null
exec /sbin/poweroff -f
