#!/bin/bash
# Runs the real tests that print PERF lines and compares them with the F6 targets.
# Needs KVM, Docker and the images (scripts/build-image.sh dev). Not run by the author.
#
#   scripts/perf-targets.sh [dev|base]       # default dev
#   PERF_SKIP_VM=1 ...                       # only the image test (skip real-vm-test.sh)
#
# Writes the raw output to .cache/perf/<stamp>/ and prints one verdict per target.
# A target with no measurement is reported as MISSING, never as ok.
set -uo pipefail
recipe=${1:-dev}
repo=$(cd "$(dirname "$0")/.." && pwd)
out=$repo/.cache/perf/$(date +%Y%m%d-%H%M%S); mkdir -p "$out"
"$repo/scripts/real-image-test.sh" "$recipe" >"$out/image.log" 2>&1; echo "image test rc=$?"
[ "${PERF_SKIP_VM:-0}" = 1 ] || { "$repo/scripts/real-vm-test.sh" >"$out/vm.log" 2>&1; echo "vm test rc=$?"; }
cat "$out"/*.log >"$out/all.log"
# name  comparison  limit  (what)
bad=0
check() {
  local name=$1 op=$2 lim=$3 what=$4 v
  v=$(awk -v k="$name" '/^PERF /{for(i=2;i<=NF;i++){split($i,a,"="); if(a[1]==k) r=a[2]}} END{print r}' "$out/all.log")
  if [ -z "$v" ]; then echo "MISSING  $what ($name)"; bad=1; return; fi
  if awk -v v="$v" -v l="$lim" "BEGIN{exit !(v $op l)}"; then echo "ok       $what: $v (target $op $lim)"
  else echo "MISS     $what: $v (target $op $lim)"; bad=1; fi
}
check start-call-s           "<=" 0.75 "boot (start call)"
check image-agent-ready-s    "<=" 1.30 "agent ready, image $recipe"
check resume-call-s          "<=" 0.20 "resume call"
check resume-agent-ready-s   "<=" 0.40 "agent answering after resume"
check rss-cloud-hypervisor-MiB "<=" 120 "cloud-hypervisor RSS"
check image-rss-cloud-hypervisor-MiB "<=" 120 "cloud-hypervisor RSS, dev image idle after boot"
# After docker + a compile the VMM keeps what the guest touched (195 MiB seen on b3c8cb7): shown, not judged, until explained.
grep -hE "PERF (image-rss-cloud-hypervisor.*settled|guest-free)" "$out/all.log"
# Daemon RSS is printed by real-vm-test as a free-form line; show it, do not judge it.
grep -h "msksd" "$out/all.log" | grep -i "rss\|MiB" | head -n3
echo "raw output: $out"
exit $bad
