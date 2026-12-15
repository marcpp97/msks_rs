# Networking, egress and secrets

## What a guest can reach

Each workspace has its own tiny network. A guest cannot see other guests or
the host, except:

- `host.msks`: the gateway, which serves DHCP, DNS, the LLM proxy and the interceptor.
- Ports you expose on purpose with `msks proxy` (`-R`: guest → daemon-side
  target; `-L`: daemon-host port → guest, e.g. its sshd).

nftables drops everything else. DNS to other resolvers (ports 53/853) is blocked.

## Egress modes

Set per workspace (`msks egress ...`, default from `MSKSD_EGRESS_MODE`):

- **allow**: no restriction beyond the isolation above.
- **static**: only the allow list resolves and connects. Other names get
  NXDOMAIN, raw IP connections are refused.
- **interactive**: a new connection is held (NFQUEUE) until a *decider*
  allows or denies it: once, for 15 minutes, or forever. The GUI and
  `msks egress` can act as decider. With no decider, requests are denied at once.

## Secrets and the TLS interceptor

You mint a secret (`msks secret mint`) with a name, a list of destination
hosts and an optional TTL. The guest only ever sees a *sentinel*
(`mskssec1_...`). When the guest sends an HTTPS request to one of the
destination hosts, the interceptor replaces the sentinel with the real value
in the headers. A wrong or unknown sentinel is refused.

msks-rs extensions:

- The swap also covers the query string and request bodies (buffered up to
  1 MiB with `Content-Length`; chunked or larger bodies are swapped while
  streaming, even if the sentinel is split across chunks).
- Responses are scrubbed on the way back (real value → sentinel), including
  SSE and text streams. When a response from an OAuth-style endpoint carries a
  new access/refresh token, the daemon keeps the real one and hands the guest a
  stable placeholder (`<parent>__<field>`); `id_token` is never rotated. If the
  placeholder cannot be stored the response fails closed (502).
- `msks secret set <service> -t TOKEN` has presets (hosts and env variable):
  anthropic, openai, github, google/gemini, openrouter, mistral, groq, xai,
  deepseek, cohere, together, npm.

- The guest trusts a per-daemon CA, delivered in the cidata disk.
- The interceptor is armed for a workspace only if at least one placeholder
  (or HTTP rule) covers it; otherwise traffic is spliced without decrypting.
- UDP/443 (QUIC) is dropped while armed, so clients fall back to TCP.
- Secrets are stored encrypted with `age`; after a restart they stay
  *locked* until you unlock them with your identity file (`msks secret unlock`,
  or automatically from the GUI).

### HTTP rules (msks-rs extension)

`MSKSD_HTTP_DENY`, `MSKSD_HTTP_ALLOW` and `MSKSD_HTTP_HEADERS` (rules
separated by `;`, optional prefix `<workspace id>@`). A host with an allow
rule passes only what matches; deny wins; `HEADERS` injects a header
(`host Name: value`). `SIGHUP` reloads them. Decisions are logged under the
`msksd::decision` target.

### Upstream proxy

`MSKSD_UPSTREAM_PROXY` (and `MSKSD_UPSTREAM_NO_PROXY`) route the interceptor's
outbound connections through another proxy.

## LLM proxy

The guest calls `http://host.msks:8770/v1/...` with any key. The daemon adds
the real key and forwards to the configured upstream (Anthropic or an
OpenAI-compatible service). If the request format differs from the
upstream's, it is translated, including streaming. A per-entry `rpm` limit
answers `429`. Embeddings on an Anthropic upstream answer `400`.

## Closed network by default

A new workspace is **closed**: mode `static`, and its allow-list is the
`balanced` preset (LLM APIs, agent login hosts, package registries, GitHub,
container registries; `msks policy preset` lists the hosts). The `agents`
preset holds the sign-in hosts of claude, codex, gemini, copilot and opencode;
it was written from memory and is verified only for Claude (the others may
need a host added with `msks egress allow`). Nothing else resolves or
connects. The daemon sets this only when the create request names neither an
`egress_mode` nor an `egress_allowlist`; existing workspaces keep what they
have. `MSKSD_EGRESS_DEFAULT=open` (daemon environment) restores the original's
open default.

A block says so and how to lift it:

- An HTTP(S) request that reaches the proxy gets a `403` whose body reads
  `msks: blocked: <host> is not allowed for this workspace … To allow it, run
  on the host:  msks egress allow <ws> <host>`.
- A name outside the list does not resolve (the guest sees "could not resolve
  host"); `msks egress ls <ws> --decision denied` lists every name that was
  refused.
- `msks egress allow <ws> host [host…]` adds hosts and keeps the rest (`*.x.org`
  covers subdomains, `host:port` one port); `msks policy preset NAME [-w WS]`
  adds a group to one workspace or to all; `msks egress mode <ws> allow` opens it.
- `msks create` on a terminal prints one line saying the network is closed and
  how to allow more.

Checked: unit and end-to-end tests (default list, `egress allow`, the 403
text). Not checked on a real VM: that an agent's usual traffic fits the list.

## Local LLM servers

Servers on the host itself work through the LLM proxy with the providers
`ollama`, `llamacpp`, `lm_studio` and `vllm` (no key; the daemon connects to
`127.0.0.1` on the usual port, or to the base URL you give):
`MSKSD_LLM_MODELS=ollama/llama3` or `llamacpp/qwen:http://10.0.0.5:9000/v1`.
The guest calls `http://host.msks:8770/v1/...` and never reaches the host's
loopback directly. Checked only by unit tests, not against a real server.
