#!/bin/bash
# Spike: does cloud-hypervisor snapshot/restore give a fast resume? Needs KVM and
# a standalone cloud-hypervisor. NOT RUN YET (written without KVM); see
# docs/snapshot-design.md for what it decides.
#
#   CH=/usr/local/bin/cloud-hypervisor KERNEL=vmlinux [INITRD=initrd] \
#   DISK=/path/rootfs.raw  scripts/snapshot-spike.sh
#
# DISK must be a raw/ext4 image (a copy: the script writes to it). The guest
# runs a shell loop that prints `tick <uptime>` on the serial console once a
# second (init=... on the cmdline), so "alive after restore" = ticks resume and
# the uptime continues from the snapshot instead of restarting.
# Output: PERF cold-boot-s, snapshot-s, restore-to-running-s, restore-to-tick-s,
# snapshot-dir-mib; PASS/FAIL.
set -euo pipefail
CH=${CH:-cloud-hypervisor}; : "${KERNEL:?}" "${DISK:?}"
MEM=${MEM_MIB:-256}
W=$(mktemp -d); trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$W"' EXIT
now() { date +%s.%N; }
api() { curl -sS --unix-socket "$W/ch.sock" -X "${1}" "http://localhost/api/v1/${2}" ${3:+-H 'Content-Type: application/json' -d "$3"}; }
wait_for() { # file pattern timeout
  local t0; t0=$(now)
  until grep -q "$2" "$1" 2>/dev/null; do
    [ "$(echo "$(now) $t0" | awk '{print (($1-$2)>'"$3"')}')" = 1 ] && return 1
    sleep 0.05
  done
}
# The rootfs must carry /tick.sh (quoting an init command on the cmdline made sh exit 2 = panic):
#   #!/bin/sh
#   mount -t proc proc /proc; while :; do echo tick $(cut -d" " -f1 /proc/uptime); sleep 1; done
CMD="console=ttyS0 root=/dev/vda rw init=/tick.sh"
KARGS=(--kernel "$KERNEL" --disk path="$DISK",image_type=raw --cpus boot=1 --memory size=${MEM}M --cmdline "$CMD" --serial file="$W/serial1" --console off)
[ -n "${INITRD:-}" ] && KARGS+=(--initramfs "$INITRD")

T0=$(now)
"$CH" --api-socket "$W/ch.sock" "${KARGS[@]}" 2>"$W/ch1.err" & CHPID=$!
wait_for "$W/serial1" "^tick [0-9]" 60 || { echo "FAIL: no tick after cold boot"; tail -n 20 "$W/ch1.err" "$W/serial1"; exit 1; }
echo "PERF cold-boot-s=$(echo "$(now) $T0" | awk '{printf "%.2f",$1-$2}')"
UP1=$(grep "^tick [0-9]" "$W/serial1" | tail -n1 | awk '{print $2}')

T1=$(now)
api PUT vm.pause >/dev/null
mkdir "$W/snap"
api PUT vm.snapshot "{\"destination_url\":\"file://$W/snap\"}" >/dev/null
echo "PERF snapshot-s=$(echo "$(now) $T1" | awk '{printf "%.2f",$1-$2}')"
echo "PERF snapshot-dir-mib=$(du -sm "$W/snap" | cut -f1)"
kill "$CHPID"; wait "$CHPID" 2>/dev/null || true
rm -f "$W/ch.sock"

# Restore into a fresh process. The disk must be byte-identical to the one at
# snapshot time: we did not touch it between the two.
# The serial file comes from the snapshot config: new ticks append to serial1.
N1=$(grep -c "^tick [0-9]" "$W/serial1")
T2=$(now)
"$CH" --api-socket "$W/ch.sock" --restore source_url=file://"$W/snap" 2>"$W/ch2.err" & CHPID=$!
until api GET vm.info 2>/dev/null | grep -q '"state":"\(Paused\|Running\)"'; do
  sleep 0.02; kill -0 "$CHPID" 2>/dev/null || { echo "FAIL: restore died"; tail -n 20 "$W/ch2.err"; exit 1; }
done
api PUT vm.resume >/dev/null || true
echo "PERF restore-to-running-s=$(echo "$(now) $T2" | awk '{printf "%.2f",$1-$2}')"
until [ "$(grep -c "^tick [0-9]" "$W/serial1")" -gt "$N1" ]; do sleep 0.05; kill -0 "$CHPID" 2>/dev/null || break; done; [ "$(grep -c "^tick [0-9]" "$W/serial1")" -gt "$N1" ] || { echo "FAIL: no tick after restore (serial is not restored: check the console)"; tail -n 20 "$W/ch2.err"; exit 1; }
echo "PERF restore-to-tick-s=$(echo "$(now) $T2" | awk '{printf "%.2f",$1-$2}')"
UP2=$(grep "^tick [0-9]" "$W/serial1" | sed -n "$((N1+1))p" | awk '{print $2}')
if awk -v a="$UP1" -v b="$UP2" 'BEGIN{exit !(b>=a)}'; then echo "PASS: uptime continued ($UP1 -> $UP2)"; else echo "FAIL: uptime restarted ($UP1 -> $UP2)"; exit 1; fi
