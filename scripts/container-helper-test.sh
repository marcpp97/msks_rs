#!/bin/bash
# The privileged path of host shares, as root inside a container: build
# virtiofsd-as, install it setuid-root (root:msksd 4750) and check what it does
# to the process that ends up as virtiofsd. No KVM, no host changes.
#
#   scripts/container-helper-test.sh
#
# A fake "virtiofsd" at the helper's fixed path reports its own uid, gids,
# capabilities, no_new_privs, open fds, environment and argv.
set -euo pipefail

RUST_IMAGE=${RUST_IMAGE:-rust:1-bookworm}

if [ "${1:-}" != "--inner" ]; then
  repo=$(cd "$(dirname "$0")/.." && pwd)
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  mkdir -p "$cache"
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  exec docker run --rm --init --memory 3g -v "$repo":/src:ro -v "$cache":/cache \
    -e RUSTUP_TOOLCHAIN=stable "$RUST_IMAGE" bash /src/scripts/container-helper-test.sh --inner
fi

export DEBIAN_FRONTEND=noninteractive
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target-helper
export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
fails=0
ok() { echo "ok: $*"; }
bad() { echo "FAIL: $*"; fails=$((fails + 1)); }
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends python3 >/dev/null

echo "== build virtiofsd-as against the fake virtiofsd path"
mkdir -p /usr/libexec
cat >/usr/libexec/virtiofsd <<'EOF'
#!/usr/bin/python3 -S
# Not a shell: nothing here opens extra fds or adds PWD/_ to the environment.
import os, sys
out = ["uid=%d euid=%d gid=%d groups=[%s]" % (os.getuid(), os.geteuid(), os.getgid(), " ".join(map(str, os.getgroups())))]
for l in open("/proc/self/status"):
    if l.split(":")[0] in ("Uid", "Gid", "Groups", "CapInh", "CapPrm", "CapEff", "CapBnd", "NoNewPrivs"):
        out.append(l.rstrip("\n"))
fds = [int(f) for f in os.listdir("/proc/self/fd")]  # includes the listing's own fd, closed by now
fds = sorted(f for f in fds if os.path.exists("/proc/self/fd/%d" % f))
out.append("fds=" + " ".join(map(str, fds)))
# Python itself may add LC_CTYPE (locale coercion): not the helper's doing.
out.append("env=" + " ".join("%s=%s" % kv for kv in os.environ.items() if kv[0] != "LC_CTYPE") + " ")
out.append("argv=" + " ".join(sys.argv[1:]))
open("/tmp/fake.out", "w").write("\n".join(out) + "\n")
os.chmod("/tmp/fake.out", 0o644)
EOF
chmod 755 /usr/libexec/virtiofsd
cd /tmp && rm -rf src && mkdir src && cp -a /src/Cargo.toml /src/Cargo.lock /src/crates src/ 2>/dev/null || true
cd /tmp/src
VIRTIOFSD_PATH=/usr/libexec/virtiofsd timeout 900 cargo build -q -p virtiofsd-as
HELPER=$CARGO_TARGET_DIR/debug/virtiofsd-as

echo "== accounts and install"
getent group msksd >/dev/null || groupadd -r msksd
id msksd >/dev/null 2>&1 || useradd -r -g msksd -d /var/lib/msksd -s /bin/sh msksd
id alice >/dev/null 2>&1 || useradd -u 5000 -m -s /bin/sh alice
install -o root -g msksd -m 4750 "$HELPER" /usr/local/bin/virtiofsd-as
ls -l /usr/local/bin/virtiofsd-as
[ "$(/usr/local/bin/virtiofsd-as --print-target)" = /usr/libexec/virtiofsd ] && ok "--print-target" || bad "--print-target"

# Run the helper as `msksd` with a listening unix socket on fd 3 (or other fds).
launch() { # <fdmode> <helper args...>
  local mode=$1; shift
  rm -f /tmp/fake.out
  python3 /tmp/runas.py msksd python3 /tmp/launch.py "$mode" "$@"
}
cat >/tmp/runas.py <<'PY'
# runas.py <user> <cmd...>: drop to the user the way a plain login would
# (groups, then all three gids, then all three uids), then exec.
import os, pwd, sys
pw = pwd.getpwnam(sys.argv[1])
os.initgroups(pw.pw_name, pw.pw_gid)
os.setresgid(pw.pw_gid, pw.pw_gid, pw.pw_gid)
os.setresuid(pw.pw_uid, pw.pw_uid, pw.pw_uid)
os.execvp(sys.argv[2], sys.argv[2:])
PY
cat >/tmp/launch.py <<'PY'
import os, socket, sys
mode = sys.argv[1]
args = sys.argv[2:]
s = socket.socket(socket.AF_UNIX); s.bind("/tmp/h-%d.sock" % os.getpid()); s.listen(1)
if mode == "sock3":
    os.dup2(s.fileno(), 3); os.set_inheritable(3, True)
elif mode == "sock7":
    os.dup2(s.fileno(), 7); os.dup2(s.fileno(), 5)  # 5 is a stray, must be closed
    os.set_inheritable(7, True); os.set_inheritable(5, True)
elif mode == "file3":
    os.dup2(os.open("/dev/null", os.O_RDONLY), 3); os.set_inheritable(3, True)
os.execv("/usr/local/bin/virtiofsd-as", ["virtiofsd-as"] + args)
PY
chmod 644 /tmp/launch.py /tmp/runas.py

echo "== a normal launch as uid 5000"
launch sock3 5000 --fd 3 -- --socket-path=/tmp/x.sock --shared-dir=/home/alice --sandbox=none && rc=0 || rc=$?
echo "exit=$rc"; cat /tmp/fake.out 2>/dev/null || true
[ -f /tmp/fake.out ] || bad "the target virtiofsd did not run"
grep -q '^uid=5000 euid=5000 gid=5000 groups=\[\]$' /tmp/fake.out && ok "uid, gid and no supplementary groups" || bad "ids/groups: $(head -n1 /tmp/fake.out)"
grep -q '^Groups:\s*$' /tmp/fake.out && ok "no supplementary groups" || bad "supplementary groups left"
grep -q '^CapEff:\s*0000000000000000' /tmp/fake.out && grep -q '^CapBnd:\s*0000000000000000' /tmp/fake.out && grep -q '^CapPrm:\s*0000000000000000' /tmp/fake.out && ok "capabilities dropped (eff, prm, bnd)" || bad "capabilities remain"
grep -q '^NoNewPrivs:\s*1' /tmp/fake.out && ok "no_new_privs" || bad "no_new_privs not set"
grep -Eq '^fds=0 1 2 3( 10)? *$' /tmp/fake.out && ok "only fds 0-3 cross the exec" || bad "fds: $(grep '^fds=' /tmp/fake.out)"
grep -q '^env=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin *$' /tmp/fake.out && ok "clean environment" || bad "environment: $(grep '^env=' /tmp/fake.out)"
grep -q '^argv=--socket-path=/tmp/x.sock --shared-dir=/home/alice --sandbox=none' /tmp/fake.out && ok "argv passed through" || bad "argv"

echo "== a higher fd: strays are closed"
launch sock7 5000 --fd 7 -- --x >/dev/null 2>&1 && rc=0 || rc=$?
grep -Eq '^fds=0 1 2 7( 10)? *$' /tmp/fake.out 2>/dev/null && ok "fd 7 only (fd 5 stray closed)" || bad "fds with fd 7: $(grep '^fds=' /tmp/fake.out 2>/dev/null)"

echo "== refusals"
refused() { # <label> <fdmode> <args...>
  local label=$1; shift
  launch "$@" >/tmp/ref.out 2>&1 && rc=0 || rc=$?
  if [ "$rc" != 0 ] && [ ! -f /tmp/fake.out ] && grep -q '^virtiofsd-as: ' /tmp/ref.out; then ok "refused: $label ($(head -n1 /tmp/ref.out | cut -c1-70))"; else bad "NOT refused: $label (rc=$rc)"; fi
}
refused "fd below 3" sock3 5000 --fd 2 -- --x
refused "fd that is not a socket" file3 5000 --fd 3 -- --x
refused "non-numeric uid" sock3 alice --fd 3 -- --x
refused "signed uid" sock3 +5000 --fd 3 -- --x
refused "uid out of range" sock3 99999999999 --fd 3 -- --x
refused "missing argv" sock3 5000 --fd 3 --
refused "fd that is not open" sock3 5000 --fd 9 -- --x

echo "== not callable by an account outside the msksd group"
rm -f /tmp/fake.out
echo "binary: $(stat -c '%A %U:%G' /usr/local/bin/virtiofsd-as)"
python3 /tmp/runas.py alice sh -c 'echo "alice: $(id)"; grep -E "^(Uid|Gid|Groups|CapEff):" /proc/self/status'
[ "$(stat -c %a /usr/local/bin/virtiofsd-as)" = 4750 ] && ok "mode 4750" || bad "mode is not 4750"
python3 /tmp/runas.py alice /usr/local/bin/virtiofsd-as 5000 --fd 3 -- --x >/tmp/ref.out 2>&1 && rc=0 || rc=$?
cat /tmp/ref.out
if [ "$rc" != 0 ] && [ ! -f /tmp/fake.out ] && grep -qi 'permission denied' /tmp/ref.out; then ok "alice cannot execute the helper (permission denied)"; else bad "alice was not refused by the file mode (rc=$rc)"; fi

echo
if [ "$fails" = 0 ]; then echo "PASS: virtiofsd-as as root in a container"; else echo "FAIL: $fails check(s)"; exit 1; fi
