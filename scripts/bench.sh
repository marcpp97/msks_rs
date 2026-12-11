#!/bin/bash
# Rust msksd vs Python msksd, same container, same image, same guest.
# Launched by /tmp/msksbench/run.sh (docker run ... bench.sh).
set -uo pipefail
CH_URL=https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v54.0/cloud-hypervisor-static
CH_SHA256=4f4f98a3d661a40f3e5272627cc895a1b2e525f2f6bedf5f895f9cd21ba5c65b
export DEBIAN_FRONTEND=noninteractive
step() { printf '\n== %s\n' "$*"; }
now() { date +%s.%N; }
el() { echo "$1 $2" | awk '{printf "%.2f", $1-$2}'; }
rss() { echo $(( $(awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0) / 1024 )); }
cpu() { awk '{print $14+$15}' "/proc/$1/stat" 2>/dev/null || echo 0; }
pids() { ps -e -o pid=,ppid= | awk -v r="$1" '{p[$1]=$2; a[NR]=$1} END {print r; for (i=1;i<=NR;i++) for (n=1;n<=NR;n++) { x=a[n]; d=x; while (d in p && p[d]>1) { d=p[d]; if (d==r) {print x; break} } }}' | sort -un; }
# PSS (MiB) of a daemon and its descendants, excluding cloud-hypervisor
tree_rss() {
  local p total=0 r
  for p in $(pids "$1"); do
    grep -q cloud-hyper "/proc/$p/comm" 2>/dev/null && continue
    r=$(awk '/^Pss:/ {s+=$2} END {print s+0}' "/proc/$p/smaps_rollup" 2>/dev/null || echo 0); total=$((total + r))
  done
  echo $((total / 1024))
}
tree_cpu() {
  local p t=0
  for p in $(pids "$1"); do
    grep -q cloud-hyper "/proc/$p/comm" 2>/dev/null && continue
    t=$((t + $(cpu "$p")))
  done
  echo "$t"
}

step "tools"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends socat qemu-utils e2fsprogs genisoimage iproute2 nftables curl ca-certificates openssh-client rsync zstd procps psmisc git gcc libffi-dev libc6-dev pkg-config libssl-dev >/dev/null
mkdir -p /cache/dl
if ! { [ -f /cache/dl/cloud-hypervisor ] && echo "$CH_SHA256  /cache/dl/cloud-hypervisor" | sha256sum -c --status; }; then
  curl -fsSL --retry 3 -o /cache/dl/cloud-hypervisor "$CH_URL" && echo "$CH_SHA256  /cache/dl/cloud-hypervisor" | sha256sum -c --status || { echo "FAIL ch" >&2; exit 1; }
fi
install -m 0755 /cache/dl/cloud-hypervisor /usr/local/bin/cloud-hypervisor

step "build rust (release)"
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target-rel
W=/work-rs; mkdir -p $W; cp -r /src/Cargo.toml /src/Cargo.lock /src/crates /src/rust-toolchain.toml $W/
( cd $W && cargo build --release -q -p msksd -p msks ) || { echo "FAIL rust build"; exit 1; }
RBIN=$CARGO_TARGET_DIR/release

step "install python (uv, 3.14)"
curl -LsSf https://astral.sh/uv/install.sh | sh >/dev/null 2>&1; export PATH=/root/.local/bin:$PATH
cp -r /ref /work-py && cd /work-py && uv sync --frozen --no-dev 2>&1 | tail -2
PBIN=/work-py/.venv/bin
"$PBIN/msksd" --version; "$PBIN/msks" --version 2>&1 | head -1
cd /

ARCHIVE=$(ls /images/workspace-*.tar* | head -n1); echo "archive: $ARCHIVE"
ssh-keygen -q -t ed25519 -N '' -f /root/id
export MSKSC_IDENTITY_FILE=/root/id HOME=/root

run_one() {
  local impl=$1 BIN DP WORK STATE SOCK
  WORK=/tmp/run-$impl; rm -rf $WORK; mkdir -p $WORK; STATE=$WORK/state; SOCK=$WORK/msksd.sock
  step "[$impl] start daemon"
  if [ "$impl" = rust ]; then BIN=$RBIN; SSHEND=; KEYARG=(--ssh-key "$(cat /root/id.pub)"); else BIN=$PBIN; SSHEND=--; KEYARG=(--pubkey /root/id.pub); fi
  rm -rf /root/.config/msks /root/.cache/msks; unset MSKSC_URL MSKSC_SOCKET
  if [ "$impl" = rust ]; then export MSKSC_URL=unix://$SOCK; else export MSKSC_SOCKET=$SOCK; fi
  T=$(now)
  MSKSD_STATE_DIR=$STATE MSKSD_SOCKET=$SOCK MSKSD_HOST= MSKSD_CLOUD_HYPERVISOR=/usr/local/bin/cloud-hypervisor \
    MSKSD_BALLOON=true MSKSD_SHUTDOWN_TIMEOUT_S=60 MSKSD_EGRESS_ENABLED=${EGRESS:-true} MSKSD_EGRESS_UPLINK=eth0 \
    "$BIN/msksd" serve >"$WORK/msksd.log" 2>&1 &
  DP=$!
  for _ in $(seq 1 600); do [ -S "$SOCK" ] && break; sleep 0.1; done
  [ -S "$SOCK" ] || { echo "FAIL[$impl] no socket"; tail -30 "$WORK/msksd.log"; kill $DP; return 1; }
  echo "RESULT $impl daemon-socket-ready-s=$(el "$(now)" "$T")"
  sleep 10
  c0=$(tree_cpu $DP); sleep 20; c1=$(tree_cpu $DP)
  echo "RESULT $impl idle-pss-MiB=$(tree_rss $DP) idle-cpu-ms-per-s=$(( (c1 - c0) * 10 / 20 )) procs=$(pids $DP | wc -l)"
  msks() { "$BIN/msks" "$@"; }
  T=$(now); msks --version >/dev/null 2>&1; echo "RESULT $impl client-startup-s=$(el "$(now)" "$T")"
  T=$(now); msks image import "$ARCHIVE" >$WORK/imp.json 2>$WORK/imp.err || { echo "FAIL[$impl] import"; tail $WORK/imp.err; kill $DP; return 1; }
  echo "RESULT $impl image-import-s=$(el "$(now)" "$T")"
  NAME=$(grep -o '"name": *"[^"]*"' $WORK/imp.json | head -n1 | sed 's/.*: *"//; s/"$//')
  VERSION=$(grep -o '"version": *"[^"]*"' $WORK/imp.json | head -n1 | sed 's/.*: *"//; s/"$//')
  NAME=alpine-base; VERSION=3.22
  out=$(msks create bench --image "$NAME:$VERSION" "${KEYARG[@]}" --cpus 1 --mem-mib 256 2>&1)
  VMID=$(echo "$out" | grep -oE '(\(id |"id": ")[0-9a-f]{10}' | grep -oE '[0-9a-f]{10}' | head -n1)
  [ -n "$VMID" ] || { echo "FAIL[$impl] create: $out"; kill $DP; return 1; }
  cs=$(tree_cpu $DP)
  T0=$(now); msks start bench >/dev/null 2>&1; T1=$(now)
  OK=0
  for _ in $(seq 1 600); do
    if timeout 8 "$BIN/msks" ssh bench -o BatchMode=yes -o ConnectTimeout=2 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -v $SSHEND true >/dev/null 2>$WORK/ssh.err; then OK=1; break; fi
    sleep 0.2
  done
  T2=$(now)
  [ $OK = 1 ] || { echo "FAIL[$impl] ssh never ready"; grep -vE "^debug1: (Reading|Connecting|identity|Local|Remote|kex|SSH2|Host|Will|Server|expecting|Authentic|Offering)" $WORK/ssh.err | tail -25; find $STATE/vms/$VMID -maxdepth 2 | head -20; for f in $STATE/vms/$VMID/*.log $STATE/vms/$VMID/console*; do [ -f "$f" ] && { echo "--- $f"; tail -c 3000 "$f" | tr -d "\r"; }; done; kill $DP; return 1; }
  echo "RESULT $impl start-call-s=$(el $T1 $T0) ssh-ready-s=$(el $T2 $T0) cpu-ms-start-to-ssh=$(( ($(tree_cpu $DP) - cs) * 10 ))"
  sleep 10
  CH=$(pgrep -f "cloud-hypervisor.*$VMID" | head -n1)
  c0=$(tree_cpu $DP); sleep 20; c1=$(tree_cpu $DP)
  echo "RESULT $impl running-pss-daemon-MiB=$(tree_rss $DP) rss-cloud-hypervisor-MiB=$(rss "$CH") running-cpu-ms-per-s=$(( (c1 - c0) * 10 / 20 ))"
  T=$(now); msks stop bench >/dev/null 2>&1; echo "RESULT $impl stop-s=$(el "$(now)" "$T")"
  echo "RESULT $impl daemon-total-cpu-s=$(awk -v t=$(tree_cpu $DP) 'BEGIN{printf "%.1f", t/100}')"
  kill $DP 2>/dev/null; wait $DP 2>/dev/null; pkill -f cloud-hypervisor 2>/dev/null; sleep 2
}

for impl in ${IMPLS:-rust python rust python}; do run_one $impl; done
