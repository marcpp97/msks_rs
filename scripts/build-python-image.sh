#!/usr/bin/env bash
# Builds the Debian workspace image of the Python msks, byte for byte as its own
# `msks-build-guest` does, inside a nixos/nix container (Docker, network needed).
#
#   IMAGE_OUT=/tmp/pyimage scripts/build-python-image.sh
#
# Result in $IMAGE_OUT: workspace-<name>-<version>.tar.zst (the archive both
# daemons import), image-archive-name, guest-manifest.json, SHA256SUMS.
#
# How the original builds it (reference/msks-python/nix/guest.nix, attr
# guest-x86_64, nixpkgs pinned to the rev in devenv.lock): fetch-and-pack.
# It downloads Debian 13's official genericcloud image and the matching generic
# kernel deb by URL+hash, builds the minimal initramfs, stages pi, herdr, Claude
# Code and Node, adds the msks overlay (systemd units, cloud-init config), packs
# an ext4 with mke2fs -d under fakeroot and wraps boot/ + disk/ in the
# containerDisk archive (zstd -12). There is no debootstrap shortcut with the
# same contract: the rootfs is the cloud image itself plus that overlay.
#
# Env (all optional):
#   IMAGE_OUT   output dir (default ./.cache/python-image)
#   PY_SRC      the original's tree (default reference/msks-python)
#   NIX_IMAGE   container image (default nixos/nix:latest)
#   ARCH        x86_64 (default) or aarch64
#   NIXPKGS_REV override the pinned nixpkgs rev
#   NIX_VOLUME  docker volume that caches /nix (default msks-nix-store)
#   VARIANT     unset: the original image, untouched. `balloon`: a TEST variant
#               with the virtio_balloon module shipped in the module tree and
#               loaded at boot (modules-load.d), under another name
#               (debian-balloon:13.6, archive workspace-debian-balloon-13.6.tar.zst;
#               default IMAGE_OUT ./.cache/python-image-balloon). The original's
#               image has CONFIG_VIRTIO_BALLOON=m but no module in its trimmed
#               tree, so the memory balloon cannot work there. reference/ is
#               read-only: the nix tree is copied to a temp dir and patched there.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
PY_SRC=${PY_SRC:-$here/reference/msks-python}
VARIANT=${VARIANT:-}
case "$VARIANT" in ""|balloon) ;; *) echo "VARIANT must be empty or balloon" >&2; exit 2 ;; esac
IMAGE_OUT=${IMAGE_OUT:-$here/.cache/python-image${VARIANT:+-$VARIANT}}
NIX_IMAGE=${NIX_IMAGE:-nixos/nix:latest}
ARCH=${ARCH:-x86_64}
NIX_VOLUME=${NIX_VOLUME:-msks-nix-store}
[ -f "$PY_SRC/nix/guest.nix" ] || { echo "missing $PY_SRC/nix/guest.nix (git clone https://github.com/mcdonc/msks reference/msks-python)" >&2; exit 1; }
if [ -z "${NIXPKGS_REV:-}" ]; then
  NIXPKGS_REV=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["nodes"]["nixpkgs"]["locked"]["rev"])' "$PY_SRC/devenv.lock")
fi
[ -n "$NIXPKGS_REV" ] || { echo "no nixpkgs rev" >&2; exit 1; }
case "$ARCH" in x86_64|aarch64) ;; *) echo "ARCH must be x86_64 or aarch64" >&2; exit 2 ;; esac
orig_rev=$(git -C "$PY_SRC" rev-parse HEAD 2>/dev/null || echo unknown)
mkdir -p "$IMAGE_OUT"
if [ "$VARIANT" = balloon ]; then
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  cp -r "$PY_SRC/nix" "$work/nix"
  python3 -I - "$work/nix" <<'PY'
import sys
d = sys.argv[1]
def patch(name, old, new):
    p = f"{d}/{name}"
    s = open(p).read()
    if s.count(old) != 1:
        sys.exit(f"VARIANT=balloon: expected exactly one match in {name} for {old!r}, found {s.count(old)} (the original changed?)")
    open(p, "w").write(s.replace(old, new))
# 1. the module goes into the shipped module tree (the modprobe closure of this list)
patch("guest-debian.nix", "          virtio_blk\n          button\n", "          virtio_blk\n          virtio_balloon\n          button\n")
# 2. and is loaded at boot
patch("guest-overlay.nix", "        > $out/etc/modules-load.d/msks-net.conf\n",
      "        > $out/etc/modules-load.d/msks-net.conf\n"
      "\n"
      "      # msks-rs test variant: free-page reporting needs the balloon driver.\n"
      "      printf '%s\\n' \\\n"
      "        '# The virtio-balloon driver (memory returns to the host).' \\\n"
      "        'virtio_balloon' \\\n"
      "        > $out/etc/modules-load.d/msks-balloon.conf\n")
# 3. another catalog name, so it never replaces the original's image
patch("guest-debian.nix", '  imageName = "debian";\n', '  imageName = "debian-balloon";\n')
PY
  PY_SRC=$work
fi
echo "nixpkgs $NIXPKGS_REV, guest-$ARCH${VARIANT:+, variant $VARIANT}, output $IMAGE_OUT"
echo "original at: $orig_rev"

docker run --rm --name msks-build-pyimage \
  -v "$PY_SRC:/src:ro" \
  -v "$NIX_VOLUME:/nix" \
  -v "$(realpath "$IMAGE_OUT"):/out" \
  -e NIXPKGS_REV="$NIXPKGS_REV" -e ARCH="$ARCH" -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  "$NIX_IMAGE" sh -euc '
    # The container has no nix sandbox (no privileges); the derivations are
    # fixed-output fetches plus pure packing, so this is how the original builds
    # on hosts without one too.
    out=$(nix-build --no-out-link --option sandbox false \
      -I "nixpkgs=https://github.com/NixOS/nixpkgs/archive/${NIXPKGS_REV}.tar.gz" \
      /src/nix/guest.nix -A "guest-${ARCH}")
    echo "built: $out"
    name=$(cat "$out/image-archive-name")
    cp -L "$out/$name" "$out/image-archive-name" "$out/guest-manifest.json" /out/
    cd /out && sha256sum "$name" >SHA256SUMS && chown "$HOST_UID:$HOST_GID" "$name" image-archive-name guest-manifest.json SHA256SUMS
    ls -l /out
  '
echo
echo "done: $(cat "$IMAGE_OUT/image-archive-name")"
echo "next: IMAGE=$IMAGE_OUT/$(cat "$IMAGE_OUT/image-archive-name") scripts/run.sh"
