# Architecture

msks-rs runs development workspaces (for example AI coding agents) as
[cloud-hypervisor](https://www.cloud-hypervisor.org/) microVMs. One daemon,
`msksd`, owns everything; the `msks` client talks to it over an HTTP API.

```
 msks (CLI / TUI / GUI)  ──HTTP──►  msksd ──► cloud-hypervisor (one per VM)
                                      │   └─► virtiofsd (one per shared folder)
                                      ├─ SQLite catalog (workspaces, tokens, secrets, images)
                                      ├─ DHCP + DNS per workspace
                                      ├─ nftables egress + NFQUEUE consent
                                      ├─ TLS interceptor (secret swap, HTTP rules)
                                      └─ LLM proxy (Anthropic / OpenAI-compatible)
```

Only `cloud-hypervisor` and `virtiofsd` run as separate processes. The
proxies, DHCP, DNS and NFQUEUE handling all live inside `msksd`.

## Crates

| crate | purpose |
| --- | --- |
| `msks-core` | VM spec, settings (`MSKSD_*` env and YAML), egress rules, mount policy |
| `msks-vmm` | cloud-hypervisor driver, cidata seed disk, virtiofsd spawning |
| `msks-store` | SQLite catalog (tokens, workspaces, secrets, images) |
| `msks-images` | image archives: import, export, hashing, zstd, fetch by URL |
| `msks-age` | `age` encryption of secrets, compatible with the original |
| `msks-net` | nftables, DHCP, DNS, egress consent, flow tracking, raw NFQUEUE |
| `msks-testkit` | `fake-ch`, a fake cloud-hypervisor used by the tests |
| `virtiofsd-as` | small setuid helper that runs virtiofsd as another user |
| `msksd` | the daemon: API, interceptor, LLM proxy, events, host setup |
| `msks` | client: CLI, terminal UI, GUI (`gui` feature), guest-agent sessions and `cp` |

## Compatibility with the original

msks-rs follows the original [msks](https://github.com/mcdonc/msks) by Chris
McDonough: same HTTP API, configuration keys, database schema (migration
0025), `age` file format and image format. Only fresh installations are
supported (there is no migration from a Python install).

Deliberate differences:

- The TLS interceptor is written in Rust (`hyper` + `rustls` + `rcgen`).
  The original embeds mitmproxy. The CA key is ECDSA P-256 (the original uses ed25519).
- Extra settings: `MSKSD_UPSTREAM_PROXY`, `MSKSD_HTTP_DENY/ALLOW/HEADERS`, image import by URL.
- The LLM proxy translates between the Anthropic and OpenAI formats in both directions, also when streaming.
- There is no GUI: plain `msks` on a terminal opens a built-in TUI (own terminal layer, no TUI crates): sandbox cards with CPU/RAM/disk/uptime, network log, rules, shared folders.

## Per-workspace layout

- Id: 10 hex characters.
- Network: a /30 per workspace; guest = network+1, tap = network+2.
  The tap is `msks-` + the first 10 hex of sha256(id).
- Disks: a root disk (qcow2 overlay on an image), a home disk, and a small
  cidata disk with the user-data, SSH key and interceptor CA.
- The guest reaches the host as `host.msks` (the gateway address) and through
  `-R` proxies.
- Authentication: the unix socket (`/run/msks/msksd.sock`) is authorised by
  peer credentials; TCP uses a bearer token.
