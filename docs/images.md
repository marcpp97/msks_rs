# Images

A workspace image is one archive file with a kernel, an initramfs, a rootfs
disk and a manifest (`disk/image.json`, schema 2). The format is the one of
the original [msks](https://mcdonc.github.io/msks/images/); msks-rs reads it
unchanged. A workspace boots the image's kernel directly and gets its own
copy-on-write overlay of the rootfs, so creating or cloning a workspace never
copies the base disk.

## Choosing an image

```
msks image pull --list                  # what the catalog offers
msks image pull [name[:version]]        # download, sha256 checked, register
msks image import <archive-or-URL>      # register (URL needs --sha256)
msks image ls                           # name, version, hash, default
msks image default <ref>                # used when create names none
msks create <name> --image alpine-dev   # newest version of that name
msks create <name> --image alpine-dev:3.22
msks create <name> --image <hash>       # pin the exact content
```

## Getting an image without Docker

`msks image pull` makes the daemon fetch a catalog (`images.json`) and then the
archive it names, and check the archive's sha256 against the catalog before
registering it. With no argument it pulls `alpine-base`.

- Default catalog: the `latest` release of `marcpp97/msks_rs`
  (`.../releases/latest/download/images.json`; the repository must be public).
- Another catalog: `msks image pull --catalog <URL>` or `MSKSD_IMAGE_CATALOG`
  in the daemon's environment.
- Publishing (repository owner): `scripts/publish-images.sh` builds `base` and
  `dev` (needs Docker), writes `images.json` with the sha256 and sizes, and
  prints the `gh release create` line that uploads them.

Until a release exists, `pull` answers 404: build with
`scripts/build-image.sh base` and `msks image import` the archive instead.

## Building the shipped recipes

`images/base` is the smallest image that meets the guest contract (Alpine,
busybox init, guest agent, sudo). `images/dev` adds git, gh, GNU grep, ripgrep,
curl, jq, bash, Node, Python (pip, uv), build tools, Docker and Claude Code.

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
  turns it off): memory a guest frees returns to the host, **if the image's
  kernel has the `virtio_balloon` driver** (module loaded at boot, or built in).
  The original's Debian image has `CONFIG_VIRTIO_BALLOON=m` but ships no module,
  so there the balloon does nothing; the daemon warns about it (`docs/usage.md`,
  «Balloon warning»). For testing, `VARIANT=balloon scripts/build-python-image.sh`
  builds that image with the module shipped and loaded at boot, as
  `debian-balloon:13.6` (the original's image is not changed).
- The page cache is never freed by the guest by itself, so our images run
  `/etc/msks/idle-reclaim`: every 30 s, if the CPU was at most 2% busy over
  the whole interval and the cache is over 32 MiB and has grown by 16 MiB
  since the last drop, it does `sync; echo 1 > /proc/sys/vm/drop_caches`, and
  the balloon hands those pages to the host. A guest doing any work is left
  alone. Off with `msks.dropcaches=0` on the kernel cmdline (`msks create
  --cmdline "… msks.dropcaches=0"`) or an empty `/etc/msks/no-idle-reclaim`.
  Only our Alpine images carry it; the original's Debian/Fedora/NixOS images do
  not. Host-side test: `scripts/idle-reclaim-test.sh`; in a real guest:
  `scripts/real-image-test.sh` (`REAL_IMAGE_RECLAIM=0` skips it).

These recipes have not been booted yet; see `PLAN-RUST.md` (phase 12) for
what has been verified.

## Build an image from a Msksfile

`msks template build -t mi-imagen[:version] [-f Msksfile]` makes an image without Docker:
a throwaway sandbox boots from the `FROM` image, runs the steps as root through the guest
agent, and its root disk is saved like `msks template save`. Then
`msks create NAME --image mi-imagen`.

```
# Msksfile
FROM alpine-base:3.22
RUN apk add --no-cache git ripgrep nodejs npm
COPY ./dotfiles/ /etc/profile.d/
ENV EDITOR=nano
AGENT claude
```

- `FROM image[:version]` (first, once), `RUN command`, `COPY src dst`, `ENV KEY=VALUE`,
  `AGENT name [key=value …]` (see below). `#` comments; `\` continues a line.
- `COPY` sources must sit inside the Msksfile's folder; `dst` is an absolute guest path
  (files arrive owned by root: `RUN chown` if needed). A trailing `/` copies the contents.
- `ENV` applies to the following `RUN`s and is kept in `/etc/profile.d/99-msks-env.sh`.
- The build sandbox uses the default network list (`balanced`: Alpine, npm, GitHub…).
  `--open-network` lets it reach any host; `--verbose` prints each step's output
  (otherwise only the last lines of a failing step).
- No layer cache: each build starts from the `FROM` image. A failed build removes its sandbox.
- `/home` is a separate disk mounted over the image's, so files copied under `/home` do not
  show up in a sandbox: put them in `/etc` (e.g. `/etc/profile.d/`).
- Verified on KVM (user, Fedora): `apk add`, `COPY`, `ENV` and a custom file in the saved image.
  Verified on KVM (agent, 20/12): `AGENT` and `--open-network` (building `examples/jcode`). Note: the root ext4 of an image keeps its own size (~1.2 GB for alpine-dev) even if the disk is bigger; `resize2fs` in a `RUN` grows it.

### Agents

msks has no list of agents: the image defines them. `AGENT name key=value …` writes
`/etc/msks/agents.d/name` and makes `name` the image's default agent (`/etc/msks/agent`).
`AGENT name` alone keeps the definition the base image already has (and fails if it has none).
Values with spaces go in quotes. The definition is a shell file; keys:

| key | meaning |
|---|---|
| `command` | what to run (required) |
| `auto` | flags that make it act without asking (default start; `MSKSC_AGENT_ASK=1` drops them) |
| `install` | shell that installs it when the command is missing; `msks_node` installs Node and npm first |
| `resume` | flags that continue the last conversation (`msks agent -c`) |
| `skills` | skills folder, relative to the home (`msks skills load`) |
| `mcp` | `claude`, `codex` or `gemini`: how MCP servers are registered; `none` (default) |
| `seed` | `claude` pre-accepts onboarding and trust; `none` (default) |

`msks agent WS` opens the default agent; `msks run NAME DIR` opens `NAME` (its definition must be in
the image: `alpine-dev` brings `claude`). `msks create|run --skills ro` mounts the skills store on a
folder given by `--skills-dir` (default `.claude/skills`). The install runs when the agent starts, so
with the default `balanced` network allow the new hosts first (`msks egress allow WS HOST`).
Examples ready to copy are in `examples/msksfile/agents.Msksfile`; only claude's are measured, the
rest are from each CLI's documentation.
