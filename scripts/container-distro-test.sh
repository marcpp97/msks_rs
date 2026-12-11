#!/bin/bash
# Build and test msks on other distributions, inside a container (no KVM, no
# changes to the host). Needs Docker and network.
#
#   scripts/container-distro-test.sh fedora        # fedora:latest: build, tests, setup plan
#   scripts/container-distro-test.sh nix           # nixos/nix: evaluate the NixOS module
#   NIX_BUILD=1 scripts/container-distro-test.sh nix   # also build virtiofsd-as with Nix (slow)
#
# Fedora: crate by crate, one job, one test thread (the memory limits of the
# project), then `msksd setup --dry-run` and `--root` (staging tree) and
# `msksd doctor` to see the dnf paths. Nix: evaluation only, unless NIX_BUILD=1.
set -euo pipefail

which=${1:-}
case "$which" in
  fedora) image=${FEDORA_IMAGE:-fedora:latest} ;;
  nix) image=${NIX_IMAGE:-nixos/nix:latest} ;;
  *) echo "usage: $0 fedora|nix" >&2; exit 2 ;;
esac

if [ "${2:-}" != "--inner" ]; then
  repo=$(cd "$(dirname "$0")/.." && pwd)
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  mkdir -p "$cache"
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  exec docker run --rm --memory 4g -e NIX_BUILD="${NIX_BUILD:-0}" \
    -v "$repo":/src:ro -v "$cache":/cache "$image" bash /src/scripts/container-distro-test.sh "$which" --inner
fi

step() { printf '\n== %s\n' "$*"; }

if [ "$which" = fedora ]; then
  . /etc/os-release; echo "distribution: $PRETTY_NAME"
  step "packages (dnf)"
  dnf install -y -q gcc make git rust cargo iproute nftables qemu-img e2fsprogs genisoimage openssh-clients rsync procps-ng >/dev/null
  rustc --version
  minor=$(rustc --version | sed -n 's/^rustc 1\.\([0-9]*\)\..*/\1/p')
  if [ "${minor:-0}" -lt 85 ]; then
    echo "the distribution's rustc is older than 1.85 (edition 2024): taking rustup"
    curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null 2>&1
    . "$HOME/.cargo/env"; rustc --version
  fi
  export CARGO_HOME=/cache/cargo-fedora CARGO_TARGET_DIR=/cache/target-fedora
  export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  rm -rf /tmp/src && mkdir /tmp/src && cp -a /src/Cargo.toml /src/Cargo.lock /src/crates /tmp/src/ && cd /tmp/src
  fails=0
  for c in msks-core msks-store msks-images msks-age msks-net msks-vmm virtiofsd-as; do
    step "test $c"
    if timeout 1500 cargo test -q -p "$c" -- --test-threads=1 >"/tmp/$c.log" 2>&1; then echo "ok: $c"; else echo "FAIL: $c"; tail -n 25 "/tmp/$c.log"; fails=$((fails + 1)); fi
  done
  step "build the daemon, the client and the fake cloud-hypervisor"
  timeout 2400 cargo build -q -p msksd -p msks -p msks-testkit
  for c in msksd msks; do
    step "test $c"
    if timeout 2400 cargo test -q -p "$c" -- --test-threads=1 >"/tmp/$c.log" 2>&1; then echo "ok: $c"; else echo "FAIL: $c"; tail -n 25 "/tmp/$c.log"; fails=$((fails + 1)); fi
  done
  step "msksd setup on Fedora"
  M=$CARGO_TARGET_DIR/debug/msksd
  $M setup --dry-run 2>&1 | head -n 40 || true
  rm -rf /tmp/stage; $M setup --root /tmp/stage >/tmp/stage.log 2>&1 || true
  tail -n 8 /tmp/stage.log
  find /tmp/stage -type f 2>/dev/null | head -n 20
  [ -f /tmp/stage/etc/profile.d/msks-sbin.sh ] && echo "ok: Fedora PATH block staged" || { echo "FAIL: /etc/profile.d/msks-sbin.sh not staged"; fails=$((fails + 1)); }
  step "msksd doctor on Fedora (hints should name dnf)"
  $M doctor 2>&1 | head -n 25 || true
  echo; if [ "$fails" = 0 ]; then echo "PASS: msks builds and tests on $PRETTY_NAME"; else echo "FAIL: $fails item(s)"; exit 1; fi
else
  step "nixpkgs channel"
  nix-channel --add https://nixos.org/channels/nixos-unstable nixpkgs
  nix-channel --update 2>&1 | tail -n 2
  step "evaluate a NixOS system that imports dist/nixos/module.nix"
  cat >/tmp/conf.nix <<'EOF'
{ pkgs, ... }: {
  imports = [ /src/dist/nixos/module.nix ];
  services.msksd = { enable = true; package = pkgs.hello; uplink = "eth0"; users = [ "alice" ]; };
  users.users.alice = { isNormalUser = true; };
  boot.loader.grub.enable = false;
  fileSystems."/" = { device = "/dev/vda"; fsType = "ext4"; };
  system.stateVersion = "25.05";
}
EOF
  if nix-instantiate '<nixpkgs/nixos>' -A system -I nixos-config=/tmp/conf.nix 2>&1 | tail -n 15; then
    echo "evaluation finished (see above for errors)"
  fi
  if nix-instantiate '<nixpkgs/nixos>' -A system -I nixos-config=/tmp/conf.nix >/dev/null 2>&1; then
    echo "PASS: the NixOS module evaluates"
    nix-instantiate --eval --strict -E '(import <nixpkgs/nixos> { configuration = import /tmp/conf.nix; }).config.systemd.services.msksd.serviceConfig.ExecStart' 2>&1 | tail -n 3 || true
  else
    echo "FAIL: the NixOS module does not evaluate"; exit 1
  fi
  if [ "${NIX_BUILD:-0}" = 1 ]; then
    step "build virtiofsd-as with Nix (compiles Rust: slow)"
    rm -rf /tmp/srcnix && mkdir /tmp/srcnix && cp -a /src/Cargo.toml /src/Cargo.lock /src/crates /tmp/srcnix/
    nix-build -E 'with import <nixpkgs> {}; callPackage /src/dist/nixos/virtiofsd-as.nix { src = /tmp/srcnix; }' 2>&1 | tail -n 15
  fi
fi
