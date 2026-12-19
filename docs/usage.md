# Usage

## Install the daemon

On Debian/Ubuntu (Fedora supported; a NixOS module is in `dist/nixos/`, untested):

```
cargo build --release -p msks -p msksd -p virtiofsd-as   # all three: the helper is a separate crate
sudo target/release/msksd setup      # user, group, directories, systemd unit, virtiofsd-as helper
```

`msksd` needs `cloud-hypervisor` and `mkfs.ext4` on the host, plus KVM. `virtiofsd >= 1.13` is needed
only for shared folders. These binaries are not part of this repository.

Package dependencies (the `.deb` and rpm): `curl` and `ca-certificates` (setup
downloads cloud-hypervisor with curl, checked against a pinned sha256),
`nftables`. The qcow2 overlays and the seed ISO are written by
msksd itself (no `qemu-img`, no `mkisofs`). To keep the install small, install the `.deb` with
`apt install ./msks_*.deb --no-install-recommends` (the Recommend is
`virtiofsd`). Without systemd (a container) the postinst writes the
unit but starts nothing and says so; run `msksd serve` by hand.

## Client

The client talks to the unix socket by default (`/run/msks/msksd.sock`). For
TCP set `MSKSC_URL`, `MSKSC_TOKEN` and optionally `MSKSC_CAFILE`.
The client picks the ssh identity whose public half matches the key stored in the workspace (explicit `MSKSC_IDENTITY_FILE` first, then every key with a `.pub` under `~/.ssh` and `~/.config/msks`). If none matches, the error shows the fingerprint the workspace expects.
`msksd setup` adds the installing user to the `msks` group: `--user`, else `SUDO_USER`, else the logged-in (logind) session owners, else the only regular account. Package scripts run it as root with no `SUDO_USER`, hence the fallbacks. No new login, `newgrp` or reboot is needed: the socket (and `/run/msks`) is connectable by everyone, and the daemon authorizes each request by the caller's uid against `/etc/group`, so the membership applies on the next command. A user outside the group gets 401 "…not in the `msks` group". The `kvm` group is only for the `msksd` service account (the unit already has it).
Right after `systemctl restart msksd` the socket may not exist yet: with no `MSKSC_URL` the client retries for ~3 s trying both the user and the system socket, then names both in the error (permission denied → "session without the msks group?").
`MSKSC_IDENTITY_FILE` (or `identity_file` in `~/.config/msks/msks.yaml`) is your SSH/age
private key (secrets, ssh). With nothing configured the client uses, in order,
`~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` (each needs its `.pub`), then msks' own
`~/.config/msks/id_ed25519`. If none exists, the first `create` / `run` generates that
last one (ed25519, no passphrase, mode 0600) and says so. If the key picked has a
passphrase, ssh asks for it; load it once with `ssh-add <key>` or point `identity_file`
at a key without one.

After upgrading, `install.sh` / the packages restart `msksd` only when no microVM is
running (a restart stops them hard, `KillMode=mixed`); otherwise they say so and you run
`sudo systemctl restart msksd` yourself after stopping them. A client newer than the
daemon falls back to path imports and tells you to restart it.

```
msks image pull                 # the base image from the catalog (sha256 checked); or:
msks image import <archive>     # an archive or a URL with --sha256
msks create <name>              # new workspace
msks start <name>
msks ls                         # list; also: info, stop, reset, rename, clone, resize, rm
msks shell <name>                 # a shell in the workspace (guest agent over vsock, no ssh)
msks agent <name> [-a agent] [args]   # open the image's agent (dev: claude) or the one named with -a
msks cp ./f <name>:/dst         # copy in or out (docker cp style; trailing / = contents)
msks logs <name> [-n 50] [-f]   # what the guest printed on the console (saved; works after it stopped)
msks uninstall                  # remove what `msksd setup` added (asks first; --dry-run)
msks proxy ...                  # -R / -L port proxies
msks secret mint|ls|unlock|renew|revoke
msks egress ...                 # mode, allow list, decider
msks mount|umount               # share host folders (virtiofs)
msks tui                        # terminal UI
msks                            # full-screen view (TUI); same as `msks tui`
```

### The full-screen view

`msks` with no arguments (a terminal; piped it prints the help). Left: one
card per sandbox with state, CPU/RAM/disk gauges (green below 60 %, yellow
below 85 %, red above) and coloured buttons (stop yellow, start green,
exec blue, remove red). Right: a panel with tabs, `1`–`6` or `←/→`:

| Tab | What it shows |
|---|---|
| Resources (`1`) | CPU, RAM and disk charts over the last 5/15/30/60 min (`w` changes the window), with now/avg/peak. The daemon samples every 5 s and keeps an hour, so the charts are there when you open the view. |
| Processes (`2`) | Top processes inside the guest (CPU %, RSS), `s` sorts by CPU or memory, `r` refreshes. Read over the guest agent. |
| Disk (`3`) | What the workspace takes on your disk (root overlay, home volume, shared base image, snapshot), the guest's filesystems and its largest directories (`du`, two levels); `r` rescans. |
| Net Log, Net Rules, Folders (`4`–`6`) | As before. |

`o` opens the host overview: CPU, RAM and disk of the machine against what
the sandboxes use, host charts, and every sandbox ranked by CPU, RAM or disk
(`Tab` or `c`/`m`/`d` change the order, `Enter` opens one). The mouse works on
cards, buttons and tabs. `NO_COLOR` turns colours off (buttons turn to
reverse video); the 256-colour palette falls back to 16 colours when `TERM`
does not say 256 or truecolor. Needs 40×10; cards get a bar per metric from
32 rows.

Daemon side (not part of the original API): `GET /api/v1/stats/history[?id=]`
(host and per-workspace samples, `MSKSD_STATS_TICK_MS`),
`GET /api/v1/workspaces/{id}/usage/procs` and `…/usage/disk`.

Run `msks --help` and `msks <command> --help` for every flag.

### Output: tables, or JSON with `--json`

Commands print the daemon's answer as text: a list of records is a table
(`NAME`, `ID` and `STATUS` first, then the other fields), a single record is
`key  value` lines, an empty list prints nothing. On a terminal `ls`, `info`,
`image ls` and `proxy ls` show a compact view (a coloured dot per state: green running, yellow
changing, red failed, grey stopped; `msks --json info <name>` has everything); piped,
with `--json` or with `NO_COLOR` set they print the plain lines/tables (`ls` is `name status id`). `--json` (global, anywhere before the subcommand) prints
the answer as JSON instead, the form for scripts: `msks --json create …`,
`msks --json image import …`, `msks --json egress show w1`. `secret mint`/`ls`
also keep their own `--json`. `events` streams JSON lines either way. Set
`COLUMNS` on a terminal to wrap long cells to that width.

### Shells and commands: the guest agent, no ssh

`msks shell`, `exec`, `agent`, `run` and `cp` do not use ssh (nor rsync or tar). Each image
carries `msks-guestd`, which listens on a vsock port (cloud-hypervisor exposes
the guest's vsock as `<state>/vms/<id>/vsock.sock`); `msksd` bridges it to the
client over the `/workspaces/{id}/exec` websocket. No sshd, no keys, no
`known_hosts`, no network needed, and nothing to wait for besides the agent
itself (it starts in the first seconds of boot; the client waits up to 15 s on a
running workspace).

- `msks shell <name>`: a login shell as `msks` (a terminal when stdin is one, with
  resize). `msks shell <name> -- cmd args` runs one command; `-l user`, `-t` and
  `-T` are the only options kept (other ssh options are refused with a message).
- `msks cp ./f name:/dst` and `msks cp name:/src ./`: msks builds and unpacks the tar
  stream itself on both ends (the agent does the guest side as the chosen user,
  `user@name:/path`), like `docker cp`. A source ending in `/` copies its contents;
  `-L` follows symlinks. Nothing but the agent is needed in the guest, and no
  rsync on the host. Paths are refused if they climb out of the destination.
- Images of the original msks (Debian, cloud-init) carry no agent: they are not
  reachable by the shell commands until one is added to them (deferred).

Agents start in their automatic mode, with no permission prompts: `claude
--dangerously-skip-permissions`, `codex --dangerously-bypass-approvals-and-sandbox`,
`gemini --yolo`, `copilot --allow-all-tools` (opencode has no such flag). The
microVM is the sandbox, and the egress allowlist and the interceptor bound what
an agent can reach. `MSKSC_AGENT_ASK=1` starts them in their normal asking mode.
Agents run as `msks` inside the VM (uid 1000, passwordless `sudo`, like `msks shell`); `msks settings set agent.user root` (or `MSKSC_AGENT_USER=root`) runs them as root. `IS_SANDBOX=1` is exported so Claude Code accepts its no-prompt mode either way.
- The `/ssh-key` endpoint and the key given to `create` remain for API
  compatibility; the client does not use them to enter a workspace.

### Agent skills

`msks skills` follows `sbx skills`: one **store on the host** (`<data.dir>/agent-skills`, `~/.local/state/msks/agent-skills` by default; `MSKSC_SKILLS_STORE` overrides), shared by all workspaces.
- `add REPOSITORY [-s NAME]… [-f]`: skills from a git repository (`owner/repo` or an https/ssh URL; needs `git` on the host) or from a local directory; every `SKILL.md` directory found (depth ≤ 4) unless `-s`. Replacing asks, or `-f`. The origin is remembered for `update`.
- `import [--dry-run] [-f] [-v]`: from `~/.agents/skills`, `~/.claude/skills`, `~/.config/opencode/skills`, `~/.copilot/skills`, `~/.cursor/skills`, `~/.factory/skills` (first copy wins; dot names and links inside a skill are skipped).
- `ls` (`-q`, `--json`), `rm SKILL… [-f]`, `update [SKILL…]` (replaces the stored copy, local edits included).
- `load WORKSPACE [SKILL…] [--agent NAME]` / `unload`: copy skills from the store into a running workspace, over the guest agent, under the user the agent runs as (`msks`; `MSKSC_AGENT_USER=root`). **Difference with sbx:** sbx mounts the store read-only over the agent's directory; msks copies, so run `load` again after an update.
Directories in the guest: claude `~/.claude/skills`, codex `~/.agents/skills` (both as measured in an sbx sandbox), opencode `~/.config/opencode/skills`, copilot `~/.copilot/skills` (all four measured in sbx), gemini `~/.gemini/skills` (sbx has no gemini; not verified). `msks create|run --skills off|readonly|readwrite` mounts the host store (virtiofs) on that directory of the workspace instead (default off; `create --agent` picks the agent, claude by default); with `readonly`, `skills load` cannot write there.

## Named volumes

`msks volume create|ls|inspect|rm` manage directories in `<data.dir>/volumes/<name>` (`~/.local/state/msks/volumes` by default; `MSKSC_VOLUMES_DIR` overrides). `msks create|run --volume NAME:/guest/path[:ro|rw]` shares one into the workspace over virtiofs (it is made on first use). A volume outlives `msks rm` and several workspaces can mount it. No quota, and as with every share a workspace with mounts cannot be suspended. `volume rm` refuses while a workspace mounts it unless `-f`.

## TTL and scheduled commands

- `msks ttl set WS 8h [--rm]`: after the time the daemon stops the workspace (`--rm`: removes it and its disks). `msks ttl ls`, `msks ttl rm WS`; `msks create|run --ttl 8h` sets it at creation. The clock starts when you set it, not at the last use.
- `msks schedule add WS (--every 30m | --at 03:00) [-u USER] -- COMMAND…`: the daemon runs the line (`sh -lc`) inside the workspace over the guest agent, every interval (at least 1 minute) or daily at a local time. A workspace that is not running skips that run. `schedule ls [WS]` shows the last status, `schedule run WS ID` runs one now and prints its output, `schedule rm WS ID` removes it. The daemon checks every 15 s (`MSKSD_LIFECYCLE_TICK_MS`) and keeps the last 2000 bytes of output.
- Both live in the daemon's database (two own tables) and go with the workspace when it is removed.

## Kits

A kit is a YAML recipe in `~/.config/msks/kits/<name>.yaml` (`MSKSC_KITS_DIR`): `name`, `description`, `image`, `cpus`, `mem_mib`, `packages` (installed once as root with apk, apt-get or dnf), `setup` (shell lines, once, as root), `env` (exported in login shells through `/etc/profile.d/msks-kit.sh`), `allow` (hosts added to the egress allow-list), `presets` (egress presets added too), `volumes` (`NAME:/guest/path[:ro|rw]`), `skills` (off, readonly, readwrite) and `ttl`. Unknown keys are refused.

`msks kit add FILE|DIR [-f]`, `kit ls`, `kit inspect NAME`, `kit rm NAME…`. `msks create|run --kit NAME` (repeatable) applies the kit when the workspace is **created**: later kits win for single values, lists add up, flags on the command line beat the kit. A kit with `packages`, `setup` or `env` makes `create` boot the workspace once, run that script (marked done in the guest) and stop it again. `kit add` and `create` print the hosts a kit opens; the network stays closed otherwise.

## Login once (Claude)

`msks login` runs `claude setup-token` in a throwaway workspace, opens the link in the host browser (`xdg-open`; `--no-browser` only prints it), asks for the code on the same terminal and stores the token on the host (`~/.config/msks/login/claude.json`, 0600; `MSKSC_LOGIN_DIR` moves it). `msks login --token -` stores one you already have; `--status` shows it; `msks logout` forgets it. `CLAUDE_CODE_OAUTH_TOKEN` in the host environment wins.

`msks run claude` and `msks agent` mint a placeholder for the token (destination `api.anthropic.com`), so the VM never holds the real one, and seed `~/.claude.json` in the guest (onboarding done, directory trusted, bypass notice accepted, theme and a few cosmetic settings copied from the host's file; never the account or projects). Needs `jq` in the image (the `dev` image has it).

## Which paths the daemon opens (and which the client does)

The daemon runs as its own account (`msksd`), which usually cannot enter your home
directory. So:

| Command | Who opens the file |
|---|---|
| `msks image import <file>` | the **client** streams it (`POST /api/v1/images/upload`); works from any folder. A URL is fetched by the daemon. An old daemon without the route gets the path instead. |
| `msks home/root import`, `export` | the client streams the body (as in the original) |
| `msks workspace export/import` (bundles) | the client |
| `msks run` | mounts the current directory at the same guest path; also under `/home` (like sbx; the mounter runs after the `msks-home` volume is mounted). Only `/home` itself and the guest user's home (`/home/msks`) are taken, and `/proc`, `/sys`, `/dev`, `/run` and below; for those it mounts at `/workspace/<name>`, says so, and starts the shell there. `--share` with a reserved guest path fails with a suggested `/workspace/<name>` |
| `create --kernel/--rootfs <path>` | the **daemon**: the path must be readable by `msksd` (prefer `--image`) |
| `--share host:guest` | virtiofsd runs as the workspace owner, so your own permissions apply. The daemon (user `msksd`) also resolves and checks the path *as you*, through the setuid `virtiofsd-as --realpath` helper, so shares under a 0700 home work. Needs the helper from `msksd setup` (re-run setup after upgrading) |
| host-share paths | no configuration: any directory *you* can open may be shared (it is resolved and checked as you). Refused always: `/`, `/proc`, `/sys`, `/dev`, `/run/msks`, `/var/lib/msksd`, `/etc/msks`, the daemon's state dir, and any directory containing one of them. An administrator can restrict shares to some trees with `MSKSD_MOUNT_HOST_ROOTS` (JSON list); unset means no restriction |

When the daemon cannot read a path, the error says so ("the daemon (user msksd) cannot
read X: permission denied in DIR") instead of "no such file".

## Configuration

Precedence: environment (`MSKSD_*`) > `/etc/msks/msksd.yaml` (or
`$MSKSD_CONFIG_DIR`) > defaults. A YAML key is the variable name without
the prefix, in lowercase (`MSKSD_EGRESS_MODE` → `egress_mode`). The full list
is in `crates/msks-core/src/settings.rs`. Common ones:

| variable | meaning |
| --- | --- |
| `MSKSD_STATE_DIR` | state directory (default `/var/lib/msksd`) |
| `MSKSD_SOCKET`, `MSKSD_HOST`, `MSKSD_PORT` | where the API listens |
| `MSKSD_BOOTSTRAP_TOKEN` | first TCP bearer token |
| `MSKSD_TLS_CERT`, `MSKSD_TLS_KEY` | HTTPS for the TCP listener |
| `MSKSD_CLOUD_HYPERVISOR`, `MSKSD_VIRTIOFSD` | tool paths |
| `MSKSD_VIRTIOFSD_SANDBOX` | `namespace`, `chroot` or `none`. Empty = `namespace` when root, else `none`. `chroot` needs only `CAP_SYS_CHROOT` (no `CAP_SYS_ADMIN`), e.g. in a default Docker container |
| `MSKSD_BALLOON` | `true` by default: the guest returns freed RAM to the host (set `false` to turn off) |
| `MSKSD_SUSPEND_ON_STOP` | `false`: `stop` snapshots (suspend) when it can; `start` resumes |
| `MSKSD_BALLOON_GRACE_S` | `60`: seconds after boot before the daemon warns that the guest never bound `virtio_balloon` (see below) |
| `MSKSD_EVENT_POLL_S` | `1`: seconds between status scans. Each workspace row is compared with its VMM; a VM that died (crash, guest poweroff, host reboot) turns its row `stopped` and publishes `workspace.status`. One scan also runs at startup, before the daemon serves |
| `MSKSD_ROOT_MIB`, `MSKSD_HOME_MIB` | default disk sizes |
| `MSKSD_EGRESS_MODE`, `MSKSD_EGRESS_LEASE_S` | egress defaults |
| `MSKSD_LLM_PORT`, `MSKSD_LLM_MODELS` | LLM proxy |
| `MSKSD_HTTP_DENY/ALLOW/HEADERS` | interceptor rules |
| `MSKSD_UPSTREAM_PROXY` | outbound proxy |

## API

Everything the client does is an HTTP call under `/api/v1/` (workspaces,
images, tokens, secrets, proxies, egress, `/events` WebSocket). Errors are
`{"detail": ...}`: 503 for VM errors, 422 for validation. The behaviour is
that of the original; see its [documentation](https://mcdonc.github.io/msks).

## Development

Resource-friendly commands (the test machine is small):

```
export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0
cargo build -p msksd -p msks -p msks-testkit
cargo test -p msks-core -- --test-threads=1     # one crate at a time
```

`cargo test` does not rebuild binaries: build `msksd`, `msks` and
`msks-testkit` first, or the end-to-end tests fail with 503.

`scripts/real-vm-test.sh` boots a real VM and checks the seed disk, network,
egress, interceptor, LLM proxy, shell, exec, cp through the agent, and proxies. It needs Docker with KVM.

## What is verified

See [PLAN-RUST.md](../PLAN-RUST.md) for per-phase status, what was tested and
what was not. In short: unit and end-to-end tests with a fake cloud-hypervisor
pass, and the real-VM script passes except the virtiofs step (skipped without
virtiofsd). Not verified: the privileged `virtiofsd-as` path, NixOS, and the
original's own Python test-suite against this daemon.

## Balloon warning

With `MSKSD_BALLOON` the VM has a virtio-balloon with free-page reporting, but memory only
returns to the host if the guest kernel binds the `virtio_balloon` driver. After each boot
the daemon asks cloud-hypervisor (`GET vm.balloon-stats`: it answers 500 "feature was not
negotiated" until a guest driver binds the device). No ssh, nothing runs in the guest. If the
driver is still absent `MSKSD_BALLOON_GRACE_S` seconds after boot, the daemon logs a warning
and the workspace row gets a `warnings` field; `msks ls` and the other commands that show the
row print `warning: <name>: ...` on stderr (`--json` keeps the field). The warning disappears
when the workspace stops, or if the driver binds late. Fix: put the `virtio_balloon` module in
the image and load it at boot (see `docs/images.md`), or set `MSKSD_BALLOON=false`. The
daemon does not touch the image. A daemon restarted while a workspace runs does not re-check
until that workspace is restarted.

### firewalld (Fedora Workstation and others)

firewalld puts every new interface in its default zone, which drops DHCP (udp 67): the guest boots but never gets an address and `msks shell` times out ("could not reach 172.31.x.x:22"). When `firewall-cmd` exists, `msksd setup` writes a zone `msks` for the wildcard interface `msks-+` (only udp 67, 53, tcp 53, 853, 8643, 8644, 8770 open to the host) and a policy letting it forward outward, then reloads firewalld. `msks doctor` flags the zone's absence. `--uninstall` removes both files.

### Uninstall

**Data folder.** `sudo msksd setup --data-dir /mnt/big/msks` puts the heavy data on another disk: `/var/lib/msksd/{images,vms,volumes}` become symlinks into it (`setup` refuses to replace a non-empty one). The database and the CAs (a few KB) stay in `/var/lib/msksd`, so the daemon starts even if that disk is missing. `setup` makes the folder for the `msksd` account, lets it pass through every parent (an ACL `u:msksd:x` where a parent is 0700), creates `<dir>/users/<you>` (the client's default `data.dir`: volumes, skills) and writes `/etc/msks/data-dir`; a later `setup` keeps the folder. Existing data is not moved. Not tried on a real host.

`msks uninstall` (it runs `sudo msksd setup --uninstall`, passing `-y`, `--keep-data` and `--dry-run` through) shows what it will remove and asks you to type `yes` (`-y` skips it, `--dry-run` only prints). It stops the service (which stops the VMs), deletes the `msks-*` nftables tables and taps, the unit, sysctl/modules files, the setuid helper, `/usr/local/bin/{msks,msksd}` and the pinned cloud-hypervisor build `setup` downloaded, then `/var/lib/msksd` and the `--data-dir` folder (workspaces, images, CA), `/etc/msks`, the `msksd` account and the `msks` group (which drops every member at once). `--keep-data` keeps workspaces, config, account and group. Not undone: packages installed by dnf/apt, `ip_forward` until reboot, and each user's `~/.config/msks`. Binaries under `/usr/bin` (a package) are left to the package manager.

### Console history

`msksd` keeps its own connection to each VM's serial port from before the boot and saves what the guest prints (`<state>/vms/<id>/console.log`, the last 256 KiB). `msks logs <name>` shows it, so a guest that boots without a network or without sshd can still be diagnosed after the fact; several consoles may attach at once. The websocket console goes through the same socket. `msks logs <name>` prints that file without attaching (`-n N` the last N lines, `-f` keeps following it).

### Tab completion

`msksd setup` installs the bash completion (`/usr/share/bash-completion/completions/msks`, when bash-completion is present; `msks completion bash` prints it; `msks completion zsh` and `fish` print scripts with the same dynamic names, written but not tried in those shells: `source <(msks completion zsh)` / `msks completion fish | source`). After `msks start`, `stop`, `suspend`, `ssh`, `console`, `rm`, `info`, `proxy add`… Tab lists your workspaces: `stop`, `suspend`, `console` only the running ones, `start` only the stopped ones. Image references (`image info`, `image default`) and secret names (`secret revoke|renew --name`) complete too, and `--workspace` takes workspace names. It calls the hidden `msks __names [active|stopped|images|secrets]` (2 s limit, silent on errors). Open a new terminal (or `source /usr/share/bash-completion/completions/msks`) after installing.
