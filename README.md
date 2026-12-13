# msks-rs

Microvm workspace daemon, written in Rust. It runs development workspaces
(for example AI coding agents) as [cloud-hypervisor](https://www.cloud-hypervisor.org/)
microVMs.

msks-rs is **based on [msks](https://github.com/mcdonc/msks)** by Chris
McDonough (MIT). It re-implements that project's daemon, API, configuration
and image format in Rust. The original's documentation
(<https://mcdonc.github.io/msks>) is the behavioural specification, and its
test-suite serves as a conformance reference. This is a separate project and
is not affiliated with the original.

Status: work in progress. See [PLAN-RUST.md](PLAN-RUST.md) for the phases,
decisions and what is done.

## Quickstart

An open-source alternative to Docker Sandboxes (`sbx`): each AI agent runs in its
own microVM, behind a proxy that enforces network policy and injects credentials
so the guest never holds the real keys. Needs a Linux host with KVM.

Five commands from nothing to an agent working in a microVM (no ssh anywhere: msks enters the guest through its own agent;
your `~/.ssh/id_ed25519` / `id_rsa`, or a key msks makes on first use, only identifies you for `create` and secrets):

```
packaging/install.sh                       # 1. build, install, create accounts, start the service
msks doctor                                # 2. kvm, cloud-hypervisor, virtiofsd, nft, groups: what is missing and how to fix it
msks image pull                            # 3. download the base image (docs/images.md; or `image import`); Alpine boots in ~1.5 s
msks secret set anthropic                  # 4. the key stays on the host; the guest gets a placeholder
msks run claude                            # 5. an agent in its own microVM, current directory mounted
```

Then: `msks ls`, `msks exec <name> -w /tmp ls`, `msks cp ./f <name>:/tmp/`,
`msks policy deny evil.example` (live; `msks policy log` shows decisions),
`msks port add <name> -L 8080:localhost:80`, `msks prune -f`,
`msks logs <name>` (what the guest printed while booting, also after it stopped),
`msks uninstall` (removes everything `setup` added; asks first; `--dry-run` shows the plan).
Agent sessions are kept by the guest agent itself (a pty that outlives the terminal; nothing extra in the image): `msks agent <name> -c` continues the last
conversation, `msks agent ls` lists the sessions, `msks attach <name>` rejoins one
(`--detach-keys`, default `C-\`). Host tools on demand (guest `git`, `docker`… run
on the host under rules and an audit log): `msks host-tool allow|deny|ls|log`
([docs/host-tools.md](docs/host-tools.md)). The network of a new workspace is closed except the `balanced` list; open it up with
`msks egress allow <ws> <host>` or `msks policy preset NAME`
([docs/networking-and-secrets.md](docs/networking-and-secrets.md)).

Tab completes workspace, image and secret names (bash installed by `setup`;
`msks completion zsh|fish` for the others). `msks doctor` exits 1 if something needed is missing and
prints the command that fixes each item (`✓` ok, `⚠` optional, `✗` required).

Packages: `packaging/build-deb.sh` (.deb), `packaging/msks.spec` (rpm),
`packaging/nix/package.nix` and `dist/nixos/` (Nix). What matches `sbx` and what
does not: [docs/sbx-parity.md](docs/sbx-parity.md).

## Documentation

- [Architecture](docs/architecture.md): components, crates, differences from the original.
- [Networking, egress and secrets](docs/networking-and-secrets.md): isolation, egress modes, TLS interceptor, LLM proxy.
- [Usage](docs/usage.md): install, client commands, configuration, API, development.
- [sbx parity](docs/sbx-parity.md): Docker Sandboxes verbs and their msks-rs equivalents.
- [Host tools](docs/host-tools.md): running host commands from the guest under rules.
- [Performance](docs/performance.md): targets, how to measure, clone design.
- [Parity](docs/parity.md): what matches the original, what differs, what is missing.
- [PLAN-RUST.md](PLAN-RUST.md): phases, decisions, and what is verified or deferred.

## Build and test

```
cargo build -p msks -p msksd -p virtiofsd-as   # the helper is a separate crate; building only msks/msksd leaves a stale one
cargo test -p msks-core     # one crate at a time; needs mkfs.ext4; the tests that compare against real tools also use qemu-img
```

A real-VM check (KVM required) is in [`scripts/real-vm-test.sh`](scripts/real-vm-test.sh).

## License

[MIT](LICENSE). The copyright notice of the original author is kept, and the
new project's line is added below it.
