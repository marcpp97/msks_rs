# Parity with the original msks (v0.15.2)

What this rewrite covers, what differs on purpose and what is missing.
Based on **reading** the original's code and docs. The original's Python test
suite (162 files) has **not** been run against this daemon.

## API

49 of the 50 original routes exist. Errors use the same shape
(`{"detail": ...}`; 503 for VM errors, 422 for validation). Unix sockets
authenticate by peer credentials, TCP by Bearer token.

Missing on purpose: `/workspaces/{id}/bridge` (websocket). Port forwards
`-L` are listened on by the daemon on the host, which marks the guest IP,
so the bridge is not needed.

## Client (CLI)

Done: workspace lifecycle, `ssh`, `rsync`, proxies, secrets, images
(`ls`, `import`, `info`), `key`, `doctor` (runs `msksd doctor`), `gui-shortcut` (desktop entry and a plain icon), `image check` (archive layout only, see below), `workspace export/import` (bundle v1; run against a local `msksd` with `fake-ch`, ignored test because of the 2 GiB home floor), TUI, GUI (feature `gui`), client config file
(`--daemon`, `--config`, `daemons:` aliases, `active_daemon`, `ssh_options`,
`MSKSC_*`; unknown keys are rejected).

Not done yet:

- `msks image check` itself does not boot; the boot pass is `IMAGE_ARCHIVE=<archive> scripts/real-image-test.sh archive` (needs KVM and Docker: imports the archive into a throwaway `msksd`, boots it, takes `msks ssh`, stops it on the power button). Run with `alpine-base:3.22` on KVM: PASS (import 0.93 s, ssh ready 1.42 s).
- `screenshot`
- Human-readable output: only `ls` is a table (`--json` gives JSON); the other commands print JSON
- Create identity as in the original: `--pubkey` (alias of `--ssh-key`; `-` reads stdin), else `pubkey_file`, else `identity_file` (its `.pub`, or derived from the private key in-process; no ssh-keygen), else the create refuses before any request. `--user-data` (alias; `-` reads stdin) and `--initrd` exist. `cache_dir` (`MSKSC_CACHE_DIR`) moves the known_hosts cache. `expected_image` / `MSKSC_EXPECTED_IMAGE` makes `msks ls` print the original's drift notice when `/health` names a different image; our daemon reports `image: null` (that field comes from the original's guest-hosted daemon), so it stays silent here. Not copied: the default `--user` = your username (the guest seed keeps `msks` unless you pass `--user`).

## The original's test files, by area

A map by file name (`reference/msks-python/src/msks/tests/`, 162 files); the
Python tests were not run and their cases were not compared one by one.
Status is "ported" (there is Rust code for the area), "partly", "no".

| Area (test file prefixes) | Status |
|---|---|
| `api`, `clone_api`, `rename_api`, `proxy_api`, `forward_api`, `console_api`, `egress_api`, `home_volume_api`, `root_stream_api`, `events_watcher`, `owner_*`, `storage`, `mounts`, `reload` | ported (`msksd`, e2e tests in `crates/*/tests`) |
| `agecrypto`, `identity`, `secretstore`, `secretcache`, `agefixtures` | ported (`msks-age`, `msksd`) |
| `net_*`, `dns_gate`, `dnsmsg`, `egress_consent`, `consent_*`, `deciders`, `decide_app` | ported (`msks-net`, `msks-core::egress`); the consent TUI and web page are partly ported |
| `interceptor_*`, `llm`, `tls`, `probe`, `lines_gate` | ported (own proxy instead of mitmproxy) |
| `imagestore`, `conformance`, `guestassets`, `ext4tools`, `layering` | ported; `conformance`: `msks image check` checks only the archive layout; the boot pass is a script (passed on KVM with `alpine-base:3.22`) |
| `persist`, `model`, `migration_template`, `settings`, `config` | ported (`msks-store`, `msks-core`) |
| `local_driver`, `fake_ch`, `smoke*`, `virtiofsd_as`, `hostshares`, `fsdaemons` | ported (`msks-vmm`, `msks-testkit`, `virtiofsd-as`) |
| `client_*` (cli, config, ssh, rsync, proxies, forward, console, sshsessions, transfer, unlock, tabular) | mostly ported; `client_bridge`, `client_dictate`, `client_screenshot`, `client_tabular` no |
| `bridge`, `bridge_api`, `gui_bridge` | no, on purpose (see above) |
| `gui_*` (≈45 files), `tui_*`, `main_tui` | partly: the GUI has the main views (workspaces, images, secrets, egress, terminal, console); dictation, shortcuts and many panels are not ported |
| `hostsetup`, `hostsetup_fedora`, `doctor` | ported as `msksd setup` and `msksd doctor`; Fedora 45 build, tests, setup staging and doctor pass in a container (not on a real Fedora host) |
| `hostsetup_macos*` | no, out of scope |
| `release_scripts`, `cut_release`, `pkg_mirror`, `ty_gate`, `render_docs_screens`, `devenv.lock` | no, packaging and repo tooling of the original |

## Additions (not in the original)

Upstream proxy, image import by URL, bidirectional LLM translation
(Anthropic and OpenAI-compatible), HTTP allow/deny/header rules, memory
balloon on by default (with a warning when the guest has no `virtio_balloon`: a `warnings` field on the workspace row), the `script` image provider, `msks create --cmdline`.
See [architecture](architecture.md).

## Out of scope

macOS, the embedded mitmproxy (replaced by the Rust interceptor), dictation.

## Not verified

Virtiofs shares in a guest (the test container cannot unshare namespaces), `virtiofsd-as` on a real host, a NixOS machine (the module evaluates and `virtiofsd-as` builds with Nix; nothing booted), and the boot pass of `image check` on archives other than `alpine-base:3.22` (that one passed on KVM, see above). `virtiofsd-as` as root in a container, Fedora in a container and Nix evaluation are checked. Real-VM results are in `PLAN-RUST.md`. The raw logs of those runs lived in `.cache/real-vm/` (`<script>-<hash>.log`); that folder was deleted at the user's request, so the logs are no longer in the repo and only the figures copied into `PLAN-RUST.md` remain.
