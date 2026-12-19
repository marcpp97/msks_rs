# Images

Recipes for workspace images (see `docs/images.md`). Build with
`scripts/build-image.sh <recipe>`, boot and measure with
`scripts/real-image-test.sh <recipe>`.

| recipe | contents |
| --- | --- |
| `base` | Alpine, busybox init, guest agent (`msks-guestd`), sudo, acpid. Smallest image that meets the guest contract. No build tools, no Docker, no agent. |
| `dev` | The complete image (like sbx, Docker inside): `base` plus git, gh, GNU grep, ripgrep, curl, jq, bash, less, nano, strace, build tools (`build-base`), Docker (daemon off by default) and Claude Code (native binary). No Node or Python: Node is installed only during the build to fetch Claude Code and removed before the check. |
| `nixos` | NixOS with systemd, `msks-guestd`, sshd and a live nix: `sudo nixos-rebuild switch` works in the workspace. Built with Nix, not Docker: see [`nixos/README.md`](nixos/README.md). `--arg dev true` gives `nixos-dev`: the same plus the `dev` tools (no Docker) and Claude Code as the image's agent. |

Sizes (`.tar.zst` download / ext4 rootfs):

| recipe | download | rootfs | status |
| --- | --- | --- | --- |
| `base` | 51 MiB (53 128 657 B) | 118 MiB, 50 used | measured |
| `dev` | not measured | not measured | measured only before dropping Node and Python (eb2cb36): 358 MiB / 1445 MiB; the new one is smaller, by how much is unknown |
| `nixos` (`nixos-base`) | 479 MiB | auto + 1 GiB free, grows to the overlay | measured (13/12, nixos-mf) |
| `nixos` (`nixos-dev`) | 663 MiB (694 970 892 B) | auto + 1 GiB free, grows to the overlay | measured (13/12, nixos-mf) |

Enter a workspace in two ways: `msks agent <name>` opens the image's agent (`/etc/msks/agent`; `dev`: Claude Code) in its
home (without that file it only warns), `msks ssh <name>` gives a plain shell.

`common/` is copied over every rootfs: the init (`/etc/inittab`,
`/etc/msks/rc.sysinit`), DHCP script, ACPI power button handler and a small
seed consumer (`/etc/msks/seed.sh`) that runs `#!` user-data. Cloud-config
parts are not supported (the image declares provisioner `script`, a msks-rs
extension; images from the original use `cloud-init`).

## Login banner

`common/etc/profile.d/10-msks-logo.sh` prints the msks logo (a closed orange frame), the workspace name and the agent (from `/etc/msks/agent`) when an interactive shell opens on a terminal (`msks shell WS`). `20-msks-prompt.sh` sets a coloured prompt with the full path (`msks@ws:/home/msks$`; `NO_COLOR` drops the colour). `msks shell WS -- cmd`, `-T`, pipes and the agents do not show it. `~/.hushlogin` or `MSKS_NOLOGO=1` turns it off; `NO_COLOR` drops the colours. Images built from ours with `msks template build` inherit it.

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

**Heavy loads in 256 MiB (to confirm).** Measured at 4a92fa2: three parallel
`gcc -O2` in a 256 MiB guest: one gcc exited 1, MemAvailable bottomed at 17 MiB
of 217. The balloon is not the cause by construction: msksd creates it with
`size: 0` (it never inflates), `free_page_reporting` only hands *free* pages to
the host, and `deflate_on_oom` gives pages back under pressure. The guest simply
ran out of memory: with `overcommit_memory=1` and no swap the kernel grants
everything and then OOM-kills. Confirm with `dmesg | grep -i "out of memory"`
in the guest. Fix in the images: `/etc/msks/zram-swap` (started 10 s after boot, in the
background by `rc.sysinit`) makes a zram swap of half of RAM (compressed in
RAM, free until used); `msks.zram=0` on the cmdline turns it off. Host test:
`scripts/zram-swap-test.sh`; whether Alpine's `linux-virt` ships the `zram`
module and what it does to the 3-gcc load is **not measured** yet.

After `dockerd` starts, the RSS of cloud-hypervisor grows to about the whole
guest memory. Measured (a75a7c0): it is mostly page cache. At 512 MiB: 518 MiB
RSS with `dockerd` up (guest used 68, buff/cache 358), 186 after stopping it
and dropping the caches. At 256 MiB: 263, then only 237 (cause unknown, maybe
granularity of free page reporting). The balloon gives memory back once the
guest frees it; the kernel keeps clean page cache until it needs the memory.

Compile load (300 C files, two passes of sequential `gcc -O1`, 1 vCPU): 14 s,
RSS 187 MiB at 512 MiB and 237 at 256, settled the same, guest used ≈30 MiB.
Sequential gcc asks for very little memory, so this does **not** exercise the
balloon; a parallel build or a linker-heavy project would.

An idea, not enabled: a guest job that drops clean page cache when the guest
is idle (`echo 1 > /proc/sys/vm/drop_caches`). It would return the cache to the
host at the price of re-reading files. Changing what the guest does by default
needs the owner's approval.

**Memory that stays with the host after a load (b3c8cb7, dev, 256 MiB; measured by the coordinator).**
Idle after boot: CH RSS 114 MiB (guest used 33, free 176). After `dockerd` and a
compile: RSS 195-263 MiB while the guest again has ~181 MiB *available* and
used 36 (so the memory is free in the guest, not in use). Idle-reclaim (page
cache 77 → 2 MiB) moved RSS only 195 → 183. Reading, not verified: free page
reporting hands back blocks of at least `page_reporting_order` (the pageblock
order, 2 MiB on x86) and the free pages after a load are fragmented, so most
of them are never reported. Change made (untested in a VM): `idle-reclaim`
compacts memory once on the first idle interval after a busy one
(`MSKS_RECLAIM_COMPACT=0` disables it; host test `scripts/idle-reclaim-test.sh`).
Next candidate if that is not enough: lower `page_reporting.page_reporting_order`
on the kernel command line (more reports, more CPU; needs a measurement).
