# Images

Recipes for workspace images (see `docs/images.md`). Build with
`scripts/build-image.sh <recipe>`, boot and measure with
`scripts/real-image-test.sh <recipe>`.

| recipe | contents |
| --- | --- |
| `base` | Alpine, busybox init, sshd, rsync, sudo, acpid. Smallest image that meets the guest contract. |
| `dev` | `base` plus git, GNU grep, ripgrep, curl, jq, bash, Node, Python, build tools, Docker and Claude Code. |

`common/` is copied over every rootfs: the init (`/etc/inittab`,
`/etc/msks/rc.sysinit`), DHCP script, ACPI power button handler and a small
seed consumer (`/etc/msks/seed.sh`) that runs `#!` user-data. Cloud-config
parts are not supported (the image declares provisioner `script`, a msks-rs
extension; images from the original use `cloud-init`).

## Memory

Measured on `alpine-dev` (1 vCPU, balloon on):

| guest memory | result |
|---|---|
| 256 MiB, before the overcommit fix | `claude --version` aborts (Bun) |
| 256, 384, 512 MiB, with `vm.overcommit_memory=1` | `claude`, `gcc`, `dockerd` pass |
| 1024 MiB | passes; RSS 140 MiB idle, 572 MiB with `dockerd` |

The cause of the abort is in the guest's `dmesg`:
`__vm_enough_memory: comm: claude ... not enough memory`, and the images now
set `vm.overcommit_memory=1` at boot (`rc.sysinit`), the usual setting for Bun,
Node and the JVM in small guests. With it `claude`, `gcc` and `dockerd` pass at
256, 384 and 512 MiB (idle RSS of cloud-hypervisor 117/118/125 MiB). The
daemon's default workspace memory is 8192 MiB (range 64–32768, as in the
original), far above this.

After `dockerd` starts, the RSS of cloud-hypervisor grows to about the whole
guest memory (263/391/519 MiB) and does not come back. Probably page cache
from reading dockerd and containerd, which free page reporting does not give
back; this is not yet shown (the test now prints `free` in the guest and the
RSS after stopping docker and dropping the caches).
