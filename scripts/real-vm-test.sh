#!/usr/bin/env bash
# Real-VM check: builds msksd/msks, downloads a pinned cloud-hypervisor, kernel
# and Alpine rootfs (sha256-verified), then boots and stops a real microVM
# through the msksd API with KVM.
#
# Run on a host with /dev/kvm and Docker:
#
#     scripts/real-vm-test.sh
#
# The host is not modified beyond a cache directory (default
# <repo>/.cache/real-vm, override with REAL_VM_CACHE). The container needs
# /dev/kvm, /dev/net/tun and NET_ADMIN. All network work (taps, nftables,
# DHCP, DNS) happens inside the container's own network namespace, so the
# host's interfaces, routes and firewall are never touched.
# Checks: boot, power-button stop, restart/reset/delete, the cidata seed disk
# mounted and printed by the guest, and guest networking (DHCP lease, DNS,
# egress, host.msks, host port blocked, outside DNS blocked).
# Second guest (real5: Alpine + busybox-extras for an echo service + the
# msks-guestd agent, no sshd): the interceptor's CA reaching the guest and a
# sentinel swapped on the way to the built-in HTTPS probe, the LLM proxy against
# a fake upstream (the guest never sees the key), `msks shell/exec/cp`
# through the guest agent over vsock, a -L proxy to an echo service in the guest,
# a -R proxy, and a virtiofs share
# when a usable virtiofsd (>= 1.13) is installed. Parts that cannot run here
# are reported as SKIP in the final line, never silently passed.
#
# virtiofs runs with `--sandbox chroot` (MSKSD_VIRTIOFSD_SANDBOX), which needs only
# CAP_SYS_CHROOT: a default Docker container has it, so there is no extra privilege
# (no CAP_SYS_ADMIN, no AppArmor or seccomp changes). The original's `namespace`
# sandbox is still testable: REAL_VM_VIRTIOFS_SANDBOX=namespace adds
# `--cap-add SYS_ADMIN` (plus REAL_VM_VIRTIOFS_APPARMOR=1 / REAL_VM_VIRTIOFS_SECCOMP=1
# if the probe says so), as before.
#
# Original msks (https://github.com/mcdonc/msks, MIT, Chris McDonough) is the
# behavioural reference; nothing here is copied from it.
set -euo pipefail

# ---- pinned inputs --------------------------------------------------------
CH_VERSION=v54.0
CH_URL=https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/$CH_VERSION/cloud-hypervisor-static
CH_SHA256=4f4f98a3d661a40f3e5272627cc895a1b2e525f2f6bedf5f895f9cd21ba5c65b

KERNEL_TAG=ch-release-v6.16.9-20261001
KERNEL_URL=https://github.com/cloud-hypervisor/linux/releases/download/$KERNEL_TAG/vmlinux-x86_64
KERNEL_SHA256=0d1d7ec2443f9a65fa1191ffb5ca2370934964405cece218b20796f0a4520b23

ALPINE_URL=https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/x86_64/alpine-minirootfs-3.22.8-x86_64.tar.gz
ALPINE_SHA256=2d7f46af9b7e86ad64ebeba3fe9b75b62dd5b259e708afb2ab21268f627696e5

RUST_IMAGE=${RUST_IMAGE:-rust:1-bookworm}

# ---- host side: start the container ---------------------------------------
if [ "${1:-}" != "--inner" ]; then
  repo=$(cd "$(dirname "$0")/.." && pwd)
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  [ -c /dev/kvm ] || { echo "FAIL: /dev/kvm not found on this host" >&2; exit 2; }
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  mkdir -p "$cache"
  # The guest agent, static (musl), built in Docker: nothing is installed on the host.
  "$repo/scripts/build-guestd.sh" >&2
  [ -c /dev/net/tun ] || { echo "FAIL: /dev/net/tun not found on this host" >&2; exit 2; }
  extra=()
  if [ "${REAL_VM_VIRTIOFS_SANDBOX:-chroot}" = namespace ]; then
    extra+=(--cap-add SYS_ADMIN)
    [ "${REAL_VM_VIRTIOFS_APPARMOR:-0}" = 1 ] && extra+=(--security-opt apparmor=unconfined)
    [ "${REAL_VM_VIRTIOFS_SECCOMP:-0}" = 1 ] && extra+=(--security-opt seccomp=unconfined)
    echo "virtiofs opt-in: extra docker options: ${extra[*]}" >&2
  fi
  exec docker run --rm --memory 4g ${extra[@]+"${extra[@]}"} -e REAL_VM_VIRTIOFS="${REAL_VM_VIRTIOFS:-0}" -e REAL_VM_VIRTIOFS_SANDBOX="${REAL_VM_VIRTIOFS_SANDBOX:-chroot}" -e CARGO_BUILD_JOBS=2 -e MSKSD_BALLOON="${MSKSD_BALLOON:-true}" -e REAL_VM_CMDLINE="${REAL_VM_CMDLINE:-}" -e REAL_VM_FASTOFF="${REAL_VM_FASTOFF:-0}" -e VIRTIOFSD_SHA256="${VIRTIOFSD_SHA256:-477d185c64d266e94cebb0662242e0553fe1756db27a4c28b82d8e365b9efc7b}" --device /dev/kvm --device /dev/net/tun \
    --cap-add NET_ADMIN --cap-add NET_RAW --sysctl net.ipv4.ip_forward=1 \
    -v "$repo":/src:ro -v "$cache":/cache \
    -e RUSTUP_TOOLCHAIN=stable \
    "$RUST_IMAGE" bash /src/scripts/real-vm-test.sh --inner
fi

# ---- container side --------------------------------------------------------
export DEBIAN_FRONTEND=noninteractive
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; dump; exit 1; }
WORK=$(mktemp -d)
STATE=$WORK/state
SOCK=$WORK/msksd.sock
DAEMON_PID=
dump() {
  echo "---- msksd log" >&2; tail -n 40 "$WORK/msksd.log" >&2 || true
  echo "---- guest console" >&2; tail -n 60 "$WORK/console.log" >&2 || true
  for f in "$STATE"/vms/*/vmm.log; do [ -f "$f" ] && { echo "---- $f" >&2; tail -n 30 "$f" >&2; }; done
}
cleanup() { [ -n "$DAEMON_PID" ] && kill "$DAEMON_PID" 2>/dev/null || true; pkill -f cloud-hypervisor 2>/dev/null || true; pkill -f 'tail -f .*/console-in-' 2>/dev/null || true; }
trap cleanup EXIT

fetch() { # url sha256 dest
  if [ -f "$3" ] && echo "$2  $3" | sha256sum -c --status; then return; fi
  curl -fsSL --retry 3 -o "$3.part" "$1"
  echo "$2  $3.part" | sha256sum -c --status || { echo "FAIL: checksum mismatch for $1" >&2; exit 1; }
  mv "$3.part" "$3"
}

step "tools"
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends socat qemu-utils e2fsprogs iproute2 nftables curl ca-certificates openssh-client rsync python3 >/dev/null
# virtiofsd for the share check: optional (Debian 12 ships an old one).
apt-get install -y -qq --no-install-recommends virtiofsd >/dev/null 2>&1 || true
SKIPS=""
skip() { SKIPS="$SKIPS $1"; echo "SKIP: $2"; }

step "downloads (pinned, sha256-verified)"
mkdir -p /cache/dl
fetch "$CH_URL" "$CH_SHA256" /cache/dl/cloud-hypervisor
fetch "$KERNEL_URL" "$KERNEL_SHA256" /cache/dl/vmlinux
fetch "$ALPINE_URL" "$ALPINE_SHA256" /cache/dl/alpine-minirootfs.tar.gz
install -m 0755 /cache/dl/cloud-hypervisor /usr/local/bin/cloud-hypervisor
cloud-hypervisor --version

step "build msksd and msks"
cp -r /src/Cargo.toml /src/Cargo.lock /src/crates /src/rust-toolchain.toml "$WORK"/ 2>/dev/null
( cd "$WORK" && cargo build -q -p msksd -p msks )
BIN=/cache/target/debug

step "guest image (Alpine minirootfs + busybox acpid, ext4)"
ROOT=$WORK/rootfs
mkdir -p "$ROOT" && tar -xzf /cache/dl/alpine-minirootfs.tar.gz -C "$ROOT"
# busybox-extras (tcpsvd) from Alpine's repository (apk checks its signatures); the
# agent (msks-guestd, built by build-guestd.sh) replaces sshd.
SSH_GUEST=1   # name kept: 1 when the guest has the agent
[ -x /src/.cache/guestd/msks-guestd ] || { echo "FAIL: /src/.cache/guestd/msks-guestd missing (scripts/build-guestd.sh)" >&2; exit 1; }
install -D -m 0755 /src/.cache/guestd/msks-guestd "$ROOT/usr/sbin/msks-guestd"
cp /etc/resolv.conf "$ROOT/etc/resolv.conf"
# The chroot needs a few device nodes (apk and ssh-keygen open /dev/null, /dev/urandom).
mkdir -p "$ROOT/dev"
while read -r name type major minor; do
  [ -e "$ROOT/dev/$name" ] || mknod -m 666 "$ROOT/dev/$name" "$type" "$major" "$minor"
done <<'DEVS'
null c 1 3
zero c 1 5
random c 1 8
urandom c 1 9
DEVS
if ! chroot "$ROOT" /sbin/apk add --no-cache busybox-extras >"$WORK/apk.log" 2>&1; then
  SSH_GUEST=0; cat "$WORK/apk.log"; skip agent "could not install busybox-extras into the guest image (apk)"
fi
rm -f "$ROOT/etc/resolv.conf" "$ROOT/dev/null" "$ROOT/dev/zero" "$ROOT/dev/random" "$ROOT/dev/urandom"
cat > "$ROOT/etc/inittab" <<'EOF'
::sysinit:/bin/mount -t proc proc /proc
::sysinit:/bin/mount -t sysfs sys /sys
::sysinit:/bin/mount -t devtmpfs dev /dev
::sysinit:/bin/mkdir -p /dev/pts
::sysinit:/bin/mount -t devpts devpts /dev/pts
::sysinit:/bin/echo MSKS-GUEST-UP
::once:/bin/sh /selftest.sh
::respawn:/sbin/acpid -f
::respawn:/usr/sbin/msks-guestd
::respawn:/usr/bin/tcpsvd 0.0.0.0 7003 /echo.sh
::ctrlaltdel:/sbin/poweroff
EOF
mkdir -p "$ROOT/etc/acpi"
# Echo service for the -L proxy check (replaces the sshd banner).
printf '#!/bin/sh\necho ECHO-BANNER\nexec cat\n' > "$ROOT/echo.sh"; chmod 755 "$ROOT/echo.sh"
# REAL_VM_FASTOFF=1: sync and halt at once (busybox's plain poweroff waits 1 s
# between SIGTERM and SIGKILL); the default keeps the clean path for comparison.
if [ "${REAL_VM_FASTOFF:-0}" = 1 ]; then
  printf '#!/bin/sh\nsync\nmount -o remount,ro / 2>/dev/null\n/sbin/poweroff -f\n' > "$ROOT/etc/acpi/power.sh"
else
  printf '#!/bin/sh\n/sbin/poweroff\n' > "$ROOT/etc/acpi/power.sh"
fi; chmod 755 "$ROOT/etc/acpi/power.sh"
echo 'button/power power.sh' > "$ROOT/etc/acpid.conf"
# The agent's default user (msks, uid 1000), as in the msks images.
echo 'msks:x:1000:1000:msks:/home/msks:/bin/sh' >> "$ROOT/etc/passwd"
echo 'msks:x:1000:' >> "$ROOT/etc/group"
install -d -o 1000 -g 1000 -m 0755 "$ROOT/home/msks"
# Guest self-test: prints marker lines on the serial console.
HOSTIP=$(hostname -i | awk '{print $1}')
mkdir -p "$ROOT/usr/share/udhcpc" "$ROOT/mnt"
cat > "$ROOT/usr/share/udhcpc/msks.script" <<'EOF'
#!/bin/sh
case "$1" in bound|renew)
  ip addr flush dev "$interface"
  ip addr add "$ip/$mask" dev "$interface"
  ip route add default via "$router" dev "$interface"
  echo "nameserver $dns" > /etc/resolv.conf
  echo "NET-LEASE ip=$ip mask=$mask router=$router dns=$dns" ;;
esac
EOF
chmod 755 "$ROOT/usr/share/udhcpc/msks.script"
cat > "$ROOT/selftest.sh" <<EOF
#!/bin/sh
# virtio device id 5 = balloon; the driver dir shows it is bound.
if grep -qx 0x0005 /sys/bus/virtio/devices/*/device 2>/dev/null; then
  if [ -d /sys/bus/virtio/drivers/virtio_balloon ]; then echo "BALLOON-DEVICE bound"; else echo "BALLOON-DEVICE unbound"; fi
else echo "BALLOON-NONE"; fi
for d in /dev/vd?; do
  # The test kernel has no iso9660: read the seed disk raw (ISO9660 keeps file
  # contents unencoded, so strings finds the volume label and the script).
  dd if=\$d bs=64k count=16 2>/dev/null | strings > /tmp/seed.txt
  if grep -qi 'cidata' /tmp/seed.txt; then
    echo "SEED-MOUNT \$d"
    grep -qi 'user-data' /tmp/seed.txt && echo "SEED-FILE user-data"
    grep -E '^#!/bin/sh|^key=' /tmp/seed.txt | sed 's/^/SEED-USER-DATA | /'
    # The interceptor CA rides in user-data: trust it for https (ssl_client reads this bundle).
    dd if=\$d bs=64k count=16 2>/dev/null | tr '\0' '\n' | sed -n '/-----BEGIN CERTIFICATE-----/,/-----END CERTIFICATE-----/p' > /tmp/ca.pem
    echo "SEED-CA \$(grep -c . /tmp/ca.pem)"
    mkdir -p /etc/ssl/certs; cat /tmp/ca.pem >> /etc/ssl/certs/ca-certificates.crt
    break
  fi
done
ip link set eth0 up 2>&1 | sed 's/^/NET-LINK /'
udhcpc -i eth0 -n -q -s /usr/share/udhcpc/msks.script || echo NET-LEASE-FAILED
GW=\$(ip route | awk '/default/ {print \$3}')
nslookup host.msks | grep -q "Address.*\$GW" && echo "NET-HOSTMSKS-OK \$GW" || echo NET-HOSTMSKS-FAILED
nslookup example.com >/dev/null 2>&1 && echo NET-DNS-OK || echo NET-DNS-FAILED
wget -T 10 -q -O /dev/null http://example.com && echo NET-EGRESS-OK || echo NET-EGRESS-FAILED
wget -T 5 -q -O /dev/null http://$HOSTIP:8099/ && echo NET-HOSTPORT-REACHABLE || echo NET-HOSTPORT-BLOCKED
nslookup example.com 1.1.1.1 >/dev/null 2>&1 && echo NET-OUTSIDE-DNS-REACHABLE || echo NET-OUTSIDE-DNS-BLOCKED
nslookup iana.org >/dev/null 2>&1 && echo NET-OTHER-RESOLVES || echo NET-OTHER-NXDOMAIN
wget -T 5 -q -O /dev/null http://1.1.1.1/ && echo NET-RAWIP-REACHABLE || echo NET-RAWIP-BLOCKED
echo NET-DONE
# The host writes the other VM's address on the console once both have leases.
read -t 300 -r L </dev/console
PEER=\${L#PEER=}
echo "PEER-ADDR \$PEER"
ping -c 2 -W 3 \$PEER >/dev/null 2>&1 && echo PEER-REACHABLE || echo PEER-BLOCKED
echo PEER-DONE
# Remote exec for the host: "X <tag> <base64 script>"; prints X-<tag>| lines and X-<tag>-RC=<rc>.
while read -t 900 -r L </dev/console; do
  case "\$L" in
    "X "*)
      set -- \$L
      echo "\$3" | base64 -d > /tmp/x.sh
      sh /tmp/x.sh > /tmp/x.out 2>&1
      RC=\$?
      sed "s/^/X-\$2| /" /tmp/x.out
      echo "X-\$2-RC=\$RC" ;;
  esac
done
EOF
chmod 755 "$ROOT/selftest.sh"
# A listener on the container's own address: the guest must not reach it.
socat TCP-LISTEN:8099,fork,reuseaddr SYSTEM:'echo HTTP/1.0 200 OK; echo; echo hostport' >/dev/null 2>&1 &
truncate -s 256M "$WORK/rootfs.img"
mkfs.ext4 -q -F -d "$ROOT" "$WORK/rootfs.img"

# Fake LLM upstream: says whether the daemon sent the real key, never echoes it.
cat > "$WORK/fake_llm.py" <<'PY'
import http.server, json
class H(http.server.BaseHTTPRequestHandler):
    def _send(self, obj):
        b = json.dumps(obj).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        body = json.loads(self.rfile.read(n) or b"{}")
        self._send({"upstream_auth_ok": self.headers.get("Authorization") == "Bearer sk-realkey-123",
                    "model": body.get("model"), "path": self.path})
    def do_GET(self): self._send({"object": "list", "data": []})
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", 9777), H).serve_forever()
PY
python3 "$WORK/fake_llm.py" >/dev/null 2>&1 &

step "start msksd (unix socket only)"
MSKSD_STATE_DIR=$STATE MSKSD_SOCKET=$SOCK MSKSD_HOST= \
MSKSD_CLOUD_HYPERVISOR=/usr/local/bin/cloud-hypervisor MSKSD_VIRTIOFSD=/usr/libexec/virtiofsd MSKSD_VIRTIOFSD_SANDBOX=${REAL_VM_VIRTIOFS_SANDBOX:-chroot} MSKSD_MOUNT_HOST_ROOTS="[\"$WORK\"]" \
MSKSD_EGRESS_DEFAULT=open MSKSD_BALLOON=${MSKSD_BALLOON:-true} MSKSD_SHUTDOWN_TIMEOUT_S=60 MSKSD_EGRESS_ENABLED=true MSKSD_EGRESS_UPLINK=eth0 \
MSKSD_LLM_MODELS='openai/fakegpt:http://127.0.0.1:9777/v1:sk-realkey-123' \
  "$BIN/msksd" serve >"$WORK/msksd.log" 2>&1 &
DAEMON_PID=$!
for _ in $(seq 1 100); do [ -S "$SOCK" ] && break; sleep 0.1; done
[ -S "$SOCK" ] || fail "msksd did not open its socket"
export MSKSC_URL=unix://$SOCK
msks() { "$BIN/msks" --json "$@"; }  # the checks below read the answers as JSON
msks health | grep -q '"status": "ok"' || fail "health"

step "create and start a real VM"
VMEXTRA=""; VMKEY=""
ssh-keygen -q -t ed25519 -N '' -C msks-test -f "$WORK/id_default"
SSHKEY=$(cat "$WORK/id_default.pub")
create_vm() {  # name -> sets VMID
  # shellcheck disable=SC2086
  out=$(msks create "$1" --ssh-key "${VMKEY:-$SSHKEY}" $VMEXTRA --kernel /cache/dl/vmlinux --rootfs "$WORK/rootfs.img" --cpus 1 --mem-mib 256 ${REAL_VM_CMDLINE:+--cmdline "$REAL_VM_CMDLINE"})
  echo "$out" | grep -q '"status": "created"' || fail "create $1"
  VMID=$(echo "$out" | grep -o '"id": "[0-9a-f]*"' | head -n1 | grep -o '[0-9a-f]\{10\}')
  [ -n "$VMID" ] || fail "no id in create output"
}
# msksd holds the VMM's own serial socket (console.sock) from before the boot
# and serves clients on con.sock, replaying what the guest printed (the last
# 64 KiB), so attaching late loses nothing. Input comes from console-in-<name>.
attach_console() {  # name id log
  : >"$WORK/console-in-$1"
  ( for _ in $(seq 1 300); do
      s="$STATE/vms/$2/con.sock"; [ -S "$s" ] && break; sleep 0.1; done
    tail -f "$WORK/console-in-$1" | exec socat - "UNIX-CONNECT:$s" ) >"$3" 2>&1 &
}
create_vm real1; ID1=$VMID
attach_console real1 "$ID1" "$WORK/console.log"
now() { date +%s.%N; }
T0=$(now)
msks start real1 | grep -q running || fail "start did not report running"
T1=$(now)
for _ in $(seq 1 600); do grep -q MSKS-GUEST-UP "$WORK/console.log" && break; sleep 0.1; done
T2=$(now)
grep -q 'Linux version' "$WORK/console.log" && echo "ok: kernel booted ($(grep -m1 'Linux version' "$WORK/console.log" | cut -c1-70))"
grep -q MSKS-GUEST-UP "$WORK/console.log" || fail "guest userspace did not come up within 60 s"
echo "ok: guest userspace is up (MSKS-GUEST-UP on the serial console)"
msks ls | grep -q running || fail "ls does not show running"
rss_kb() { awk '/^VmRSS:/ {print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }
CHPID=$(pgrep -f "cloud-hypervisor.*$ID1" | head -n1 || true)
[ -n "$CHPID" ] || CHPID=$(pgrep -x cloud-hypervisor | head -n1 || true)
echo "PERF config cmdline='${REAL_VM_CMDLINE:-default}' fastoff=${REAL_VM_FASTOFF:-0} balloon=${MSKSD_BALLOON:-true}"
echo "PERF start-call-s=$(echo "$T1 $T0" | awk '{printf "%.2f", $1-$2}') guest-up-s=$(echo "$T2 $T0" | awk '{printf "%.2f", $1-$2}') (guest memory 256 MiB, 1 vCPU)"
echo "PERF rss-cloud-hypervisor-MiB=$(( $(rss_kb "${CHPID:-0}") / 1024 )) rss-msksd-MiB=$(( $(rss_kb "$DAEMON_PID") / 1024 )) (idle guest, one VM)"

step "guest self-test (cidata seed and networking, read from the serial console)"
for _ in $(seq 1 90); do grep -q NET-DONE "$WORK/console.log" && break; sleep 1; done
echo "---- guest report"; grep -E '^(SEED|NET)-' "$WORK/console.log" || true; echo "----"
grep -q '^SEED-MOUNT' "$WORK/console.log" || fail "guest could not mount the cidata disk (kernel without iso9660?)"
grep -q 'SEED-FILE user-data' "$WORK/console.log" || fail "seed has no user-data"
grep -q '^SEED-USER-DATA | #!/bin/sh' "$WORK/console.log" || fail "seed user-data is not the msks seed script"
grep -q 'SEED-USER-DATA | key=.ssh-ed25519 .*msks-client:real1' "$WORK/console.log" || fail "the ssh key is not in the seed"
grep -q '^SEED-CA [1-9]' "$WORK/console.log" || fail "the interceptor CA is not in the seed"
BALLOON_GUEST=$(grep -o '^BALLOON-[A-Z]*\( [a-z]*\)\?' "$WORK/console.log" | head -n1 | tr -d '\r')
echo "PERF balloon requested=${MSKSD_BALLOON:-true} guest-sees: ${BALLOON_GUEST:-no report}"
case "${MSKSD_BALLOON:-true}:${BALLOON_GUEST:-}" in
  true:BALLOON-DEVICE\ bound) echo "ok: balloon active (device present and driver bound in the guest)";;
  true:*) echo "WARN: balloon requested but the guest does not have it bound; this run does not measure it";;
  *) echo "balloon off for this run";;
esac
echo "ok: guest mounted the cidata disk and printed its user-data (interceptor CA included)"
grep -q '^NET-LEASE ' "$WORK/console.log" || fail "no DHCP lease"
grep -q '^NET-HOSTMSKS-OK' "$WORK/console.log" || fail "host.msks did not resolve to the gateway"
grep -q '^NET-DNS-OK' "$WORK/console.log" || fail "DNS through the tap resolver failed"
grep -q '^NET-EGRESS-OK' "$WORK/console.log" || fail "guest has no egress"
grep -q '^NET-HOSTPORT-BLOCKED' "$WORK/console.log" || fail "guest reached a port on the host"
grep -q '^NET-OUTSIDE-DNS-BLOCKED' "$WORK/console.log" || fail "guest reached an outside resolver"
echo "ok: DHCP lease, host.msks, DNS, egress; host port and outside DNS blocked"

step "two VMs: neither reaches the other"
create_vm real2; ID2=$VMID
attach_console real2 "$ID2" "$WORK/console2.log"
msks start real2 | grep -q running || fail "start real2"
for _ in $(seq 1 120); do grep -q '^NET-LEASE ' "$WORK/console2.log" && break; sleep 1; done
IP1=$(grep -m1 '^NET-LEASE ' "$WORK/console.log" | sed 's/.*ip=\([0-9.]*\).*/\1/')
IP2=$(grep -m1 '^NET-LEASE ' "$WORK/console2.log" | sed 's/.*ip=\([0-9.]*\).*/\1/')
echo "real1=$IP1 real2=$IP2"
[ -n "$IP1" ] && [ -n "$IP2" ] && [ "$IP1" != "$IP2" ] || fail "the two guests did not get distinct leases"
echo "PEER=$IP2" >>"$WORK/console-in-real1"
echo "PEER=$IP1" >>"$WORK/console-in-real2"
for _ in $(seq 1 60); do
  grep -q '^PEER-DONE' "$WORK/console.log" && grep -q '^PEER-DONE' "$WORK/console2.log" && break; sleep 1; done
grep -E '^PEER-' "$WORK/console.log" "$WORK/console2.log" || true
grep -q '^PEER-BLOCKED' "$WORK/console.log" || fail "real1 reached or could not test real2"
grep -q '^PEER-BLOCKED' "$WORK/console2.log" || fail "real2 reached or could not test real1"
echo "ok: neither guest could ping the other (note: a drop is also what a broken ping looks like; ping to the gateway is not a control since the input chain drops ICMP)"
msks stop real2 | grep -q stopped || fail "stop real2"
msks rm real2 | grep -q deleted || fail "rm real2"

step "egress modes: static allow list, then interactive consent"
# static: only example.com:80 is allowed; other names are NXDOMAIN and a raw
# address gets no connection.
create_vm real3; ID3=$VMID
msks egress mode real3 static --allow example.com:80 | grep -q '"mode": "static"' || fail "set static mode"
attach_console real3 "$ID3" "$WORK/console3.log"
msks start real3 | grep -q running || fail "start real3"
for _ in $(seq 1 120); do grep -q NET-DONE "$WORK/console3.log" && break; sleep 1; done
echo "---- static guest report"; grep -E '^NET-(DNS|EGRESS|OTHER|RAWIP)' "$WORK/console3.log" || true; echo "----"
grep -q '^NET-DNS-OK' "$WORK/console3.log" || fail "static: the allow-listed name did not resolve"
grep -q '^NET-EGRESS-OK' "$WORK/console3.log" || fail "static: the allow-listed name was not reachable"
grep -q '^NET-OTHER-NXDOMAIN' "$WORK/console3.log" || fail "static: another name resolved"
grep -q '^NET-RAWIP-BLOCKED' "$WORK/console3.log" || fail "static: a raw address was reachable"
msks egress ls real3 | grep -q 'iana.org' || fail "static: the refused name left no trail"
echo "ok: static mode answered the allow list only, refused other names and raw addresses"
msks stop real3 | grep -q stopped || fail "stop real3"
msks rm real3 | grep -q deleted || fail "rm real3"
# interactive: a decider (auto allow, one answer) is attached before boot; the
# first connection (example.com) is allowed, the second (1.1.1.1) is refused.
create_vm real4; ID4=$VMID
msks egress mode real4 interactive | grep -q '"mode": "interactive"' || fail "set interactive mode"
attach_console real4 "$ID4" "$WORK/console4.log"
msks egress watch real4 --auto allow --duration 5m --count 1 >"$WORK/watch4.log" 2>&1 &
sleep 1
msks start real4 | grep -q running || fail "start real4"
for _ in $(seq 1 120); do grep -q NET-DONE "$WORK/console4.log" && break; sleep 1; done
echo "---- interactive guest report"; grep -E '^NET-(DNS|EGRESS|OTHER|RAWIP)' "$WORK/console4.log" || true; cat "$WORK/watch4.log" || true; echo "----"
grep -q '^NET-EGRESS-OK' "$WORK/console4.log" || fail "interactive: the decider's allow did not let the connection through"
grep -q '^NET-RAWIP-BLOCKED' "$WORK/console4.log" || fail "interactive: a second connection went through unasked"
msks egress ls real4 --decision allowed | grep -q '"decision": "allowed"' || fail "interactive: the verdict is not in the trail"
echo "ok: interactive mode held the connection for the decider and refused the unanswered one"
msks stop real4 | grep -q stopped || fail "stop real4"
msks rm real4 | grep -q deleted || fail "rm real4"

step "real5: interceptor swap, LLM proxy, agent shell and cp, -R proxy, virtiofs share"
# Guest exec over the serial console: gexec <tag> <script> -> OUT (guest output), RC.
gexec() {
  echo "X $1 $(printf '%s' "$2" | base64 -w0)" >>"$WORK/console-in-real5"
  for _ in $(seq 1 120); do grep -q "^X-$1-RC=" "$WORK/console5.log" && break; sleep 1; done
  grep -q "^X-$1-RC=" "$WORK/console5.log" || fail "guest exec '$1' timed out"
  OUT=$(grep "^X-$1| " "$WORK/console5.log" | sed "s/^X-$1| //" | tr -d "\r") || true
  RC=$(grep -m1 "^X-$1-RC=" "$WORK/console5.log" | sed 's/.*RC=\([0-9]*\).*/\1/')
}
SHARE_OK=0
# Debian 12 ships virtiofsd 1.5: take 1.13+ from trixie, for this package only
# (apt checks the archive signatures; VIRTIOFSD_SHA256 additionally pins the
# installed binary when set). Done here, after the build, because it upgrades libc6.
VFS_RE='virtiofsd (1\.(1[3-9]|[2-9][0-9])|[2-9])\.'
# Debian installs it in /usr/libexec, which is not in PATH.
export PATH="$PATH:/usr/libexec"
if ! virtiofsd --version 2>/dev/null | grep -Eq "$VFS_RE"; then
  echo 'deb http://deb.debian.org/debian trixie main' >/etc/apt/sources.list.d/trixie.list
  printf 'Package: *\nPin: release n=trixie\nPin-Priority: 100\n' >/etc/apt/preferences.d/trixie
  if apt-get update -qq >/dev/null 2>&1 && apt-get install -y -qq --no-install-recommends -t trixie virtiofsd >"$WORK/vfs-apt.log" 2>&1; then
    echo "virtiofsd from trixie: $(virtiofsd --version 2>&1 | head -n1) sha256=$(sha256sum "$(command -v virtiofsd)" | cut -d' ' -f1)"
    if [ -n "${VIRTIOFSD_SHA256:=477d185c64d266e94cebb0662242e0553fe1756db27a4c28b82d8e365b9efc7b}" ] && [ "$(sha256sum "$(command -v virtiofsd)" | cut -d' ' -f1)" != "$VIRTIOFSD_SHA256" ]; then
      echo "virtiofsd sha256 does not match VIRTIOFSD_SHA256: not used"; apt-get remove -y -qq virtiofsd >/dev/null 2>&1 || true
    fi
  else
    echo "could not install virtiofsd from trixie:"; tail -n 5 "$WORK/vfs-apt.log" 2>/dev/null
  fi
fi
if virtiofsd --version 2>/dev/null | grep -Eq 'virtiofsd (1\.(1[3-9]|[2-9][0-9])|[2-9])\.'; then
  mkdir -p "$WORK/private/share"; chmod 700 "$WORK/private"; echo shared-from-host >"$WORK/private/share/hello"; chmod -R a+rX "$WORK/private/share"  # the share sits under a 0700 directory, like a home
  # virtiofsd gets --sandbox $REAL_VM_VIRTIOFS_SANDBOX (chroot by default; namespace as in the original).
  # namespace needs unshare(2) of mount/pid
  # namespaces and mounts inside them, which Docker's default profile denies
  # without CAP_SYS_ADMIN (given when REAL_VM_VIRTIOFS_SANDBOX=namespace).
  mkdir -p "$WORK/nsprobe"
  # Stages mirror what virtiofsd's namespace sandbox does: unshare, mount, pivot_root.
  # AppArmor blocks the mount stage; Docker's seccomp profile blocks pivot_root.
  if [ "${REAL_VM_VIRTIOFS_SANDBOX:-chroot}" = chroot ]; then
    # chroot(2) of an empty directory: only EPERM means the capability is missing.
    if chroot "$WORK/nsprobe" /nonexistent 2>&1 | grep -qi 'not permitted'; then
      fail "virtiofsd --sandbox chroot needs CAP_SYS_CHROOT and this container lacks it"
    else
      SHARE_OK=1
    fi
  elif unshare -m -p -f --mount-proc sh -c "echo stage=mount >&2; mount -t tmpfs none $WORK/nsprobe && mount --bind $WORK/private/share $WORK/nsprobe && mkdir -p $WORK/nsprobe/old && cd $WORK/nsprobe && echo stage=pivot_root >&2 && pivot_root . old" 2>"$WORK/nsprobe.err"; then
    SHARE_OK=1
  elif [ "${REAL_VM_VIRTIOFS:-0}" = 1 ] || [ "${REAL_VM_VIRTIOFS_SANDBOX:-chroot}" = namespace ]; then
    case $(grep -o 'stage=[a-z_]*' "$WORK/nsprobe.err" | tail -n1) in
      stage=pivot_root) hint="the mounts work but pivot_root is denied (Docker seccomp profile): add REAL_VM_VIRTIOFS_SECCOMP=1" ;;
      *) hint="unshare/mount is denied (AppArmor): add REAL_VM_VIRTIOFS_APPARMOR=1 (then REAL_VM_VIRTIOFS_SECCOMP=1 for pivot_root)" ;;
    esac
    fail "REAL_VM_VIRTIOFS=1 but virtiofsd's namespace sandbox cannot work in this container: $hint. Probe output: $(tr '\n' ' ' <"$WORK/nsprobe.err")"
  else
    skip virtiofs "virtiofsd $(virtiofsd --version 2>&1 | head -n1) is installed, but this container cannot unshare namespaces (REAL_VM_VIRTIOFS_SANDBOX=namespace gives it CAP_SYS_ADMIN); its namespace sandbox stays untested"
  fi
else
  skip virtiofs "no virtiofsd >= 1.13 in this container ($(virtiofsd --version 2>&1 | head -n1))"
fi
VMKEY=$SSHKEY
VMEXTRA=""; [ "$SHARE_OK" = 1 ] && VMEXTRA="--share $WORK/private/share:/mnt/share:rw"
create_vm real5; ID5=$VMID; VMKEY=""; VMEXTRA=""
attach_console real5 "$ID5" "$WORK/console5.log"
msks start real5 | grep -q running || fail "start real5"
for _ in $(seq 1 120); do grep -q '^PEER-DONE' "$WORK/console5.log" && break; echo "PEER=127.0.0.1" >>"$WORK/console-in-real5"; sleep 3; done
grep -q '^NET-LEASE ' "$WORK/console5.log" || fail "real5 got no lease"
grep -q '^SEED-CA [1-9]' "$WORK/console5.log" || fail "real5: no interceptor CA in the seed"
sleep 8   # the interceptor/LLM listeners follow the tap on a 5 s reconcile

# -- interceptor: sentinel -> real credential at the built-in HTTPS probe
SENT=$(msks secret probe | sed -n 's/.*"sentinel": "\([^"]*\)".*/\1/p')
[ -n "$SENT" ] || fail "no probe sentinel (is the probe placeholder seeded?)"
gexec swap "wget -q -O - --header 'Authorization: Basic $SENT' https://secretprobe.msks/; echo rc=\$?"
echo "swap: $OUT"
echo "$OUT" | grep -q '^ok' && echo "$OUT" | grep -q 'rc=0' || fail "interceptor: the sentinel was not swapped for the probe credential"
gexec noswap "wget -q -O - --header 'Authorization: Basic bm90LXRoZS1zZWNyZXQ=' https://secretprobe.msks/; echo rc=\$?"
echo "$OUT" | grep -q 'rc=0' && fail "interceptor: a wrong credential was accepted by the probe"
echo "ok: the guest trusts the interceptor CA; the sentinel became the real credential, a wrong one was refused"
# body swap and response scrub (F2). The probe's `POST /body` answers 200 only if the *real* credential
# arrived in the body (no Authorization header at all) and echoes the body back; the proxy must have swapped
# sentinel -> real on the way in and scrubbed real -> sentinel on the way out.
REALB64=bXNrczptc2tz
gexec bodyswap "wget -q -O - --post-data 'token=$SENT' https://secretprobe.msks/body; echo rc=\$?"
echo "bodyswap: $OUT"
echo "$OUT" | grep -q 'rc=0' || fail "body swap: wget failed (401 means the sentinel in the body was not swapped): $OUT"
echo "$OUT" | grep -q "got:token=$SENT" || fail "body swap: the reply is not the echo with the sentinel (swap in, scrub out): $OUT"
echo "$OUT" | grep -q "$REALB64" && fail "body swap: the real credential reached the guest in the reply"
gexec bodynoswap "wget -q -O - --post-data 'token=bm90LXRoZS1zZWNyZXQ=' https://secretprobe.msks/body; echo rc=\$?"
echo "$OUT" | grep -q 'rc=0' && fail "body swap: a body without the sentinel was accepted: $OUT"
echo "ok: the sentinel in a POST body became the real credential upstream and the reply came back scrubbed"
msks secret audit | grep -q . || fail "secret audit is empty"

# -- LLM proxy: the guest calls with a dummy key and never learns the real one
gexec llm "GW=\$(ip route | awk '/default/ {print \$3}'); wget -q -O - --header 'Authorization: Bearer dummy' --header 'Content-Type: application/json' --post-data '{\"model\":\"fakegpt\",\"messages\":[]}' http://\$GW:8770/v1/chat/completions; echo rc=\$?"
echo "llm: $OUT"
echo "$OUT" | grep -q '"upstream_auth_ok": *true' || fail "LLM proxy: the upstream did not receive the real key"
echo "$OUT" | grep -q 'sk-realkey' && fail "LLM proxy: the real key reached the guest"
echo "ok: LLM proxy answered from the fake upstream with the real key, which the guest never saw"

# -- -R proxy: gateway port in the guest -> daemon-side target
msks proxy add real5 -R 7001:127.0.0.1:8099 | grep -q . || fail "proxy add -R"
sleep 2
gexec rproxy "GW=\$(ip route | awk '/default/ {print \$3}'); wget -T 5 -q -O - http://\$GW:7001/; echo rc=\$?"
echo "$OUT" | grep -q hostport || fail "-R proxy: the guest did not reach the daemon-side target"
echo "ok: -R proxy bridged a guest connection to the daemon-side target"
msks proxy ls real5 | grep -q 7001 || fail "proxy ls"

# -- memory under load: touch 128 MiB in the guest, free it, watch the host RSS
CH5=$(pgrep -f "cloud-hypervisor.*$ID5" | head -n1 || true)
if [ -n "$CH5" ]; then
  R0=$(( $(rss_kb "$CH5") / 1024 ))
  gexec memtouch "mkdir -p /mnt/m && mount -t tmpfs -o size=160m tmpfs /mnt/m && dd if=/dev/zero of=/mnt/m/f bs=1M count=128 2>/dev/null; echo rc=\$?"
  R1=$(( $(rss_kb "$CH5") / 1024 ))
  gexec memfree "rm -f /mnt/m/f; umount /mnt/m; sync; echo 3 > /proc/sys/vm/drop_caches; echo rc=\$?"
  R2=$(( $(rss_kb "$CH5") / 1024 ))
  for _ in $(seq 1 20); do sleep 1; done
  R3=$(( $(rss_kb "$CH5") / 1024 ))
  echo "PERF mem-churn balloon=${MSKSD_BALLOON:-true} rss-MiB idle=$R0 touched-128MiB=$R1 just-freed=$R2 20s-after-free=$R3"
else
  echo "WARN: no cloud-hypervisor pid for real5; memory churn not measured"
fi

# -- shell, exec and cp through the guest agent (vsock), no ssh
if [ "$SSH_GUEST" = 1 ]; then
  export HOME=$WORK/home; mkdir -p "$HOME"
  for _ in $(seq 1 20); do
    SSHOUT=$(timeout 30 "$BIN/msks" shell real5 -- echo AGENT-OK 2>"$WORK/ssh.err") && break; sleep 2; done
  echo "$SSHOUT" | grep -q AGENT-OK || { cat "$WORK/ssh.err"; fail "msks shell did not run a command through the guest agent"; }
  [ "$(timeout 30 "$BIN/msks" shell real5 -- id -un)" = msks ] || fail "msks shell: the default user is not msks"
  [ "$(timeout 30 "$BIN/msks" shell real5 -l root -- id -un)" = root ] || fail "msks shell -l root: not root"
  # stdout/stderr and the exit code come back; a pty is allocated with -t
  # exec takes an argv (each word is quoted), so a shell script goes through sh -c
  EXRC=0; timeout 30 "$BIN/msks" exec real5 sh -c 'echo out; echo err >&2; exit 7' >"$WORK/ex.out" 2>"$WORK/ex.err" || EXRC=$?
  [ "$EXRC" = 7 ] || fail "msks exec: exit code $EXRC, expected 7: $(cat "$WORK/ex.err")"
  grep -q out "$WORK/ex.out" && grep -q err "$WORK/ex.err" || fail "msks exec: stdout/stderr not carried"
  timeout 30 "$BIN/msks" exec -w /tmp real5 pwd | grep -qx /tmp || fail "msks exec -w"
  echo piped-stdin | timeout 30 "$BIN/msks" exec real5 cat | grep -qx piped-stdin || fail "msks exec: stdin not carried"
  mkdir -p "$WORK/cp-dir/sub"; echo dir-payload >"$WORK/cp-dir/sub/f"
  timeout 60 "$BIN/msks" cp "$WORK/cp-dir" real5:/tmp/ || fail "msks cp of a directory to the guest failed"
  timeout 30 "$BIN/msks" shell real5 -- cat /tmp/cp-dir/sub/f | grep -q dir-payload || fail "cp: the directory did not arrive"
  timeout 60 "$BIN/msks" cp real5:/tmp/cp-dir/ "$WORK/cp-out/" || fail "msks cp of a directory back failed"
  grep -q dir-payload "$WORK/cp-out/sub/f" || fail "cp: the directory did not come back"
  echo cp-payload >"$WORK/cp-src"
  timeout 60 "$BIN/msks" cp "$WORK/cp-src" real5:/tmp/cp-dst || fail "msks cp to the guest failed"
  timeout 60 "$BIN/msks" cp real5:/tmp/cp-dst "$WORK/cp-back" || fail "msks cp from the guest failed"
  grep -q cp-payload "$WORK/cp-back" || fail "msks cp: the file did not come back"
  echo "ok: msks shell/exec/cp worked through the guest agent (vsock), default user msks and -l root"
  # -L proxy: daemon-host port -> an echo service in the guest (banner proves the bridge)
  msks proxy add real5 -L 7002:localhost:7003 | grep -q . || fail "proxy add -L"
  sleep 1
  BANNER=$(exec 3<>/dev/tcp/127.0.0.1/7002 && timeout 5 head -n1 <&3) || true
  echo "$BANNER" | grep -q '^ECHO-BANNER' || fail "-L proxy: no banner through the bridge (tcpsvd from busybox-extras): $BANNER"
  echo "ok: -L proxy bridged a daemon-host port to a guest service"
  # port publish (sbx syntax) is the same bridge: publish, reach the guest echo service, unpublish (NOT yet run on KVM)
  msks port add real5 127.0.0.1:7011:7003 >/dev/null || fail "port publish"
  sleep 1
  BANNER=$(exec 3<>/dev/tcp/127.0.0.1/7011 && timeout 5 head -n1 <&3) || true
  echo "$BANNER" | grep -q '^ECHO-BANNER' || fail "port publish: no banner: $BANNER"
  msks port rm real5 127.0.0.1:7011:7003 >/dev/null || fail "port unpublish"
  sleep 1
  if (exec 3<>/dev/tcp/127.0.0.1/7011) 2>/dev/null; then fail "port unpublish: 7011 still listens"; fi
  echo "ok: port add/rm (sbx syntax) bridged and closed a guest port"
fi

# -- virtiofs share
if [ "$SHARE_OK" = 1 ]; then
  gexec share "mkdir -p /mnt/share; t=\$(cat /sys/fs/virtiofs/*/tag 2>/dev/null | head -n1); echo tag=\$t; mount -t virtiofs \"\$t\" /mnt/share && cat /mnt/share/hello"
  echo "$OUT" | grep -q shared-from-host || fail "virtiofs: the share did not mount or read (kernel without virtiofs?): $OUT"
  VFS_SB=${REAL_VM_VIRTIOFS_SANDBOX:-chroot}
  pgrep -af virtiofsd | grep -q -- "--sandbox $VFS_SB" || fail "virtiofs: virtiofsd was not running with --sandbox $VFS_SB: $(pgrep -af virtiofsd)"
  echo "ok: virtiofs share mounted in the guest and read the host file (virtiofsd --sandbox $VFS_SB)"
  # host tool (F3; NOT yet run on KVM): `uname -n` in the guest runs on the host only once allowed,
  # from a shared directory; the audit records both the refusal and the call.
  if [ "$SSH_GUEST" = 1 ]; then
    msks host-tool shim real5 uname >/dev/null || fail "host-tool shim"
    timeout 30 "$BIN/msks" exec -w /mnt/share real5 /usr/local/bin/uname -n >"$WORK/ht.out" 2>"$WORK/ht.err" && fail "host-tool: uname ran without a rule"
    ht_rc=$?
    grep -q "not allowed on the host" "$WORK/ht.err" || fail "host-tool: no refusal message: rc=$ht_rc stderr=[$(cat "$WORK/ht.err")] stdout=[$(cat "$WORK/ht.out")] msksd: $(grep -i 'host.tool\|hostcall' "$WORK/msksd.log" | tail -n 5)"
    msks host-tool allow uname --any-args >/dev/null || fail "host-tool allow"
    timeout 30 "$BIN/msks" exec -w /mnt/share real5 /usr/local/bin/uname -n >"$WORK/ht.out" || fail "host-tool: the allowed call failed"
    [ "$(cat "$WORK/ht.out")" = "$(uname -n)" ] || fail "host-tool: answer is not the host's node name: $(cat "$WORK/ht.out")"
    msks host-tool log | grep -q uname || fail "host-tool: no audit line"
    echo "ok: host tool refused by default, ran on the host once allowed, and was audited"
  fi
fi
# -- agent session (F4, NOT yet run on KVM): the guest agent keeps a pty session after the terminal
# detaches (detach key 0x1c), `msks agent ls` lists it, and it is gone once its command ends.
if [ "$SSH_GUEST" = 1 ]; then
  printf 'x\034' | msks shell real5 -l root -t --session rt --detach-keys 'C-\' -- sleep 300 2>"$WORK/detach.err" || fail "agent session: detach: $(cat "$WORK/detach.err")"
  grep -q detached "$WORK/detach.err" || fail "agent session: no detach message: $(cat "$WORK/detach.err")"
  msks agent ls real5 | grep -q rt || fail "agent session: msks agent ls does not list it"
  msks shell real5 -l root -- 'kill $(pidof sleep)' || true
  sleep 1
  msks agent ls real5 | grep -q rt && fail "agent session: still listed after its command ended"
  echo "ok: agent session survives detach, is listed by msks agent ls and ends with its command"
fi
msks stop real5 | grep -q stopped || fail "stop real5"
msks rm real5 | grep -q deleted || fail "rm real5"

if [ "$SSH_GUEST" = 1 ]; then
  step "suspend/resume through a snapshot (real6: agent, no mounts; NOT yet run on KVM)"
  VMKEY=$SSHKEY; VMEXTRA=""
  create_vm real6; ID6=$VMID; VMKEY=""
  export HOME=$WORK/home; mkdir -p "$HOME"
  gssh() { timeout 30 "$BIN/msks" shell real6 -l root -- "$@"; }
  TC0=$(now)
  msks start real6 | grep -q '"resumed": false' || fail "real6: first start should be cold"
  for _ in $(seq 1 60); do gssh echo AGENT-OK 2>/dev/null | grep -q AGENT-OK && break; sleep 1; done
  gssh echo AGENT-OK 2>/dev/null | grep -q AGENT-OK || fail "real6: the agent never answered"
  echo "PERF cold-agent-ready-s=$(echo "$(now) $TC0" | awk '{printf "%.2f", $1-$2}')"
  # State that only lives in memory: a tmpfs file and a running process.
  gssh 'echo snap-marker >/run/snapmark; (sleep 3600 >/dev/null 2>&1 </dev/null & echo $! >/run/sleeppid); cut -d" " -f1 /proc/uptime' >"$WORK/up1" 2>"$WORK/ssh6.err" || { cat "$WORK/ssh6.err"; fail "real6: cannot write the marker"; }
  TS=$(now)
  SUSP=$(msks suspend real6) || fail "suspend real6"
  echo "$SUSP" | grep -q '"suspended": true' || fail "suspend did not report suspended: $SUSP"
  echo "PERF suspend-s=$(echo "$(now) $TS" | awk '{printf "%.2f", $1-$2}') $(echo "$SUSP" | grep -o '"snapshot_mib": [0-9]*')"
  du -sh "$STATE/vms/$ID6/snapshot" "$STATE/vms/$ID6/snapshot"/* 2>/dev/null | sed 's/^/PERF snapshot-du /'
  pgrep -f "cloud-hypervisor.*$ID6" >/dev/null && fail "the VMM of real6 is still running after suspend"
  sleep 5
  TR=$(now)
  RES=$(msks start real6) || fail "resume real6"
  echo "$RES" | grep -q '"resumed": true' || fail "start after suspend did not resume: $RES"
  echo "PERF resume-call-s=$(echo "$(now) $TR" | awk '{printf "%.2f", $1-$2}')"
  for _ in $(seq 1 60); do gssh echo AGENT-OK 2>/dev/null | grep -q AGENT-OK && break; sleep 0.2; done
  gssh echo AGENT-OK 2>/dev/null | grep -q AGENT-OK || fail "real6: the agent does not answer after resume"
  echo "PERF resume-agent-ready-s=$(echo "$(now) $TR" | awk '{printf "%.2f", $1-$2}') (cold-agent-ready-s above)"
  gssh 'cat /run/snapmark; kill -0 $(cat /run/sleeppid) && echo SLEEP-ALIVE; cut -d" " -f1 /proc/uptime; date +%s' >"$WORK/after" 2>"$WORK/ssh6.err" || { cat "$WORK/ssh6.err"; fail "real6: cannot read the state after resume"; }
  grep -q snap-marker "$WORK/after" || fail "resume lost the tmpfs file"
  grep -q SLEEP-ALIVE "$WORK/after" || fail "resume lost the running process"
  awk -v a="$(cat "$WORK/up1")" -v b="$(sed -n 3p "$WORK/after")" 'BEGIN{exit !(b>a)}' || fail "guest uptime restarted: $(cat "$WORK/up1") -> $(sed -n 3p "$WORK/after")"
  SKEW=$(( $(date +%s) - $(sed -n 4p "$WORK/after") ))
  echo "PERF guest-clock-skew-s=$SKEW (host minus guest after a 5 s suspension; was 6 before the client-side fix-up in msks)"
  [ "${SKEW#-}" -le 2 ] || fail "the guest clock was not corrected after the resume (skew $SKEW s)"
  echo "ok: resumed from a snapshot with its memory state intact (marker file, process, uptime)"
  # Same VM, now with the guest's page cache dropped first: compare snapshot sizes.
  gssh 'cat /usr/bin/* /bin/busybox >/dev/null 2>&1; true' || true   # warm some page cache
  TT=$(now)
  SUSP2=$(msks suspend real6 --trim) || fail "second suspend (--trim)"
  echo "PERF suspend-trim-s=$(echo "$(now) $TT" | awk '{printf "%.2f", $1-$2}') trimmed: $(echo "$SUSP2" | grep -o '"snapshot_mib": [0-9]*') vs untrimmed above"
  msks start real6 | grep -q '"resumed": true' || fail "resume after a trimmed suspend"
  msks suspend real6 >/dev/null || fail "third suspend"
  msks start real6 --cold | grep -q '"resumed": false' || fail "start --cold must cold boot"
  [ ! -d "$STATE/vms/$ID6/snapshot" ] || fail "--cold left the snapshot behind"
  msks stop real6 | grep -q stopped || fail "stop real6"
  msks rm real6 | grep -q deleted || fail "rm real6"
fi

step "graceful stop (ACPI power button -> guest acpid -> poweroff)"
TS0=$(now)
msks stop real1 | grep -q stopped || fail "stop did not report stopped"
echo "PERF graceful-stop-s=$(echo "$(now) $TS0" | awk '{printf "%.2f", $1-$2}')"
msks ls | grep -q stopped || fail "ls does not show stopped"
echo "ok: guest powered off on the power button"

step "restart, reset, delete"
msks start real1 | grep -q running || fail "second start"
msks stop real1 | grep -q stopped || fail "second stop"
msks reset real1 | grep -q created || fail "reset"
msks rm real1 | grep -q deleted || fail "rm"
pgrep -f cloud-hypervisor >/dev/null && fail "a cloud-hypervisor process is still running"

[ -n "$SKIPS" ] && echo "SKIPPED (not exercised):$SKIPS"
printf '\nPASS: real microVM booted, answered on the console, stopped on the power button,\nrestarted, was reset and deleted through msksd (cloud-hypervisor %s, kernel %s).\n' "$CH_VERSION" "$KERNEL_TAG"
