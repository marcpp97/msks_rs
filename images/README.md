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
