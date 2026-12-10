# Images

A workspace image is one archive file with a kernel, an initramfs, a rootfs
disk and a manifest (`disk/image.json`, schema 2). The format is the one of
the original [msks](https://mcdonc.github.io/msks/images/); msks-rs reads it
unchanged. A workspace boots the image's kernel directly and gets its own
copy-on-write overlay of the rootfs, so creating or cloning a workspace never
copies the base disk.

## Choosing an image

```
msks image import <archive-or-URL>      # register (URL needs --sha256)
msks image ls                           # name, version, hash, default
msks image default <ref>                # used when create names none
msks create <name> --image alpine-dev   # newest version of that name
msks create <name> --image alpine-dev:3.22
msks create <name> --image <hash>       # pin the exact content
```

## Building the shipped recipes

`images/base` is the smallest image that meets the guest contract (Alpine,
busybox init, sshd, rsync, sudo). `images/dev` adds git, GNU grep, ripgrep,
curl, jq, bash, Node, Python, build tools, Docker and Claude Code.

```
scripts/build-image.sh base     # needs Docker and network, not KVM
scripts/build-image.sh dev
scripts/real-image-test.sh base # needs KVM: boots it and prints PERF lines
```

Output goes to `.cache/images/`. A recipe is a directory with `meta`,
`packages` and an optional `post.sh`; `images/common/` is overlaid on every
rootfs.

## Differences from the original's images

- Alpine with busybox init instead of Debian/NixOS with systemd: faster boot
  and a much smaller idle footprint.
- The seed is consumed by a small shell script (`/etc/msks/seed.sh`), not
  cloud-init. It runs `#!` user-data (also inside a MIME multipart) once per
  instance id and the identity's per-boot script every boot. Cloud-config
  parts are skipped. Such images declare `"provisioner": "script"`, a msks-rs
  extension that the original's importer does not know.
- The free-page-reporting balloon is on by default (`MSKSD_BALLOON=false`
  turns it off): memory a guest frees returns to the host.

These recipes have not been booted yet; see `PLAN-RUST.md` (phase 12) for
what has been verified.
