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
(`ls`, `import`, `info`), `key`, `workspace export/import` (bundle v1; unit-tested, not yet run against a daemon), TUI, GUI (feature `gui`), client config file
(`--daemon`, `--config`, `daemons:` aliases, `active_daemon`, `ssh_options`,
`MSKSC_*`; unknown keys are rejected).

Not done yet:

- `image check`
- `doctor`
- `screenshot`, `gui-shortcut`
- `--json` versus human-readable output (output is always JSON)
- Config keys `expected_image`, `cache_dir`, `pubkey_file` are accepted but unused.

## Additions (not in the original)

Upstream proxy, image import by URL, bidirectional LLM translation
(Anthropic and OpenAI-compatible), HTTP allow/deny/header rules, memory
balloon on by default, the `script` image provider, `msks create --cmdline`.
See [architecture](architecture.md).

## Out of scope

macOS, the embedded mitmproxy (replaced by the Rust interceptor), dictation.

## Not verified

Root paths (`virtiofsd-as`), KVM boots of the built images, Fedora and
NixOS. Real-VM results are in `PLAN-RUST.md`.
