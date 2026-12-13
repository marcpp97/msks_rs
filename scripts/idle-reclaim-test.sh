#!/usr/bin/env bash
# Host-side test of images/common/etc/msks/idle-reclaim against a fake /proc
# (MSKS_RECLAIM_ROOT). No root, no VM: ~15 s.   scripts/idle-reclaim-test.sh
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
S=$here/images/common/etc/msks/idle-reclaim
W=$(mktemp -d); trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$W"' EXIT
mkdir -p "$W/proc/sys/vm" "$W/etc/msks"
run() { # run <idle-per-tick> <busy-per-tick> <cached-kB> [cmdline] -> prints drop_caches content
  : >"$W/proc/sys/vm/drop_caches"
  printf '%s\n' "${4:-console=ttyS0 root=/dev/vda rw}" >"$W/proc/cmdline"
  printf 'Cached:  %s kB\n' "$3" >"$W/proc/meminfo"
  ( u=0; i=0; while :; do u=$((u + $2)); i=$((i + $1)); printf 'cpu  %s 0 0 %s 0 0 0 0 0 0\n' "$u" "$i" >"$W/proc/stat"; sleep 0.2; done ) &
  tick=$!
  sleep 0.3
  MSKS_RECLAIM_ROOT=$W MSKS_RECLAIM_INTERVAL=1 timeout 3.5 sh "$S" || true
  kill $tick 2>/dev/null || true; wait $tick 2>/dev/null || true
  cat "$W/proc/sys/vm/drop_caches"
}
[ "$(run 100 0 65536)" = 1 ] || { echo "FAIL: idle guest with 64 MiB cache did not drop"; exit 1; }
echo "ok: idle guest drops the page cache"
[ -z "$(run 80 20 65536)" ] || { echo "FAIL: dropped while 20% busy"; exit 1; }
echo "ok: busy guest (20% CPU) is left alone"
[ -z "$(run 100 0 1024)" ] || { echo "FAIL: dropped a small cache"; exit 1; }
echo "ok: small cache is left alone"
[ -z "$(run 100 0 65536 'root=/dev/vda rw msks.dropcaches=0')" ] || { echo "FAIL: dropped despite msks.dropcaches=0"; exit 1; }
echo "ok: msks.dropcaches=0 disables it"
touch "$W/etc/msks/no-idle-reclaim"
[ -z "$(run 100 0 65536)" ] || { echo "FAIL: dropped despite /etc/msks/no-idle-reclaim"; exit 1; }
echo "ok: /etc/msks/no-idle-reclaim disables it"
rm -f "$W/etc/msks/no-idle-reclaim"
# Compaction: once, on the first idle interval after a busy one (small cache: no drop).
: >"$W/proc/sys/vm/compact_memory"; : >"$W/proc/sys/vm/drop_caches"
printf 'root=/dev/vda rw\n' >"$W/proc/cmdline"; printf 'Cached:  1024 kB\n' >"$W/proc/meminfo"
( u=0; i=0; n=0; while :; do n=$((n+1)); if [ $n -le 8 ]; then u=$((u+100)); else i=$((i+100)); fi; printf 'cpu  %s 0 0 %s 0 0 0 0 0 0\n' "$u" "$i" >"$W/proc/stat"; sleep 0.2; done ) &
tick=$!; sleep 0.3
MSKS_RECLAIM_ROOT=$W MSKS_RECLAIM_INTERVAL=1 timeout 5.5 sh "$S" || true
kill $tick 2>/dev/null || true; wait $tick 2>/dev/null || true
[ "$(cat "$W/proc/sys/vm/compact_memory")" = 1 ] || { echo "FAIL: no compaction after a busy period"; exit 1; }
echo "ok: free memory is compacted once after a busy period"
echo PASS
