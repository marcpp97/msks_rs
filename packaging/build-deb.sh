#!/usr/bin/env bash
# Build a .deb from the `dist` profile: packaging/build-deb.sh [outdir]
# Needs dpkg-deb. Output: <outdir>/msks_<version>_<arch>.deb (default: dist-out/).
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/dist-out}
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)
ARCH=$(dpkg --print-architecture)
cd "$ROOT"
PROFILE=${MSKS_PROFILE:-dist}   # release = quicker to build, a bit larger
if [ -z "${MSKS_PREBUILT:-}" ]; then
  CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} cargo build --profile "$PROFILE" -p msks -p msksd -p virtiofsd-as
fi
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
P=$T/pkg
install -d "$P/usr/bin" "$P/DEBIAN" "$P/usr/share/doc/msks"
for b in msks msksd virtiofsd-as; do install -m 0755 "target/$PROFILE/$b" "$P/usr/bin/$b"; done
install -m 0644 README.md LICENSE "$P/usr/share/doc/msks/"
cat > "$P/DEBIAN/control" <<CTL
Package: msks
Version: $VERSION
Section: admin
Priority: optional
Architecture: $ARCH
Depends: openssh-client, rsync, qemu-utils, nftables, iproute2, procps, curl, ca-certificates, genisoimage | xorriso | mkisofs
Recommends: virtiofsd, zstd
Maintainer: msks-rs contributors <noreply@example.invalid>
Description: AI workspaces as cloud-hypervisor microVMs (Rust rewrite of msks)
 A daemon that runs development sandboxes for AI agents as microVMs, with a
 network proxy that enforces policy and injects credentials, plus a CLI.
 Based on msks by Chris McDonough (MIT).
CTL
cat > "$P/DEBIAN/postinst" <<'SH'
#!/bin/sh
set -e
if [ "$1" = configure ]; then
  # Accounts, groups, sysctl, systemd unit, cloud-hypervisor. Packages are the
  # package manager's job here, hence --no-packages.
  /usr/bin/msksd setup --no-packages || echo "msks: setup did NOT finish (see the error above). Fix it and run 'sudo msksd setup --no-packages' again; check with 'msks doctor'." >&2
fi
SH
cat > "$P/DEBIAN/prerm" <<'SH'
#!/bin/sh
set -e
if [ "$1" = remove ]; then /usr/bin/msksd setup --uninstall || true; fi
SH
chmod 0755 "$P/DEBIAN/postinst" "$P/DEBIAN/prerm"
mkdir -p "$OUT"
dpkg-deb --root-owner-group --build "$P" "$OUT/msks_${VERSION}_${ARCH}.deb"
echo "$OUT/msks_${VERSION}_${ARCH}.deb"
