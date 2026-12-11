#!/usr/bin/env bash
# One-command install of msks-rs on a Debian/Ubuntu/Fedora host:
#
#   packaging/install.sh                 # build (if needed), install, set up the service
#   packaging/install.sh --prefix /opt   # binaries under /opt/bin
#   packaging/install.sh --no-setup      # only copy the binaries
#   packaging/install.sh --uninstall     # stop the service, remove binaries (state is kept)
#
# It uses sudo for the root steps and tells you before each one. What `msksd
# setup` changes on the host (packages, accounts, groups, sysctl, systemd unit,
# cloud-hypervisor download) is printed by `msksd setup --dry-run`.
set -euo pipefail

PREFIX=/usr/local
SETUP=1
UNINSTALL=0
PROFILE=${MSKS_PROFILE:-release}   # `dist` = fat LTO, smaller and slower to build
while [ $# -gt 0 ]; do
  case $1 in
    --prefix) PREFIX=$2; shift ;;
    --no-setup) SETUP=0 ;;
    --uninstall) UNINSTALL=1 ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$PREFIX/bin
SUDO=""; [ "$(id -u)" = 0 ] || SUDO=sudo

if [ "$UNINSTALL" = 1 ]; then
  echo "== stopping the service and removing it (needs root)"
  $SUDO "$BIN/msksd" setup --uninstall || true
  $SUDO rm -f "$BIN/msks" "$BIN/msksd" "$BIN/virtiofsd-as"
  echo "kept: /var/lib/msksd (workspaces), the msksd account, /etc/msks"
  exit 0
fi

# Prebuilt binaries next to the script (a release tarball), else build here.
if [ -x "$ROOT/bin/msksd" ]; then
  SRC=$ROOT/bin
else
  SRC=$ROOT/target/$PROFILE
  if [ ! -x "$SRC/msksd" ] || [ ! -x "$SRC/msks" ]; then
    command -v cargo >/dev/null || { echo "cargo not found: install Rust (https://rustup.rs) or use a release tarball" >&2; exit 1; }
    echo "== building ($PROFILE profile, one job at a time to stay light on memory)"
    (cd "$ROOT" && CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} cargo build --profile "$PROFILE" -p msks -p msksd -p virtiofsd-as)
  fi
fi
[ -x "$SRC/msksd" ] || SRC=$ROOT/target/release

echo "== installing binaries into $BIN (needs root)"
$SUDO install -d "$BIN"
for b in msks msksd virtiofsd-as; do
  [ -x "$SRC/$b" ] && $SUDO install -m 0755 "$SRC/$b" "$BIN/$b"
done

if [ "$SETUP" = 1 ]; then
  echo "== host setup (needs root): msksd setup --user ${SUDO_USER:-$USER}"
  echo "   preview any time with: msksd setup --dry-run"
  $SUDO "$BIN/msksd" setup --user "${SUDO_USER:-$USER}"
  echo
  echo "Done. Log out and in (the msks and kvm groups), then:"
  echo "  msks doctor"
  echo "  msks image import <archive-or-url>   # see docs/images.md"
  echo "  msks run claude                       # an agent in its own microVM"
fi
