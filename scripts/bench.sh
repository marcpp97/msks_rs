#!/bin/bash
# Rust msksd vs Python msksd, same container, the SAME image file, same guest.
# Launched by scripts/run.sh (docker run ... bench.sh). Env (all optional):
#   IMAGE_FILE  basename of the archive inside /images (default: first workspace-*.tar*)
#   IMPLS       run order, default "rust python" x3 (three passes per daemon)
#   CPUS, MEM   guest size (default 2 CPUs, 1024 MiB: enough for Debian + cloud-init)
#   EGRESS      MSKSD_EGRESS_ENABLED (default true)
#   IMPLS may also name "rust-nb": the Rust daemon with MSKSD_BALLOON=false (the
#               free-page-reporting balloon is the one cloud-hypervisor setting
#               the Python daemon never sends; "rust" keeps it on, as before).
#   DIAG=1      per pass, save to /cache/diag/<impl>/pass<N>/: cloud-hypervisor's
#               command line and live VM config (api vm.info), the seed's
#               user-data/meta-data/network-config, the serial console, daemon
#               and VMM logs, and over ssh systemd-analyze blame/critical-chain,
#               cloud-init analyze blame, journalctl -b -o short-monotonic, dmesg.
# NOTE: the Rust client no longer uses ssh. It needs an image that carries the
# guest agent (the msks Alpine images); the original Debian/cloud-init images do not
# (agent injection through the seed is deferred), so a same-image comparison with
# the Python daemon is not possible until then. The Python side still uses ssh.
# Same flow for both: import -> create -> start -> ssh ready -> cloud-init done
# (if the guest has it) -> idle -> stop. Memory is PSS of the daemon and its
# children, cloud-hypervisor excluded and reported on its own (RSS).
set -uo pipefail
RESULTS=${RESULTS:-/cache/bench-results.txt}
: >"$RESULTS"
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

if [ -n "${IMAGE_FILE:-}" ]; then ARCHIVE=/images/$IMAGE_FILE; else ARCHIVE=$(ls /images/workspace-*.tar* | head -n1); fi
[ -f "$ARCHIVE" ] || { echo "FAIL no image archive at $ARCHIVE" >&2; exit 1; }
echo "archive: $ARCHIVE ($(du -m "$ARCHIVE" | cut -f1) MiB)"
echo "archive sha256: $(sha256sum "$ARCHIVE" | cut -d' ' -f1)"
CPUS=${CPUS:-2}; MEM=${MEM:-1024}
ssh-keygen -q -t ed25519 -N '' -f /root/id
export MSKSC_IDENTITY_FILE=/root/id HOME=/root

PASSN=0
# gssh <cmd...>: a command in the guest (Rust client: the guest agent over vsock; Python client: its ssh)
gssh() { timeout 120 "$BIN/msks" ssh bench $SSHOPTS "$@"; }
diag_collect() {
  local impl=$1 D=/cache/diag/$1/pass$2 CHPID f
  mkdir -p "$D"
  CHPID=$(pgrep -f "cloud-hypervisor.*$VMID" | head -n1)
  [ -n "$CHPID" ] && tr '\0' ' ' <"/proc/$CHPID/cmdline" >"$D/ch-cmdline.txt"
  curl -s --max-time 5 --unix-socket "$STATE/vms/$VMID/api.sock" http://localhost/api/v1/vm.info >"$D/vm-info.json" 2>&1
  cp "$WORK/msksd.log" "$D/msksd.log" 2>/dev/null
  cp "$STATE/vms/$VMID/ch.log" "$D/ch.log" 2>/dev/null
  ls -l "$STATE/vms/$VMID/" >"$D/vm-dir.txt" 2>&1
  for f in user-data meta-data network-config; do
    { isoinfo -R -i "$STATE/vms/$VMID/seed.img" -x "/$f" 2>/dev/null || isoinfo -J -i "$STATE/vms/$VMID/seed.img" -x "/$f" 2>/dev/null || isoinfo -i "$STATE/vms/$VMID/seed.img" -x "/${f^^};1" 2>/dev/null; } >"$D/seed-$f.txt"
  done
  isoinfo -d -i "$STATE/vms/$VMID/seed.img" >"$D/seed-info.txt" 2>&1
  cp "$WORK/console.txt" "$D/console-serial.txt" 2>/dev/null
  gssh 'cat /proc/cmdline; uname -a; ip -br a; ip r; cat /etc/resolv.conf; systemd-analyze 2>&1; systemctl --failed --no-pager 2>&1' >"$D/guest-info.txt" 2>&1
  gssh 'systemd-analyze blame --no-pager' >"$D/systemd-blame.txt" 2>&1
  gssh 'systemd-analyze critical-chain --no-pager' >"$D/systemd-critical-chain.txt" 2>&1
  gssh 'cloud-init analyze blame; cloud-init analyze show' >"$D/cloud-init-analyze.txt" 2>&1
  gssh 'sudo -n journalctl -b -o short-monotonic --no-pager || journalctl -b -o short-monotonic --no-pager' >"$D/journal-monotonic.txt" 2>&1
  gssh 'sudo -n dmesg || dmesg' >"$D/dmesg.txt" 2>&1
  gssh 'sudo -n cat /var/log/cloud-init.log /var/log/cloud-init-output.log' >"$D/cloud-init-log.txt" 2>&1
  gssh 'cat /var/lib/cloud/instance/user-data.txt /var/lib/cloud/instance/network-config.json /var/lib/cloud/instance/datasource' >"$D/guest-seed-copy.txt" 2>&1
  echo "diag saved: $D"
}

run_one() {
  local impl=$1 BIN DP WORK STATE SOCK kind=${1%%-*} BALLOON=true
  [ "${1#*-}" = nb ] && BALLOON=false
  PASSN=$((PASSN + 1))
  WORK=/tmp/run-$impl; rm -rf $WORK; mkdir -p $WORK; STATE=$WORK/state; SOCK=$WORK/msksd.sock
  step "[$impl] start daemon"
  if [ "$kind" = rust ]; then BIN=$RBIN; SSHOPTS=--; KEYARG=(--ssh-key "$(cat /root/id.pub)"); else BIN=$PBIN; SSHOPTS="-o BatchMode=yes -o ConnectTimeout=2 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null --"; KEYARG=(--pubkey /root/id.pub); fi
  rm -rf /root/.config/msks /root/.cache/msks; unset MSKSC_URL MSKSC_SOCKET
  if [ "$kind" = rust ]; then export MSKSC_URL=unix://$SOCK; else export MSKSC_SOCKET=$SOCK; fi
  T=$(now)
  MSKSD_STATE_DIR=$STATE MSKSD_SOCKET=$SOCK MSKSD_HOST= MSKSD_CLOUD_HYPERVISOR=/usr/local/bin/cloud-hypervisor \
    MSKSD_EGRESS_DEFAULT=open MSKSD_BALLOON=$BALLOON MSKSD_SHUTDOWN_TIMEOUT_S=60 MSKSD_EGRESS_ENABLED=${EGRESS:-true} MSKSD_EGRESS_UPLINK=eth0 \
    "$BIN/msksd" serve >"$WORK/msksd.log" 2>&1 &
  DP=$!
  for _ in $(seq 1 600); do [ -S "$SOCK" ] && break; sleep 0.1; done
  [ -S "$SOCK" ] || { echo "FAIL[$impl] no socket"; tail -30 "$WORK/msksd.log"; kill $DP; return 1; }
  echo "RESULT $impl daemon-socket-ready-s=$(el "$(now)" "$T")"
  sleep 10
  c0=$(tree_cpu $DP); sleep 20; c1=$(tree_cpu $DP)
  echo "RESULT $impl idle-pss-MiB=$(tree_rss $DP) idle-cpu-ms-per-s=$(( (c1 - c0) * 10 / 20 )) procs=$(pids $DP | wc -l)"
  msks() { if [ "$kind" = rust ]; then "$BIN/msks" --json "$@"; else "$BIN/msks" "$@"; fi; }
  T=$(now); msks --version >/dev/null 2>&1; echo "RESULT $impl client-startup-s=$(el "$(now)" "$T")"
  T=$(now); msks image import "$ARCHIVE" >$WORK/imp.json 2>$WORK/imp.err || { echo "FAIL[$impl] import"; tail $WORK/imp.err; kill $DP; return 1; }
  echo "RESULT $impl image-import-s=$(el "$(now)" "$T")"
  NAME=$(grep -o '"name": *"[^"]*"' $WORK/imp.json | head -n1 | sed 's/.*: *"//; s/"$//')
  VERSION=$(grep -o '"version": *"[^"]*"' $WORK/imp.json | head -n1 | sed 's/.*: *"//; s/"$//')
  if [ -z "$NAME" ] || [ -z "$VERSION" ]; then
    b=$(basename "$ARCHIVE"); b=${b#workspace-}; b=${b%.tar*}; NAME=${b%-*}; VERSION=${b##*-}
  fi
  echo "image: $NAME:$VERSION"
  T=$(now)
  out=$(msks create bench --image "$NAME:$VERSION" "${KEYARG[@]}" --cpus "$CPUS" --mem-mib "$MEM" 2>&1)
  echo "RESULT $impl create-s=$(el "$(now)" "$T") state-MiB=$(du -sm "$STATE" | cut -f1)"
  VMID=$(echo "$out" | grep -oE '(\(id |"id": ")[0-9a-f]{10}' | grep -oE '[0-9a-f]{10}' | head -n1)
  [ -n "$VMID" ] || { echo "FAIL[$impl] create: $out"; kill $DP; return 1; }
  cs=$(tree_cpu $DP)
  if [ -n "${DIAG:-}" ]; then
    # the serial socket exists only once the VMM is up: retry in the background
    ( for _ in $(seq 1 400); do [ -S "$STATE/vms/$VMID/con.sock" ] && exec socat -u "UNIX-CONNECT:$STATE/vms/$VMID/con.sock" - >"$WORK/console.txt" 2>/dev/null; sleep 0.05; done ) &
  fi
  T0=$(now); msks start bench >/dev/null 2>&1; T1=$(now)
  # The host-side "ssh ready" probe. A failed authentication costs a penalty in
  # sshd (PerSourcePenalties: authfail 5 s each, the source is dropped past 15 s),
  # and a fast client (the Rust one starts in ~10 ms) would rack up 3 failures
  # before the guest has planted the key. So after any authentication failure the
  # probe waits 3 s, the same for both clients: at most 2 failures are ever
  # outstanding inside the 5 s a penalty lasts. Refused connections and timeouts
  # (sshd not up yet; no authentication involved) retry after 0.5 s. The
  # resolution of "ssh ready" is therefore ~3 s; the guest-side figures below
  # are the ones to compare.
  OK=0; AUTHFAILS=0
  for _ in $(seq 1 300); do
    if timeout 8 "$BIN/msks" ssh bench $SSHOPTS true >/dev/null 2>$WORK/ssh.err; then OK=1; break; fi
    if grep -qE "Permission denied|Authentications that can continue" $WORK/ssh.err; then AUTHFAILS=$((AUTHFAILS + 1)); sleep 3; else sleep 0.5; fi
  done
  T2=$(now)
  [ $OK = 1 ] || { echo "FAIL[$impl] ssh never ready"; grep -vE "^debug1: (Reading|Connecting|identity|Local|Remote|kex|SSH2|Host|Will|Server|expecting|Authentic|Offering)" $WORK/ssh.err | tail -25; find $STATE/vms/$VMID -maxdepth 2 | head -20; for f in $STATE/vms/$VMID/*.log $STATE/vms/$VMID/console*; do [ -f "$f" ] && { echo "--- $f"; tail -c 3000 "$f" | tr -d "\r"; }; done; kill $DP; return 1; }
  echo "RESULT $impl start-call-s=$(el $T1 $T0) ssh-ready-s=$(el $T2 $T0) probe-auth-fails=$AUTHFAILS cpu-ms-start-to-ssh=$(( ($(tree_cpu $DP) - cs) * 10 ))"
  # Guests with cloud-init (the Debian/Fedora/NixOS images): wait for it to finish.
  if timeout 20 "$BIN/msks" ssh bench $SSHOPTS command -v cloud-init >/dev/null 2>&1; then
    timeout 900 "$BIN/msks" ssh bench $SSHOPTS cloud-init status --wait >"$WORK/ci.txt" 2>&1
    echo "RESULT $impl cloud-init-done-s=$(el "$(now)" "$T0") cloud-init=$(tr -d '\n' <"$WORK/ci.txt" | sed 's/.*status: //')"
  else
    echo "RESULT $impl cloud-init-done-s=n/a"
  fi
  # Guest-side figures (the main metric): uptime when the key was planted, when
  # cloud-init finished, and systemd's own total; plus how many sshd penalties
  # the probe caused (must be 0).
  gssh 'sh -c '"'"'
    up=$(cut -d" " -f1 /proc/uptime)
    k=$(stat -c %Y "$HOME/.ssh/authorized_keys" 2>/dev/null || echo 0)
    ci=$(grep -h "finished at" /var/log/cloud-init-output.log 2>/dev/null | sed -n "s/.* Up \([0-9.]*\) seconds.*/\1/p" | tail -n1)
    sa=$(systemd-analyze 2>/dev/null | head -n1 | sed -n "s/.*= *\(.*\)$/\1/p")
    j=$(sudo -n journalctl -b --no-pager 2>/dev/null) || j=$(journalctl -b --no-pager 2>/dev/null)
    if [ -n "$j" ]; then pen=$(printf "%s\n" "$j" | grep -c "penalty:"); else pen=na; fi
    echo "$up $(date +%s) $k ${ci:-na} ${pen:-na} [$sa]"
  '"'"'' >"$WORK/guest.txt" 2>/dev/null
  awk -v impl="$impl" '{ ku="na"; if ($3>0) ku=sprintf("%.1f", $1-($2-$3)); sa=$0; sub(/^[^[]*\[/,"",sa); sub(/\]$/,"",sa);
    printf "RESULT %s guest-key-planted-uptime-s=%s guest-cloud-init-finished-uptime-s=%s sshd-penalty-lines=%s guest-systemd-total=\"%s\"\n", impl, ku, $4, $5, sa }' "$WORK/guest.txt"
  [ -n "${DIAG:-}" ] && diag_collect "$impl" "$PASSN"
  sleep 10
  CH=$(pgrep -f "cloud-hypervisor.*$VMID" | head -n1)
  c0=$(tree_cpu $DP); sleep 20; c1=$(tree_cpu $DP)
  echo "RESULT $impl running-pss-daemon-MiB=$(tree_rss $DP) rss-cloud-hypervisor-MiB=$(rss "$CH") running-cpu-ms-per-s=$(( (c1 - c0) * 10 / 20 ))"
  T=$(now); msks stop bench >/dev/null 2>&1; echo "RESULT $impl stop-s=$(el "$(now)" "$T")"
  echo "RESULT $impl daemon-total-cpu-s=$(awk -v t=$(tree_cpu $DP) 'BEGIN{printf "%.1f", t/100}')"
  kill $DP 2>/dev/null; wait $DP 2>/dev/null; pkill -f cloud-hypervisor 2>/dev/null; sleep 2
  rm -rf "$WORK"
}

rm -f /tmp/bench-all.txt
for impl in ${IMPLS:-rust python rust python rust python}; do run_one $impl; done | tee -a /tmp/bench-all.txt
grep '^RESULT' /tmp/bench-all.txt >"$RESULTS"

step "summary (median of the passes; all values in $RESULTS)"
awk '
  $1=="RESULT" { for (i=3;i<=NF;i++) { split($i,kv,"="); if (kv[2] ~ /^[0-9.]+$/) { k=$2 SUBSEP kv[1]; n[k]++; v[k,n[k]]=kv[2]; keys[k]=1 } } }
  END { for (k in keys) { c=n[k]; for (i=1;i<=c;i++) a[i]=v[k,i];
          for (i=1;i<=c;i++) for (j=i+1;j<=c;j++) if (a[j]+0<a[i]+0) { t=a[i]; a[i]=a[j]; a[j]=t }
          m=(c%2)?a[(c+1)/2]:(a[c/2]+a[c/2+1])/2; split(k,kk,SUBSEP); printf "%-8s %-28s median=%s passes=%d\n", kk[1], kk[2], m, c } }' "$RESULTS" | sort
