#!/bin/bash
# Boot an image built by scripts/build-image.sh and measure it. Needs KVM.
#
#   scripts/build-image.sh base
#   scripts/real-image-test.sh base          # or: dev
#   IMAGE_ARCHIVE=/path/any-image.tar.zst scripts/real-image-test.sh archive
#                                            # any image archive: the boot pass of `msks image check`
#
# Imports .cache/images/workspace-<name>-<version>.tar[.zst] into a throwaway
# msksd, creates a workspace from it, waits for the guest agent (`msks shell`, no sshd), then reports:
#   PERF image-agent-ready-s, rss, guest memory (free), tools present, stop time.
# Env: MSKSD_BALLOON (default true), IMAGE_TOOLS ("cmd cmd ..." to check in the guest).
set -euo pipefail

CH_VERSION=v54.0
CH_URL=https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/$CH_VERSION/cloud-hypervisor-static
CH_SHA256=4f4f98a3d661a40f3e5272627cc895a1b2e525f2f6bedf5f895f9cd21ba5c65b
RUST_IMAGE=${RUST_IMAGE:-rust:1-bookworm}

if [ "${1:-}" != "--inner" ]; then
  recipe=${1:?usage: scripts/real-image-test.sh <recipe: base|dev|archive>}
  repo=$(cd "$(dirname "$0")/.." && pwd)
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  imgs=${IMAGE_OUT:-$repo/.cache/images}
  archive_name=
  if [ "$recipe" = archive ]; then
    [ -f "${IMAGE_ARCHIVE:-}" ] || { echo "FAIL: IMAGE_ARCHIVE must name an image archive file" >&2; exit 2; }
    imgs=$(cd "$(dirname "$IMAGE_ARCHIVE")" && pwd); archive_name=$(basename "$IMAGE_ARCHIVE")
  fi
  [ -c /dev/kvm ] || { echo "FAIL: /dev/kvm not found on this host" >&2; exit 2; }
  [ -c /dev/net/tun ] || { echo "FAIL: /dev/net/tun not found on this host" >&2; exit 2; }
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  [ "$recipe" = archive ] || ls "$imgs"/workspace-*.tar* >/dev/null 2>&1 || { echo "FAIL: no image in $imgs; run scripts/build-image.sh $recipe first" >&2; exit 2; }
  mkdir -p "$cache"
  exec docker run --rm --memory 4g -e CARGO_BUILD_JOBS=2 \
    -e MSKSD_BALLOON="${MSKSD_BALLOON:-true}" -e IMAGE_TOOLS="${IMAGE_TOOLS:-}" -e IMAGE_MEM_MIB="${IMAGE_MEM_MIB:-256}" -e IMAGE_ARCHIVE_NAME="$archive_name" \
    --device /dev/kvm --device /dev/net/tun \
    --cap-add NET_ADMIN --cap-add NET_RAW --sysctl net.ipv4.ip_forward=1 \
    -v "$repo":/src:ro -v "$cache":/cache -v "$imgs":/images:ro \
    -e RUSTUP_TOOLCHAIN=stable \
    "$RUST_IMAGE" bash /src/scripts/real-image-test.sh --inner "$recipe"
fi

recipe=$2
if [ "$recipe" = archive ]; then NAME=; VERSION=; else . "/src/images/$recipe/meta"; fi
export DEBIAN_FRONTEND=noninteractive
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target
step() { printf '\n== %s\n' "$*"; }
WORK=$(mktemp -d); STATE=$WORK/state; SOCK=$WORK/msksd.sock; DAEMON_PID=
dump() {
  echo "---- msksd log" >&2; tail -n 40 "$WORK/msksd.log" >&2 || true
  echo "---- guest console" >&2; tail -n 80 "$WORK/console.log" >&2 || true
  for f in "$STATE"/vms/*/vmm.log; do [ -f "$f" ] && { echo "---- $f" >&2; tail -n 30 "$f" >&2; }; done
}
fail() { echo "FAIL: $*" >&2; dump; exit 1; }
cleanup() { [ -n "$DAEMON_PID" ] && kill "$DAEMON_PID" 2>/dev/null || true; pkill -f cloud-hypervisor 2>/dev/null || true; pkill -f 'tail -f .*/console-in' 2>/dev/null || true; }
trap cleanup EXIT
now() { date +%s.%N; }
elapsed() { echo "$1 $2" | awk '{printf "%.2f", $1-$2}'; }
rss_mib() { echo $(( $(awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0) / 1024 )); }

step "tools and downloads"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends socat qemu-utils e2fsprogs iproute2 nftables curl ca-certificates openssh-client rsync zstd procps >/dev/null
mkdir -p /cache/dl
if ! { [ -f /cache/dl/cloud-hypervisor ] && echo "$CH_SHA256  /cache/dl/cloud-hypervisor" | sha256sum -c --status; }; then
  curl -fsSL --retry 3 -o /cache/dl/cloud-hypervisor "$CH_URL"
  echo "$CH_SHA256  /cache/dl/cloud-hypervisor" | sha256sum -c --status || { echo "FAIL: checksum" >&2; exit 1; }
fi
install -m 0755 /cache/dl/cloud-hypervisor /usr/local/bin/cloud-hypervisor

step "build msksd and msks"
cp -r /src/Cargo.toml /src/Cargo.lock /src/crates /src/rust-toolchain.toml "$WORK"/ 2>/dev/null
( cd "$WORK" && cargo build -q -p msksd -p msks )
BIN=$CARGO_TARGET_DIR/debug

# virtiofsd >= 1.13 from trixie (Debian 12 ships 1.5), as real-vm-test.sh does;
# after the build because it upgrades libc6. Needed by the share step.
export PATH="$PATH:/usr/libexec"
VFS_OK=0
if ! virtiofsd --version 2>/dev/null | grep -Eq 'virtiofsd (1\.(1[3-9]|[2-9][0-9])|[2-9])\.'; then
  echo 'deb http://deb.debian.org/debian trixie main' >/etc/apt/sources.list.d/trixie.list
  printf 'Package: *\nPin: release n=trixie\nPin-Priority: 100\n' >/etc/apt/preferences.d/trixie
  apt-get update -qq >/dev/null 2>&1 && apt-get install -y -qq --no-install-recommends -t trixie virtiofsd >"$WORK/vfs-apt.log" 2>&1 \
    || { echo "could not install virtiofsd from trixie:"; tail -n 5 "$WORK/vfs-apt.log" 2>/dev/null; }
fi
if virtiofsd --version 2>/dev/null | grep -Eq 'virtiofsd (1\.(1[3-9]|[2-9][0-9])|[2-9])\.'; then
  VFS_OK=1; echo "virtiofsd: $(virtiofsd --version 2>&1 | head -n1) sha256=$(sha256sum "$(command -v virtiofsd)" | cut -d' ' -f1)"
fi

step "start msksd and import the image"
MSKSD_STATE_DIR=$STATE MSKSD_SOCKET=$SOCK MSKSD_HOST= \
MSKSD_CLOUD_HYPERVISOR=/usr/local/bin/cloud-hypervisor \
MSKSD_BALLOON=${MSKSD_BALLOON:-true} MSKSD_SHUTDOWN_TIMEOUT_S=60 \
MSKSD_VIRTIOFSD=$(command -v virtiofsd || echo /usr/libexec/virtiofsd) MSKSD_VIRTIOFSD_SANDBOX=chroot \
MSKSD_EGRESS_DEFAULT=open MSKSD_EGRESS_ENABLED=true MSKSD_EGRESS_UPLINK=eth0 \
  "$BIN/msksd" serve >"$WORK/msksd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do [ -S "$SOCK" ] && break; sleep 0.1; done
[ -S "$SOCK" ] || fail "msksd did not open its socket"
export MSKSC_URL=unix://$SOCK
msks() { "$BIN/msks" --json "$@"; }  # scripts read the answers as JSON
if [ "$recipe" = archive ]; then ARCHIVE=/images/$IMAGE_ARCHIVE_NAME; else ARCHIVE=$(ls /images/workspace-"$NAME"-"$VERSION".tar* | head -n1); fi
TI=$(now); msks image import "$ARCHIVE" >"$WORK/import.json" || fail "image import"
if [ "$recipe" = archive ]; then
  NAME=$(grep -o '"name": *"[^"]*"' "$WORK/import.json" | head -n1 | sed 's/.*: *"//; s/"$//')
  VERSION=$(grep -o '"version": *"[^"]*"' "$WORK/import.json" | head -n1 | sed 's/.*: *"//; s/"$//')
  [ -n "$NAME" ] && [ -n "$VERSION" ] || fail "the import named no image: $(cat "$WORK/import.json")"
  echo "image under test: $NAME:$VERSION"
fi
echo "PERF image-import-s=$(elapsed "$(now)" "$TI") archive-MiB=$(( $(stat -c %s "$ARCHIVE") / 1048576 ))"

step "create and boot from the image"
ssh-keygen -q -t ed25519 -N '' -f "$WORK/id"
export MSKSC_IDENTITY_FILE=$WORK/id HOME=$WORK/home; mkdir -p "$HOME"
out=$(msks create imgtest --image "$NAME:$VERSION" --ssh-key "$(cat "$WORK/id.pub")" --cpus 1 --mem-mib "${IMAGE_MEM_MIB:-256}")
VMID=$(echo "$out" | grep -o '"id": "[0-9a-f]*"' | head -n1 | grep -o '[0-9a-f]\{10\}')
[ -n "$VMID" ] || fail "create gave no id: $out"
: >"$WORK/console-in"
( for _ in $(seq 1 300); do s="$STATE/vms/$VMID/con.sock"; [ -S "$s" ] && break; sleep 0.1; done
  tail -f "$WORK/console-in" | exec socat - "UNIX-CONNECT:$s" ) >"$WORK/console.log" 2>&1 &
T0=$(now)
msks start imgtest | grep -q running || fail "start"
T1=$(now)
OK=0
for _ in $(seq 1 600); do
  if timeout 5 "$BIN/msks" shell imgtest -- true >/dev/null 2>"$WORK/ssh.err"; then OK=1; break; fi
  sleep 0.2
done
T2=$(now)
if [ "$OK" != 1 ]; then
  gip=$(sed 's/\x1b\[[0-9;]*m//g' "$WORK/msksd.log" | grep -o 'guest="*[0-9.]*' | head -n1 | tr -d 'guest="')
  ip addr show 2>&1 | grep -E "^[0-9]+: msks|inet 172" >&2 || true
  ip neigh show 2>&1 | head -n 5 >&2 || true
  echo "---- last 'msks shell' stderr" >&2; tail -n 40 "$WORK/ssh.err" >&2 || true
  # The guest's serial shell is root: ask it what the seed left behind.
  echo "---- guest diagnostics (typed on its console)" >&2
  mark=$(wc -c <"$WORK/console.log")
  {
    echo 'echo DIAG-""BEGIN'
    echo 'ip addr show; ip route; cat /run/udhcpc.log; cat /etc/resolv.conf; ls /sys/class/net'
    echo 'lsmod | head -n 20; dmesg | grep -iE "virtio|eth0|net" | tail -n 15'
    echo 'ps | grep msks-guestd; ls -l /dev/vsock; lsmod | grep vsock; grep msks /etc/passwd; mount | grep -E " /home | / "'
    echo 'head -n 60 /run/ud/00'
    echo 'echo DIAG-""END'
  } >>"$WORK/console-in"
  for _ in $(seq 1 20); do tail -c +$((mark + 1)) "$WORK/console.log" | grep -q '^DIAG-END' && break; sleep 0.5; done
  tail -c +$((mark + 1)) "$WORK/console.log" >&2 || true
  fail "msks shell (guest agent over vsock) never worked within 120 s"
fi
echo "PERF image-start-call-s=$(elapsed "$T1" "$T0") image-agent-ready-s=$(elapsed "$T2" "$T0") (${IMAGE_MEM_MIB:-256} MiB, 1 vCPU, balloon=${MSKSD_BALLOON:-true})"
sh_() { timeout 900 "$BIN/msks" shell imgtest -- "$@"; }
echo "guest: $(sh_ 'uname -r; hostname')"
echo "PERF guest-free-MiB: $(sh_ "free -m | awk '/^Mem:/ {print \"total=\" \$2 \" used=\" \$3 \" free=\" \$4 \" available=\" \$7}'")"
echo "PERF guest-rootfs: $(sh_ "df -m / | awk 'NR==2 {print \"size=\" \$2 \"MiB used=\" \$3 \"MiB\"}'")"
CH=$(pgrep -f "cloud-hypervisor.*$VMID" | head -n1 || true)
echo "PERF image-rss-cloud-hypervisor-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?) rss-msksd-MiB=$(rss_mib "$DAEMON_PID")"
echo "balloon in guest: $(sh_ 'grep -x 0x0005 /sys/bus/virtio/devices/*/device >/dev/null 2>&1 && echo present || echo absent')"
echo "home mounted: $(sh_ 'mount | grep -c " /home " || true')"
echo "sudo without password: $(sh_ 'sudo -n true && echo yes || echo no')"
tools=${IMAGE_TOOLS:-}
[ -n "$tools" ] || { [ "$recipe" = dev ] && tools="git grep rg curl jq node npm docker claude gcc make python3 bash"; }
[ -n "$tools" ] || tools="sh grep sed awk"
for t in $tools; do
  if sh_ "command -v $t" >/dev/null 2>&1; then echo "tool ok: $t"; else echo "tool MISSING: $t"; fi
done

# Does it work, not only exist? (dev image only.)
if [ "$recipe" = dev ]; then
  step "dev image: tools run, docker daemon starts"
  echo "node: $(sh_ 'node --version 2>&1')"
  cl=$(sh_ 'USE_BUILTIN_RIPGREP=0 claude --version 2>&1; echo "exit=$?"') || true
  echo "claude --version: $cl"
  if ! { echo "$cl" | grep -Eq '[0-9]+\.[0-9]+\.[0-9]+' && echo "$cl" | grep -q 'exit=0'; }; then
    echo "---- claude diagnostics (in the guest)"
    sh_ 'mount; ls -l /dev/shm /dev/fd /dev/stdin 2>&1 | head -n 12; ulimit -a; cat /proc/sys/vm/overcommit_memory /proc/sys/vm/max_map_count; id; echo "HOME=$HOME TMPDIR=$TMPDIR"; ls -ld /tmp; free -m; dmesg | tail -n 15' 2>&1 || true
    echo "---- as root (sudo)"; sh_ 'sudo env USE_BUILTIN_RIPGREP=0 claude --version >/tmp/o 2>&1; rc=$?; head -n 8 /tmp/o; echo "exit=$rc"' 2>&1 || true
    echo "---- strace -f (last 45 lines)"; sh_ 'USE_BUILTIN_RIPGREP=0 strace -f -o /tmp/st.txt claude --version >/dev/null 2>&1; tail -n 45 /tmp/st.txt' 2>&1 || true
  fi
  echo "$cl" | grep -Eq '[0-9]+\.[0-9]+\.[0-9]+' && echo "$cl" | grep -q 'exit=0' || fail "claude --version did not print a version"
  echo "gcc build: $(sh_ 'cd /tmp && printf "int main(){return 0;}" > t.c && gcc t.c -o t && ./t && echo ok || echo FAILED')"
  sh_ 'sudo sh -c "dockerd >/tmp/dockerd.log 2>&1 &"' || true
  DOK=0
  for _ in $(seq 1 30); do
    if sh_ 'sudo docker info >/dev/null 2>&1'; then DOK=1; break; fi
    sleep 1
  done
  if [ "$DOK" = 1 ]; then
    echo "docker: daemon up: $(sh_ "sudo docker info 2>/dev/null | grep -E 'Storage Driver|Cgroup Version' | paste -sd' '")"
  else
    echo "docker: daemon did NOT come up"; sh_ 'tail -n 25 /tmp/dockerd.log; ls /sys/fs/cgroup | head -n 3; lsmod | grep -E "overlay|veth|br_netfilter"' || true
  fi
  echo "PERF image-rss-cloud-hypervisor-after-docker-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"
  echo "PERF guest-free-after-docker-MiB: $(sh_ "free -m | awk '/^Mem:/ {print \"total=\" \$2 \" used=\" \$3 \" buff/cache=\" \$6 \" available=\" \$7}'")"
  sh_ 'sudo pkill dockerd; sudo pkill containerd; sleep 3; sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null' || true
  sleep 20
  echo "PERF image-rss-cloud-hypervisor-docker-stopped-dropcaches-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"

  step "dev image: compile load (300 C files, 2 passes) and what the balloon gives back"
  sh_ 'mkdir -p /tmp/bl && cd /tmp/bl && i=0; while [ $i -lt 300 ]; do printf "#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n" > f$i.c; j=0; while [ $j -lt 150 ]; do printf "static int g%d_%d(int x){char b[256];memset(b,x,sizeof b);return b[x%%256]+%d;}\n" $i $j $j >> f$i.c; j=$((j+1)); done; printf "int f%d(int x){return g%d_0(x);}\n" $i $i >> f$i.c; i=$((i+1)); done; echo generated'
  TB=$(now)
  sh_ 'cd /tmp/bl && for pass in 1 2; do for f in f*.c; do gcc -O1 -c "$f" -o "${f%.c}.o" || exit 1; done; done; ls *.o | wc -l; du -sm . | cut -f1' || echo "compile load FAILED"
  echo "PERF compile-load-s=$(elapsed "$(now)" "$TB") (300 files x2, 1 vCPU)"
  echo "PERF image-rss-cloud-hypervisor-after-compile-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"
  sh_ 'rm -rf /tmp/bl; sync' || true

  step "dev image: memory-hungry load (parallel -O2 compiles of big files, then a link)"
  # Sized from the guest's memory so that it needs a good part of it, not all.
  GMEM=${IMAGE_MEM_MIB:-256}
  sh_ 'mkdir -p /tmp/hv; cat > /tmp/hv/gen.awk' <<'AWK'
BEGIN {
  print "#include <string.h>"
  for (j = 0; j < n; j++)
    printf "int h%d_%d(int x){int a[16];memset(a,x,sizeof a);for(int q=0;q<16;q++)a[q]+=x*%d;return a[x&15]+%d;}\n", k, j, j % 7 + 1, j
  if (k == 1) print "int main(void){return 0;}"
}
AWK
  sh_ "cd /tmp/hv && for i in 1 2 3; do awk -v n=$((GMEM * 12)) -v k=\$i -f gen.awk > big\$i.c; done; ls -l big*.c | awk '{s+=\$5} END{print \"generated \" s/1048576 \" MiB of C\"}'"
  ( while :; do sh_ "awk '/MemTotal|MemAvailable/ {printf \"%s \", \$2} END{print \"\"}' /proc/meminfo" 2>/dev/null; sleep 2; done ) >"$WORK/hv-mem.log" &
  SAMP=$!
  echo "swaps before the load: $(sh_ 'cat /proc/swaps' 2>&1 | tr '\n' ';')"
  TH=$(now)
  sh_ 'cd /tmp/hv && for i in 1 2 3; do (gcc -O2 -c big$i.c -o big$i.o 2>gcc$i.err; echo "gcc$i rc=$?") & done; wait; if [ -f big1.o ] && [ -f big2.o ] && [ -f big3.o ]; then gcc big1.o big2.o big3.o -o hv >link.err 2>&1; echo "link rc=$?"; head -n3 link.err; else echo "link skipped: an object is missing (a compile was killed)"; fi; ls -l hv | awk "{print \"binary \" \$5/1048576 \" MiB\"}"; if grep -il "out of memory\|killed\|cc1.*internal" gcc*.err; then echo "compiler OOM evidence: yes"; else echo "compiler OOM evidence: none"; fi' || echo "memory-hungry load: the ssh call itself failed (agent died? timeout?)"
  kill "$SAMP" 2>/dev/null || true; wait "$SAMP" 2>/dev/null || true
  echo "PERF hungry-load-s=$(elapsed "$(now)" "$TH") (3 parallel gcc -O2 on ${GMEM} MiB guest, 1 vCPU)"
  echo "PERF hungry-min-MemAvailable-MiB=$(awk 'NF>=2 {m=$2; if (min==""||m<min) min=m} END{print int(min/1024)}' "$WORK/hv-mem.log") (of MemTotal $(awk 'NF>=2{print int($1/1024); exit}' "$WORK/hv-mem.log"))"
  echo "oom-kills in dmesg: $(sh_ 'dmesg | grep -ci "out of memory"' || true)"
  echo "swaps: $(sh_ 'cat /proc/swaps' 2>&1 | tr '\n' ';')"
  echo "PERF image-rss-cloud-hypervisor-after-hungry-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"
  sh_ 'rm -rf /tmp/hv; sync' || true
  sleep 20
  echo "PERF image-rss-cloud-hypervisor-hungry-settled-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)  (the balloon's work: compare with the line above)"
  sleep 20
  echo "PERF image-rss-cloud-hypervisor-compile-settled-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"
  echo "PERF guest-free-after-compile-MiB: $(sh_ "free -m | awk '/^Mem:/ {print \"total=\" \$2 \" used=\" \$3 \" buff/cache=\" \$6 \" available=\" \$7}'")"
fi
# Idle RSS after the balloon has had time to give back the boot's page cache.
sleep 20
echo "PERF image-rss-cloud-hypervisor-settled-MiB=$([ -n "$CH" ] && rss_mib "$CH" || echo ?)"

# Idle page-cache reclaim (images/common/etc/msks/idle-reclaim, our images only):
# fill the cache, leave the guest idle, expect the cache back under 40 MiB and
# the cloud-hypervisor RSS to fall with it (the balloon returns the freed pages).
if sh_ 'test -x /etc/msks/idle-reclaim' >/dev/null 2>&1 && [ "${REAL_IMAGE_RECLAIM:-1}" = 1 ]; then
  cache_kb() { sh_ "awk '/^Cached:/ {print \$2}' /proc/meminfo"; }
  # Fill Cached with a file on the rootfs (reading /dev/vda would go to Buffers).
  # 48 MiB fits in the ~65 MiB the base rootfs leaves free; removed afterwards.
  sh_ 'dd if=/dev/urandom of=$HOME/reclaim.fill bs=1M count=48 2>/dev/null && sync && cat $HOME/reclaim.fill >/dev/null' \
    || fail "idle-reclaim: could not write the fill file in the guest"
  C0=$(cache_kb)
  [ "$C0" -ge 40960 ] || fail "idle-reclaim: the fill only raised the page cache to $C0 kB (need >= 40960); the test would prove nothing"
  C0=$(cache_kb); R0=$([ -n "$CH" ] && rss_mib "$CH" || echo 0)
  C1=$C0
  for _ in $(seq 1 24); do sleep 10; C1=$(cache_kb); [ "$C1" -lt 40960 ] && break; done
  sleep 20
  sh_ 'rm -f $HOME/reclaim.fill' || true
  R1=$([ -n "$CH" ] && rss_mib "$CH" || echo 0)
  echo "PERF idle-reclaim cache-kB before=$C0 after=$C1; cloud-hypervisor RSS-MiB before=$R0 after=$R1"
  [ "$C1" -lt 40960 ] || fail "idle-reclaim: the page cache is still $C1 kB after 4 minutes idle"
  echo "ok: idle guest gave its page cache back (idle-reclaim)"
fi

step "share mounted without systemd, owner of the files, login hosts resolve (second workspace)"
if [ "$VFS_OK" != 1 ]; then echo "SKIPPED (NOT TESTED): no virtiofsd >= 1.13 in this container"; else
SHARE=$WORK/share; mkdir -p "$SHARE"; echo from-host > "$SHARE/host.txt"
# A named volume and a skills store (shares under $WORK, like the others).
export MSKSC_VOLUMES_DIR=$WORK/vols MSKSC_SKILLS_STORE=$WORK/skills-store
mkdir -p "$MSKSC_VOLUMES_DIR/vol1" "$MSKSC_SKILLS_STORE/demo"; echo from-host-vol > "$MSKSC_VOLUMES_DIR/vol1/host.txt"
printf -- '---\nname: demo\ndescription: demo\n---\n' > "$MSKSC_SKILLS_STORE/demo/SKILL.md"
HSHARE=$WORK/hshare; mkdir -p "$HSHARE"; echo from-host-home > "$HSHARE/host.txt"
msks create sharetest --image "$NAME:$VERSION" --ssh-key "$(cat "$WORK/id.pub")" --cpus 1 --mem-mib "${IMAGE_MEM_MIB:-256}" \
  --share "$SHARE:/workspace/share:rw" --share "$HSHARE:/home/work/share:rw" \
  --volume "vol1:/mnt/vol1" --skills readonly >/dev/null || fail "create with --share, --volume and --skills readonly"
msks start sharetest | grep -q running || fail "start sharetest"
for _ in $(seq 1 300); do timeout 5 "$BIN/msks" shell sharetest -- true >/dev/null 2>&1 && break; sleep 0.2; done
sh2() { timeout 60 "$BIN/msks" shell sharetest -- "$@"; }
# The seed mounts the share at the end of boot: give it a moment.
for _ in $(seq 1 60); do sh2 'mountpoint -q /workspace/share' >/dev/null 2>&1 && break; sleep 0.5; done
sh2 'mountpoint -q /workspace/share' || { tail -n 20 "$WORK/console.log" >&2 || true; fail "the share is not mounted at /workspace/share (no systemd: seed per-boot mounter)"; }
[ "$(sh2 'cat /workspace/share/host.txt')" = from-host ] || fail "the share does not show the host file"
sh2 'echo from-guest > /workspace/share/guest.txt && mkdir /workspace/share/d && sync' || fail "the share is not writable"
[ "$(cat "$SHARE/guest.txt" 2>/dev/null)" = from-guest ] || fail "a file written in the guest did not reach the host"
want=$(stat -c %u "$SHARE"); got=$(stat -c %u "$SHARE/guest.txt" "$SHARE/d" | sort -u | tr '\n' ' ')
echo "share: guest-written files have host uid [$got], the shared directory's owner is $want"
[ "$got" = "$want " ] || fail "files created in the guest have the wrong owner on the host: [$got] != $want"
echo "share OK"
# A share under /home (same path rule as sbx) must mount after the msks-home volume,
# and must still be there after the workspace restarts.
home_share_ok() { [ "$(sh2 'cat /home/work/share/host.txt')" = from-host-home ] && sh2 'mountpoint -q /home/work/share && mountpoint -q /home'; }
for _ in $(seq 1 60); do home_share_ok >/dev/null 2>&1 && break; sleep 0.5; done
home_share_ok || { tail -n 20 "$WORK/console.log" >&2 || true; fail "the share under /home is not mounted (or /home is not the msks-home volume)"; }
sh2 'echo home-guest > /home/work/share/g.txt && sync' || fail "the share under /home is not writable"
[ "$(cat "$HSHARE/g.txt" 2>/dev/null)" = home-guest ] || fail "a file written under /home did not reach the host"
echo "ok: share under /home mounted over the home volume"
msks stop sharetest >/dev/null || fail "stop sharetest"
msks start sharetest | grep -q running || fail "restart sharetest"
for _ in $(seq 1 300); do timeout 5 "$BIN/msks" shell sharetest -- true >/dev/null 2>&1 && break; sleep 0.2; done
for _ in $(seq 1 60); do home_share_ok >/dev/null 2>&1 && break; sleep 0.5; done
home_share_ok || fail "after a restart the share under /home is gone"
[ "$(sh2 'cat /workspace/share/host.txt')" = from-host ] || fail "after a restart the other share is gone"
echo "ok: both shares survive a restart (including the one under /home)"
# Named volume: written from the guest, lands in the host directory; survives the restart.
[ "$(sh2 'cat /mnt/vol1/host.txt')" = from-host-vol ] || fail "the named volume does not show the host file"
sh2 'echo vol-guest > /mnt/vol1/g.txt && sync' || fail "the named volume is not writable"
[ "$(cat "$MSKSC_VOLUMES_DIR/vol1/g.txt" 2>/dev/null)" = vol-guest ] || fail "a file written to the volume did not reach the host"
echo "ok: named volume mounted and writable"
# Skills store mounted read-only on the agent's directory (claude, user root). /root is 0700,
# so these checks must run as root, not as the default user msks.
shr() { timeout 60 "$BIN/msks" shell sharetest -l root -- "$@"; }
for _ in $(seq 1 30); do shr 'mountpoint -q /root/.claude/skills' >/dev/null 2>&1 && break; sleep 0.5; done
shr 'mountpoint -q /root/.claude/skills' || { shr 'cat /etc/msks/mounts.list; mount | grep -E "virtiofs|skills"; ls -la /root /root/.claude 2>&1' >&2 || true; fail "the skills store is not mounted at /root/.claude/skills"; }
shr 'test -f /root/.claude/skills/demo/SKILL.md' || { shr 'ls -la /root/.claude/skills' >&2 || true; fail "the skills store is mounted but demo/SKILL.md is not visible"; }
if shr 'touch /root/.claude/skills/x 2>/dev/null'; then fail "the skills mount is writable (expected read-only)"; fi
echo "ok: skills store mounted read-only"
# TTL: the daemon stops the workspace when it expires (its loop checks every 15 s).
msks ttl set sharetest 2s >/dev/null || fail "ttl set"
for _ in $(seq 1 60); do msks info sharetest | grep -Eq '"status": *"stopped"' && break; sleep 1; done
msks info sharetest | grep -Eq '"status": *"stopped"' || fail "the TTL did not stop sharetest"
echo "ok: ttl stopped the workspace"
msks start sharetest | grep -q running || fail "start sharetest after the ttl"
for _ in $(seq 1 300); do timeout 5 "$BIN/msks" shell sharetest -- true >/dev/null 2>&1 && break; sleep 0.2; done
# Schedule: run-now through the guest agent.
msks schedule add sharetest --every 1h -- 'echo sched-ok' >/dev/null || fail "schedule add"
msks schedule run sharetest 1 | grep -q sched-ok || fail "schedule run did not return the command's output"
echo "ok: schedule run"
# Kit: setup line and env applied at create (boots once, runs the guest script as root, stops).
export MSKSC_KITS_DIR=$WORK/kits; mkdir -p "$MSKSC_KITS_DIR"
printf 'name: smoke\nsetup: ["echo kit-ok > /etc/kit-marker"]\nenv: {KIT_VAR: hello}\nallow: [example.org]\n' > "$WORK/smoke-kit.yaml"
msks kit add "$WORK/smoke-kit.yaml" >/dev/null || fail "kit add"
msks create kittest --image "$NAME:$VERSION" --ssh-key "$(cat "$WORK/id.pub")" --cpus 1 --mem-mib "${IMAGE_MEM_MIB:-256}" --kit smoke >/dev/null || fail "create --kit"
msks start kittest | grep -q running || fail "start kittest"
for _ in $(seq 1 300); do timeout 5 "$BIN/msks" shell kittest -- true >/dev/null 2>&1 && break; sleep 0.2; done
[ "$(timeout 30 "$BIN/msks" shell kittest -- 'cat /etc/kit-marker')" = kit-ok ] || fail "the kit's setup did not run in the guest"
[ "$(timeout 30 "$BIN/msks" shell kittest -- 'echo $KIT_VAR')" = hello ] || fail "the kit's env is not in login shells"
msks egress show kittest | grep -q example.org || fail "the kit's host is not in the allow-list"
msks stop kittest >/dev/null; msks rm kittest >/dev/null
echo "ok: kit applied (setup, env, allow-list)"
# Kit with packages (apk through the closed network: the kit's own preset opens the mirror).
printf 'name: pkgs\npackages: [tree]\npresets: [packages]\n' > "$WORK/pkgs-kit.yaml"
msks kit add "$WORK/pkgs-kit.yaml" >/dev/null || fail "kit add pkgs"
msks create kittest2 --image "$NAME:$VERSION" --ssh-key "$(cat "$WORK/id.pub")" --cpus 1 --mem-mib "${IMAGE_MEM_MIB:-256}" --kit pkgs >/dev/null || { "$BIN/msks" create kittest2 --kit pkgs >&2 || true; fail "create --kit with packages (apk add tree failed in the guest?)"; }
msks start kittest2 | grep -q running || fail "start kittest2"
for _ in $(seq 1 300); do timeout 5 "$BIN/msks" shell kittest2 -l root -- true >/dev/null 2>&1 && break; sleep 0.2; done
timeout 30 "$BIN/msks" shell kittest2 -l root -- 'command -v tree' >/dev/null || fail "the kit's package (tree) is not installed"
echo "ok: kit packages installed"
# skills load / unload over the agent (store from MSKSC_SKILLS_STORE; this workspace has no ro mount).
"$BIN/msks" skills load kittest2 demo >/dev/null || fail "skills load"
timeout 30 "$BIN/msks" shell kittest2 -l root -- 'test -f /root/.claude/skills/demo/SKILL.md' || { timeout 30 "$BIN/msks" shell kittest2 -l root -- 'cat /etc/msks/agent; ls -la /root/.claude/skills' >&2 || true; fail "skills load did not put demo/SKILL.md where the agent reads it"; }
"$BIN/msks" skills unload kittest2 demo >/dev/null || fail "skills unload"
if timeout 30 "$BIN/msks" shell kittest2 -l root -- 'test -e /root/.claude/skills/demo'; then fail "skills unload left demo behind"; fi
echo "ok: skills load/unload"
# A schedule runs by itself (every 1m: the CLI's floor; the daemon checks every 15 s).
msks schedule add kittest2 --every 1m -- 'date +%s >> /tmp/sched-ticks' >/dev/null || fail "schedule add --every"
for _ in $(seq 1 160); do msks schedule ls kittest2 | grep -Eq '"last_status": *"ok"' && break; sleep 1; done
msks schedule ls kittest2 | grep -Eq '"last_status": *"ok"' || { msks schedule ls kittest2 >&2 || true; fail "the schedule never ran by itself (last_status is not ok)"; }
[ "$(timeout 30 "$BIN/msks" shell kittest2 -l root -- 'wc -l < /tmp/sched-ticks')" -ge 1 ] || fail "the scheduled command left no trace in the guest"
echo "ok: schedule ran on its own"
msks stop kittest2 >/dev/null; msks rm kittest2 >/dev/null
# A closed workspace (static + the balanced preset) must resolve every login host.
"$BIN/msks" policy preset balanced -w sharetest >/dev/null 2>&1 || fail "policy preset balanced"
msks egress mode sharetest static >/dev/null || fail "egress mode static"
sleep 2
bad=0
for h in api.anthropic.com platform.claude.com claude.ai console.anthropic.com auth.openai.com chatgpt.com api.openai.com accounts.google.com oauth2.googleapis.com cloudcode-pa.googleapis.com api.individual.githubcopilot.com opencode.ai models.dev github.com; do
  if sh2 "getent hosts $h >/dev/null 2>&1 || nslookup $h 2>&1 | tail -n +3 | grep -q '^Address'"; then echo "resolves: $h"; else echo "DOES NOT RESOLVE: $h"; bad=1; fi
done
sh2 'getent hosts example.org >/dev/null 2>&1 || nslookup example.org 2>&1 | tail -n +3 | grep -q "^Address"' && { echo "example.org resolved in a closed workspace"; bad=1; } || echo "closed: example.org does not resolve (expected)"
msks stop sharetest >/dev/null; msks rm sharetest >/dev/null
[ "$bad" = 0 ] || fail "login hosts do not resolve under balanced (or the closed workspace leaks)"
fi

step "template: mark the root disk, stop, save as a template (NOT yet run on KVM)"
timeout 60 "$BIN/msks" shell imgtest -l root -- 'echo tpl-marker > /etc/msks-tpl-marker; sync' || fail "template: cannot write the marker"
step "graceful stop"
TS=$(now)
if ! msks stop imgtest 2>"$WORK/stop.err" | grep -q stopped; then
  echo "---- msks stop stderr" >&2; cat "$WORK/stop.err" >&2 || true
  echo "---- guest power-button diagnostics (typed on its console)" >&2
  mark=$(wc -c <"$WORK/console.log")
  {
    echo 'echo DIAG-""BEGIN'
    echo 'ps | grep -i acpi; ls -l /sbin/acpid /dev/input; cat /proc/bus/input/devices'
    echo 'lsmod | grep -E "button|evdev"; dmesg | grep -iE "acpi|button|power" | tail -n 15'
    echo 'cat /etc/acpid.conf /etc/acpi/power.sh; ls -l /etc/acpi'
    echo 'echo DIAG-""END'
  } >>"$WORK/console-in"
  for _ in $(seq 1 20); do tail -c +$((mark + 1)) "$WORK/console.log" | grep -q '^DIAG-END' && break; sleep 0.5; done
  tail -c +$((mark + 1)) "$WORK/console.log" >&2 || true
  fail "stop"
fi
echo "PERF image-graceful-stop-s=$(elapsed "$(now)" "$TS")"
# template save: the stopped workspace's root disk becomes an image; a new workspace boots from it and keeps the marker
TT=$(now)
msks template save imgtest tplf1 --version 1 >"$WORK/tpl.json" || fail "template save"
echo "PERF template-save-s=$(elapsed "$(now)" "$TT")"
grep -q 'tplf1:1' "$WORK/tpl.json" || fail "template save: unexpected answer: $(cat "$WORK/tpl.json")"
msks create tplcopy --image tplf1 --ssh-key "$(cat "$WORK/id.pub")" --cpus 1 --mem-mib "${IMAGE_MEM_MIB:-256}" >/dev/null || fail "create from the template"
TC=$(now)
msks start tplcopy >/dev/null || fail "start from the template"
for _ in $(seq 1 60); do [ "$(timeout 20 "$BIN/msks" shell tplcopy -l root -- cat /etc/msks-tpl-marker 2>/dev/null)" = tpl-marker ] && break; sleep 1; done
[ "$(timeout 20 "$BIN/msks" shell tplcopy -l root -- cat /etc/msks-tpl-marker 2>/dev/null)" = tpl-marker ] || fail "template: the copy booted without the marker written before the save"
echo "PERF template-copy-agent-ready-s=$(elapsed "$(now)" "$TC")"
msks stop tplcopy >/dev/null; msks rm tplcopy >/dev/null
msks image rm "$(grep -o '"hash": "[0-9a-f]*"' "$WORK/tpl.json" | grep -o '[0-9a-f]\{64\}')" >/dev/null || echo "note: could not remove the template image"
echo "ok: template save/boot kept the root disk's marker"
msks rm imgtest | grep -q deleted || fail "rm"
echo
echo "PASS: image $NAME:$VERSION booted, answered through the guest agent, stopped on the power button."
