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

```
packaging/install.sh          # build, install into /usr/local/bin, set up the service
msks doctor                   # what is missing on this host, and how to install it
msks image import <archive-or-url> --sha256 <hash>   # see docs/images.md
msks run claude               # an agent in its own microVM, current directory mounted
msks ls | msks exec <name> -w /tmp ls | msks cp ./f <name>:/tmp/
msks policy deny evil.example # network rules, live; `msks policy log` shows decisions
msks prune -f                 # remove stopped workspaces
```

Packages: `packaging/build-deb.sh` (.deb), `packaging/msks.spec` (rpm),
`packaging/nix/package.nix` and `dist/nixos/` (Nix). What matches `sbx` and what
does not: [docs/sbx-parity.md](docs/sbx-parity.md).

## Documentation

- [Architecture](docs/architecture.md): components, crates, differences from the original.
- [Networking, egress and secrets](docs/networking-and-secrets.md): isolation, egress modes, TLS interceptor, LLM proxy.
- [Usage](docs/usage.md): install, client commands, configuration, API, development.
- [sbx parity](docs/sbx-parity.md): Docker Sandboxes verbs and their msks-rs equivalents.
- [Parity](docs/parity.md): what matches the original, what differs, what is missing.
- [PLAN-RUST.md](PLAN-RUST.md): phases, decisions, and what is verified or deferred.

## Build and test

```
cargo build -p msksd -p msks
cargo test -p msks-core     # one crate at a time; needs qemu-img and mkfs.ext4
```

A real-VM check (KVM required) is in [`scripts/real-vm-test.sh`](scripts/real-vm-test.sh).

## License

[MIT](LICENSE). The copyright notice of the original author is kept, and the
new project's line is added below it.
