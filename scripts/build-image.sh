#!/bin/bash
# Build a workspace image from a recipe in images/<name>/.
#
#   scripts/build-image.sh base          # -> .cache/images/workspace-alpine-base-3.22.tar.zst
#   scripts/build-image.sh dev
#
# Runs in a Debian container (needs Docker and network; no KVM). Inside, it is
# root, so chroot and apk work. Recipe files:
#   meta      NAME, VERSION, DESCRIPTION
#   packages  one Alpine package per line
#   post.sh   optional, runs in the chroot after the packages
# images/common/ is copied over every rootfs (init, DHCP, seed, ACPI).
#
# Not part of the daemon's tests. Unverified on a real run until someone
# executes it with Docker; see PLAN-RUST.md (phase 12).
set -euo pipefail

ALPINE_BRANCH=v3.22
ALPINE_URL=https://dl-cdn.alpinelinux.org/alpine/$ALPINE_BRANCH/releases/x86_64/alpine-minirootfs-3.22.8-x86_64.tar.gz
ALPINE_SHA256=2d7f46af9b7e86ad64ebeba3fe9b75b62dd5b259e708afb2ab21268f627696e5
CMDLINE_DEFAULT='console=ttyS0 root=/dev/vda rw rootfstype=ext4'

if [ "${1:-}" != "--inner" ]; then
  recipe=${1:?usage: scripts/build-image.sh <recipe: base|dev>}
  repo=$(cd "$(dirname "$0")/.." && pwd)
  [ -f "$repo/images/$recipe/meta" ] || { echo "no recipe images/$recipe" >&2; exit 2; }
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  out=${IMAGE_OUT:-$repo/.cache/images}
  mkdir -p "$out"
  exec docker run --rm --memory 4g \
    -e IMAGE_CMDLINE="${IMAGE_CMDLINE:-}" \
    -v "$repo":/src:ro -v "$out":/out \
    debian:12-slim bash /src/scripts/build-image.sh --inner "$recipe"
fi

# ---- container side ---------------------------------------------------------
recipe=$2
R=/src/images/$recipe
. "$R/meta"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends e2fsprogs curl ca-certificates zstd tar >/dev/null

W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
ROOT=$W/rootfs
mkdir -p "$ROOT"

echo "== fetch Alpine minirootfs"
curl -fsSL "$ALPINE_URL" -o "$W/mini.tar.gz"
echo "$ALPINE_SHA256  $W/mini.tar.gz" | sha256sum -c - >/dev/null
tar -xzf "$W/mini.tar.gz" -C "$ROOT"

echo "== install packages ($(grep -vc '^#' "$R/packages") listed)"
cp /etc/resolv.conf "$ROOT/etc/resolv.conf"
mkdir -p "$ROOT/dev" "$ROOT/proc"
while read -r name type major minor; do
  [ -e "$ROOT/dev/$name" ] || mknod -m 666 "$ROOT/dev/$name" "$type" "$major" "$minor"
done <<'DEVS'
null c 1 3
zero c 1 5
random c 1 8
urandom c 1 9
DEVS
mount -t proc proc "$ROOT/proc" 2>/dev/null || true
# shellcheck disable=SC2046
chroot "$ROOT" /sbin/apk add --no-cache $(grep -v '^#' "$R/packages" | tr '\n' ' ')

echo "== common overlay"
cp -a /src/images/common/. "$ROOT/"
chown -R 0:0 "$ROOT/etc" "$ROOT/usr/share/udhcpc"
chmod 440 "$ROOT/etc/sudoers.d/wheel"
echo "== guest agent"
G=/src/.cache/guestd/msks-guestd
[ -x "$G" ] || { echo "no guest agent at .cache/guestd/msks-guestd; run scripts/build-guestd.sh first" >&2; exit 1; }
install -m 755 "$G" "$ROOT/usr/sbin/msks-guestd"
sed -i 's/^#\?PasswordAuthentication.*/PasswordAuthentication no/; s/^#\?PermitRootLogin.*/PermitRootLogin prohibit-password/' "$ROOT/etc/ssh/sshd_config"
grep -q '^HostKey ' "$ROOT/etc/ssh/sshd_config" || echo 'HostKey /etc/ssh/ssh_host_ed25519_key' >> "$ROOT/etc/ssh/sshd_config"
rm -f "$ROOT"/etc/ssh/ssh_host_*_key "$ROOT"/etc/ssh/ssh_host_*_key.pub
# root has no password; only keys get in. The serial shell is the console.
chroot "$ROOT" /bin/sh -c 'passwd -d root >/dev/null 2>&1 || true'
# The seed plants keys for `msks` and installs into /home/msks (the contract).
chroot "$ROOT" /bin/sh -c 'grep -q "^wheel:" /etc/group || addgroup -S wheel; addgroup -g 1000 msks; adduser -D -u 1000 -G msks -s /bin/sh msks; addgroup msks wheel'
# sshd refuses locked ("!") accounts even for keys; "*" is no password, not locked.
sed -i 's/^\(msks:\)[^:]*:/\1*:/' "$ROOT/etc/shadow"
mkdir -p "$ROOT/etc/skel" "$ROOT/home" "$ROOT/var/lib/msks" "$ROOT/var/lib/cloud/scripts/per-boot"

if [ -f "$R/post.sh" ]; then
  echo "== post.sh"
  cp "$R/post.sh" "$ROOT/post.sh"
  chroot "$ROOT" /bin/sh /post.sh
  rm -f "$ROOT/post.sh"
fi

echo "== kernel and initrd"
KVER=$(ls "$ROOT/lib/modules" | head -n1)
cp "$ROOT/boot/vmlinuz-virt" "$W/vmlinuz"
CFG=$ROOT/boot/config-virt
if [ -f "$CFG" ] && grep -q '^CONFIG_VIRTIO_BLK=y' "$CFG" && grep -q '^CONFIG_EXT4_FS=y' "$CFG"; then
  echo "kernel has virtio-blk and ext4 built in: empty initramfs (faster boot)"
  : | chroot "$ROOT" /bin/busybox cpio -o -H newc | gzip -1 > "$W/initrd"
else
  echo "kernel needs modules to find the root: building a small initramfs"
  chroot "$ROOT" mkinitfs -o /boot/initramfs-msks -F "base ext4 virtio" "$KVER"
  [ -s "$ROOT/boot/initramfs-msks" ] || { echo "mkinitfs produced nothing" >&2; exit 1; }
  chroot "$ROOT" sh -c "zcat /boot/initramfs-msks | /bin/busybox cpio -t 2>/dev/null" > "$W/initrd.list" || true
  grep -q 'virtio_blk' "$W/initrd.list" || { echo "initramfs lacks virtio_blk" >&2; exit 1; }
  grep -q 'ext4' "$W/initrd.list" || { echo "initramfs lacks ext4" >&2; exit 1; }
  cp "$ROOT/boot/initramfs-msks" "$W/initrd"
fi
# The image carries the kernel in boot/; the guest does not need its own copy.
rm -f "$ROOT"/boot/vmlinuz-* "$ROOT"/boot/initramfs-* "$ROOT"/boot/System.map-* "$ROOT"/boot/config-*

echo "== clean up"
umount "$ROOT/proc" 2>/dev/null || true
rm -rf "$ROOT"/var/cache/apk/* "$ROOT"/root/.npm "$ROOT"/tmp/* "$ROOT/etc/resolv.conf"
rm -f "$ROOT"/dev/null "$ROOT"/dev/zero "$ROOT"/dev/random "$ROOT"/dev/urandom

echo "== ext4 rootfs"
USED_MB=$(du -sm "$ROOT" | cut -f1)
SIZE_MB=$(( USED_MB + USED_MB / 4 + 64 ))
mkdir -p "$W/layer/boot" "$W/layer/disk"
truncate -s "${SIZE_MB}M" "$W/layer/disk/rootfs.ext4"
mke2fs -q -t ext4 -L msks-root -m 0 -d "$ROOT" -F "$W/layer/disk/rootfs.ext4"
cp "$W/vmlinuz" "$W/layer/boot/vmlinuz"
cp "$W/initrd" "$W/layer/boot/initrd.img"

CMDLINE=${IMAGE_CMDLINE:-$CMDLINE_DEFAULT}
cat > "$W/layer/disk/image.json" <<EOF
{"schema": 2, "arch": "x86_64", "name": "$NAME", "version": "$VERSION",
 "description": "$DESCRIPTION", "cmdline": "$CMDLINE",
 "kernel_version": "$KVER", "kernel_format": "bzImage",
 "capabilities": {"provisioner": "script"}}
EOF

echo "== archive"
ID=$(sha256sum "$W/layer/disk/image.json" | cut -c1-64)
mkdir -p "$W/arc/$ID"
tar -C "$W/layer" -cf "$W/arc/$ID/layer.tar" boot disk
printf '[{"Layers":["%s/layer.tar"]}]' "$ID" > "$W/arc/manifest.json"
printf '{"%s":{"%s":"%s"}}' "$NAME" "$VERSION" "$ID" > "$W/arc/repositories"
OUT=/out/workspace-$NAME-$VERSION.tar
tar -C "$W/arc" -cf "$OUT" manifest.json repositories "$ID"
zstd -q -19 -T0 -f "$OUT" -o "$OUT.zst" && rm -f "$OUT" && OUT=$OUT.zst
echo "image: $OUT ($(du -m "$OUT" | cut -f1) MiB archive, rootfs ${SIZE_MB} MiB, kernel $KVER)"
echo "import:  msks image import $(basename "$OUT")"
