#!/usr/bin/env bash
# Host-side test of images/common/etc/msks/zram-swap against a fake /sys and /proc
# (MSKS_ZRAM_ROOT). No root, no VM.   scripts/zram-swap-test.sh
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
S=$here/images/common/etc/msks/zram-swap
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
mkdir -p "$W/proc" "$W/sys/block/zram0"
printf 'MemTotal:  262144 kB\n' >"$W/proc/meminfo"
reset() { rm -f "$W/sys/block/zram0/"*; printf '%s\n' "$1" >"$W/proc/cmdline"; }
reset "console=ttyS0 root=/dev/vda rw"
MSKS_ZRAM_ROOT=$W sh "$S"
[ "$(cat "$W/sys/block/zram0/disksize")" = 131072K ] || { echo "FAIL: disksize is not half of RAM"; exit 1; }
echo "ok: zram sized at half of RAM"
reset "root=/dev/vda rw msks.zram=0"
MSKS_ZRAM_ROOT=$W sh "$S"
[ ! -e "$W/sys/block/zram0/disksize" ] || { echo "FAIL: configured despite msks.zram=0"; exit 1; }
echo "ok: msks.zram=0 disables it"
rm -rf "$W/sys/block/zram0"
MSKS_ZRAM_ROOT=$W sh "$S" && echo "ok: no zram device: does nothing, exit 0"
