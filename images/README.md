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
| 256 MiB | `claude --version` aborts (Bun): the kernel refused a 256 MiB map (`__vm_enough_memory` in dmesg) under the default overcommit heuristic |
| 1024 MiB | everything works; idle RSS of cloud-hypervisor 140 MiB, 572 MiB with `dockerd` running |

The images now set `vm.overcommit_memory=1` at boot (`rc.sysinit`), which is
the usual setting for Bun, Node and the JVM in small guests. Whether 256 MiB
then suffices is not measured yet; run
`IMAGE_MEM_MIB=256 scripts/real-image-test.sh dev` (and 384, 512) to see.
Until then treat 1024 MiB as the tested minimum for `dev`. The daemon's
default workspace memory is 8192 MiB (range 64–32768, as in the original), so
a default workspace is well above this. `base` was tested at 256 MiB.
`dockerd` alone holds about 450 MiB of RSS once started, so size Docker
workspaces accordingly.
