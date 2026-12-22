//! `msks` — client for the msksd API (Rust rewrite of the original `msks` CLI).
//! Original © Chris McDonough, MIT.

mod bundle;
mod client;
mod config;
mod cp;
mod daemon;
mod egress;
mod envfile;
mod forward;
mod help;
mod host_tool;
mod identity;
mod build;
mod kit;
mod login;
mod mcp;
mod policy;
mod sbx;
mod secret;
mod session;
mod settings;
mod skills;
mod sshsessions;
mod tabular;
mod timers;
mod tui;
mod volume;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use client::Client;
use hyper::Method;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "msks", version, about = "msks workspace client")]
struct Cli {
    /// Act on another user's workspaces (operators only).
    #[arg(long, global = true, help_heading = "Global options")]
    owner: Option<String>,
    /// Use this daemon alias from the config file.
    #[arg(long, global = true, help_heading = "Global options")]
    daemon: Option<String>,
    /// Client config file (`none` to ignore config files).
    #[arg(long, global = true, help_heading = "Global options")]
    config: Option<String>,
    /// Print the daemon's answer as JSON instead of a table.
    #[arg(long, global = true, help_heading = "Global options")]
    json: bool,
    /// Output format: table (default), json, yaml; `diagnose` also takes github-issue.
    #[arg(long, global = true, value_parser = ["table", "json", "yaml", "github-issue"], help_heading = "Global options")]
    format: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum VolCmd {
    /// Write the volume to FILE (default: stdout).
    Export {
        workspace: String,
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Replace the volume with FILE (the workspace must be stopped).
    Import { workspace: String, file: String },
}

#[derive(Subcommand)]
enum WsCmd {
    /// Write the stopped workspace as a bundle tar.
    Export {
        workspace: String,
        #[arg(short, long)]
        output: String,
    },
    /// Create a workspace from a bundle (its image must be in the catalog).
    Import {
        bundle: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        copy_allowlist: bool,
    },
}

#[derive(Subcommand)]
enum ProxyCmd {
    /// Add a proxy: `-L [bind:]port:host:hostport` (daemon port into the
    /// guest) or `-R port:host:hostport` (guest-side gateway port to a
    /// daemon-side target).
    Add {
        workspace: String,
        /// Docker style, `[[HOST_IP:]HOST_PORT:]SANDBOX_PORT`: open a guest port on this PC
        /// (127.0.0.1 unless HOST_IP is given).
        #[arg(conflicts_with_all = ["local", "remote"])]
        spec: Option<String>,
        #[arg(short = 'L', conflicts_with = "remote")]
        local: Option<String>,
        #[arg(short = 'R', id = "remote")]
        remote: Option<String>,
        #[arg(long)]
        label: Option<String>,
    },
    /// List proxies (of one workspace, or all).
    Ls { workspace: Option<String> },
    /// Remove a proxy by its id (from `port ls`) or by the spec you added (`8080:8080`).
    Rm { workspace: String, target: String },
}

fn ws_path(w: &str, tail: &str) -> String {
    format!("/api/v1/workspaces/{w}{tail}")
}

async fn publish_port(c: &Client, workspace: &str, spec: &str) -> Result<Value> {
    let (bind, host, sb) = parse_publish(spec)?;
    let mut body =
        json!({"direction": "forward", "listen_port": host, "target_port": sb, "label": "publish"});
    if let Some(b) = bind {
        body["listen_host"] = json!(b);
    }
    call(c, Method::POST, &ws_path(workspace, "/proxies"), Some(body)).await
}

async fn unpublish_port(c: &Client, workspace: &str, spec: &str) -> Result<Value> {
    let (_, host, sb) = parse_publish(spec)?;
    let rows = call(c, Method::GET, &ws_path(workspace, "/proxies"), None).await?;
    let id = rows
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["direction"] == "forward" && r["listen_port"] == host && r["target_port"] == sb)
        .and_then(|r| r["id"].as_i64())
        .ok_or_else(|| anyhow::anyhow!("no published port {host}:{sb} on {workspace}"))?;
    call(
        c,
        Method::DELETE,
        &ws_path(workspace, &format!("/proxies/{id}")),
        None,
    )
    .await
}

/// One port field: 1-65535 (the original's one-line refusals).
fn spec_port(raw: &str, flag: &str) -> Result<u16> {
    let p: i64 = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("-{flag} wants ports, got {raw:?}"))?;
    if !(1..=65535).contains(&p) {
        bail!("port {p} is out of range (1-65535)");
    }
    Ok(p as u16)
}

/// sbx's `[[HOST_IP:]HOST_PORT:]SANDBOX_PORT[/PROTOCOL]` as `(bind, host port, sandbox port)`.
fn parse_publish(raw: &str) -> Result<(Option<String>, u16, u16)> {
    let (spec, proto) = raw.split_once('/').unwrap_or((raw, "tcp"));
    if !matches!(proto, "tcp" | "tcp4") {
        bail!("only tcp ports can be published (got /{proto})");
    }
    let (lead, rest) = split_leading_host(spec, "p")?;
    let f: Vec<&str> = rest.split(':').collect();
    let (bind, host, sb) = match (lead, f.as_slice()) {
        (None, [sb]) => (None, *sb, *sb),
        (None, [h, sb]) => (None, *h, *sb),
        (None, [ip, h, sb]) => (Some(ip.to_string()), *h, *sb),
        (Some(ip), [h, sb]) => (Some(ip.to_string()), *h, *sb),
        _ => bail!("publish wants [[HOST_IP:]HOST_PORT:]SANDBOX_PORT[/tcp], got {raw:?}"),
    };
    Ok((bind, spec_port(host, "p")?, spec_port(sb, "p")?))
}

/// A leading `[bracketed]` IPv6 host and the spec after its colon, or
/// `(None, raw)`; a bracket that never closes is refused.
fn split_leading_host<'a>(raw: &'a str, flag: &str) -> Result<(Option<&'a str>, &'a str)> {
    if !raw.starts_with('[') {
        return Ok((None, raw));
    }
    let Some(end) = raw.find(']') else {
        bail!("-{flag} wants the IPv6 host bracket closed, got {raw:?}");
    };
    Ok((Some(&raw[1..end]), raw.get(end + 2..).unwrap_or("")))
}

const LOCAL_FORM: &str =
    "-L wants [BIND:]PORT:HOST:PORT with HOST localhost (an IPv6 bind arrives bracketed)";
const REMOTE_FORM: &str = "-R wants RPORT:HOST:TPORT (an IPv6 host arrives bracketed)";

/// `-L [BIND:]PORT:HOST:PORT`, as the original parses it. A loopback far end
/// records no target host (the row's default).
fn parse_local_spec(raw: &str) -> Result<Value> {
    let (lead, rest) = split_leading_host(raw, "L")?;
    let f: Vec<&str> = rest.split(':').collect();
    let (bind, listen, target, guest) = match (lead, f.as_slice()) {
        (Some(h), [l, t, g]) => (Some(h), *l, *t, *g),
        (Some(h), _) => bail!("{LOCAL_FORM}, got {h:?}:{rest}"),
        (None, [l, t, g]) => (None, *l, *t, *g),
        (None, [b, l, t, g]) => (Some(*b), *l, *t, *g),
        (None, _) => bail!("{LOCAL_FORM}, got {rest:?}"),
    };
    let mut body = json!({
        "direction": "forward",
        "listen_port": spec_port(listen, "L")?,
        "target_port": spec_port(guest, "L")?,
    });
    if let Some(b) = bind {
        body["listen_host"] = json!(b);
    }
    if !["localhost", "127.0.0.1"].contains(&target) {
        body["target_host"] = json!(target);
    }
    Ok(body)
}

/// `-R RPORT:HOST:TPORT`: the gateway listener and the daemon-side service.
fn parse_remote_spec(raw: &str) -> Result<Value> {
    let Some((first, rest)) = raw.split_once(':') else {
        bail!("{REMOTE_FORM}, got {raw:?}");
    };
    let (lead, tail) = split_leading_host(rest, "R")?;
    let (host, target) = match lead {
        Some(h) => (h, tail),
        None => {
            let f: Vec<&str> = rest.split(':').collect();
            let [h, t] = f.as_slice() else {
                bail!("{REMOTE_FORM}, got {raw:?}");
            };
            (*h, *t)
        }
    };
    Ok(json!({
        "direction": "remote",
        "listen_port": spec_port(first, "R")?,
        "target_host": host,
        "target_port": spec_port(target, "R")?,
    }))
}

/// The request body for a proxy spec; `label` rides when given.
fn proxy_spec(direction: &str, spec: &str, label: Option<String>) -> Result<Value> {
    let mut body = if direction == "forward" {
        parse_local_spec(spec)?
    } else {
        parse_remote_spec(spec)?
    };
    if let Some(l) = label {
        body["label"] = json!(l);
    }
    Ok(body)
}

#[derive(Subcommand)]
enum Cmd {
    /// Daemon health.
    #[command(hide = true)]
    Health,
    /// Pipe stdin/stdout to a guest TCP port (ssh ProxyCommand), or with
    /// `--listen` serve a local port that forwards each connection.
    #[command(hide = true)]
    Forward {
        workspace: String,
        port: u16,
        /// Local `[ADDR:]PORT` to listen on instead of using stdio.
        #[arg(long)]
        listen: Option<String>,
    },
    /// Shell or command in a workspace through its agent: `msks shell ws [-l user] [-t|-T] [-- cmd]`.
    #[command(name = "shell")]
    Ssh {
        workspace: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Open the workspace's agent (claude, codex, gemini...) in a terminal
    /// session in its home. The image names its agent in `/etc/msks/agent`
    /// (the `dev` image: claude); without it nothing opens and nothing is
    /// installed. Use `msks shell` for a plain shell.
    ///
    /// The agent runs in a persistent session (kept by the workspace's agent, no extra software): closing
    /// the terminal leaves it running and the next `msks agent` reattaches.
    /// `msks agent ls [ws]` lists the sessions; `-c` makes a new session
    /// continue the agent's last conversation.
    Agent {
        workspace: String,
        /// With `ls`: only this workspace.
        target: Option<String>,
        /// Continue the last conversation (claude --continue and the like).
        #[arg(short = 'c', long = "continue")]
        cont: bool,
        /// Key that leaves the session running (`ctrl-x` or `C-x`).
        #[arg(long, default_value = "C-\\")]
        detach_keys: String,
    },
    /// Reattach to the agent session running in a workspace (sbx attach).
    Attach {
        workspace: String,
        #[arg(long, default_value = "C-\\")]
        detach_keys: String,
    },
    /// Run a command in a workspace through its agent (sbx exec): `-w` directory, `-e`
    /// variables, `-u` login user, `-t` for a terminal.
    Exec {
        workspace: String,
        #[arg(short = 'u', long)]
        user: Option<String>,
        #[arg(short = 'w', long)]
        workdir: Option<String>,
        /// KEY=VALUE, or a bare KEY taken from this environment; repeatable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// A file of KEY=VALUE lines; `--env` wins over it.
        #[arg(long)]
        env_file: Vec<String>,
        /// Accepted for sbx compatibility: ssh always keeps stdin open.
        #[arg(short = 'i', long)]
        interactive: bool,
        #[arg(short = 't', long)]
        tty: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Copy between the host and a workspace (sbx cp): `msks cp ./f box:/dst`
    /// or `msks cp box:/f ./`. A trailing `/` on the source copies its contents; no rsync, tar or ssh needed.
    Cp {
        src: String,
        dst: String,
        /// Follow symbolic links in the source.
        #[arg(short = 'L', long)]
        follow_link: bool,
    },
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell).
    Completion { shell: clap_complete::Shell },
    /// Remove every stopped workspace (sbx prune); `--all` removes running ones too (sbx reset).
    Prune {
        /// List what would be removed.
        #[arg(long)]
        dry_run: bool,
        /// Do not ask.
        #[arg(short, long)]
        force: bool,
        /// Also stop and remove the running ones (sbx reset).
        #[arg(long)]
        all: bool,
    },
    /// Run an agent (claude, codex, gemini, opencode, copilot, shell) in its
    /// own workspace with a directory mounted at the same path (sbx run).
    Run {
        agent: String,
        /// Host directory to work on (default: the current one).
        path: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, env = "MSKSC_AGENT_IMAGE", default_value = "alpine-dev")]
        image: String,
        #[arg(long)]
        cpus: Option<i64>,
        #[arg(long)]
        mem_mib: Option<i64>,
        /// KEY=VALUE for the agent's environment; repeatable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Work on a private git clone: the directory is mounted read-only at
        /// /run/sandbox/source and cloned into ~/workspace (sbx --clone).
        #[arg(long)]
        clone: bool,
        /// Mount the host skills store on the agent's skills directory:
        /// off (default), readonly or readwrite (sbx run --skills).
        #[arg(long, default_value = "off")]
        skills: String,
        /// Folder (relative to the home) where --skills mounts the store.
        #[arg(long, default_value = ".claude/skills")]
        skills_dir: String,
        /// Mount a named volume: NAME:GUEST_PATH[:ro|rw]; repeatable (see `msks volume`).
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Stop the workspace after this long (e.g. 8h); see `msks ttl`.
        #[arg(long)]
        ttl: Option<String>,
        /// Apply a kit (see `msks kit`) when the workspace is created; repeatable.
        #[arg(long = "kit")]
        kits: Vec<String>,
        /// Start the workspace and print its name without opening a session.
        #[arg(short, long)]
        detach: bool,
        /// Arguments for the agent, after `--`.
        #[arg(last = true)]
        agent_args: Vec<String>,
    },
    /// Export or import the persistent home volume (an ext4 image).
    #[command(subcommand)]
    Home(VolCmd),
    /// Export or import the persistent root overlay (a qcow2 image).
    #[command(subcommand)]
    Root(VolCmd),
    /// Move a whole workspace between installs (both disks and config in one tar).
    #[command(subcommand)]
    Workspace(WsCmd),
    /// MCP servers for the agents (sbx mcp): add, ls, rm, status.
    #[command(subcommand)]
    Mcp(mcp::McpCmd),
    /// Reusable workspace recipes (sbx kit): add, ls, inspect, rm; apply with create|run --kit.
    #[command(subcommand)]
    Kit(kit::KitCmd),
    /// Log in once for all workspaces; the token stays on the host.
    Login(login::LoginArgs),
    /// Forget the stored login.
    Logout {
        /// Agent to forget the login of.
        agent: Option<String>,
    },
    /// Stop or remove a workspace after a time (ttl set|ls|rm).
    #[command(subcommand)]
    Ttl(timers::TtlCmd),
    /// Commands the daemon runs inside a workspace on a timer (schedule add|ls|rm|run).
    #[command(subcommand)]
    Schedule(timers::ScheduleCmd),
    /// Named volumes shared into workspaces (sbx volume): create, ls, inspect, rm.
    #[command(subcommand)]
    Volume(volume::VolumeCmd),
    /// Agent skills (sbx skills): a host store (add, import, ls, rm, update) and load/unload into a workspace.
    #[command(subcommand)]
    Skills(skills::SkillsCmd),
    /// A sandbox described in `msksenv.yaml` (sbx env): plan, create, run, exec, rm.
    Env {
        /// The file (default: `msksenv.yaml` here or in a parent directory).
        #[arg(short, long)]
        file: Option<String>,
        #[command(subcommand)]
        cmd: envfile::EnvCmd,
    },
    /// The msksd service: status, start, stop, restart, logs (sbx daemon).
    #[command(subcommand)]
    Daemon(daemon::DaemonCmd),
    /// Check this host for what msksd needs (runs `msksd doctor`) [alias: diagnose].
    #[command(name = "diagnose", alias = "doctor")]
    Doctor {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Workspace names for shell completion (`active` or `stopped` filters by state).
    #[command(name = "__names", hide = true)]
    Names { filter: Option<String> },
    /// Install msks on this host: `sudo msksd setup` (packages, service, firewall; asks first).
    Setup {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Print the client version.
    Version,
    /// Remove msks from this host: `sudo msksd setup --uninstall` (asks first; -y, --keep-data, --dry-run).
    Uninstall {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Full-screen view of the sandboxes (what plain `msks` opens on a terminal).
    Tui,
    /// What the guest printed on its serial console, also after it stopped.
    Logs {
        workspace: String,
        /// Only the last N lines.
        #[arg(long, short = 'n')]
        tail: Option<usize>,
        /// Keep printing what the guest writes (Ctrl-C to stop).
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// Persistent proxies owned by the daemon (sbx: port).
    #[command(subcommand, name = "port", alias = "proxy")]
    Proxy(ProxyCmd),
    /// Secret placeholders: mint, list, renew, revoke, unlock.
    #[command(subcommand)]
    Secret(secret::SecretCmd),
    /// Egress consent: rules, posture, request trail, decider.
    #[command(subcommand)]
    Egress(egress::EgressCmd),
    /// Host programs a workspace may run through a shim (git, gh…): allow, deny, ls, rm, log, shim.
    #[command(subcommand, name = "host-tool")]
    HostTool(host_tool::HostToolCmd),
    /// Runtime HTTP allow/deny rules, request check and decision log.
    #[command(subcommand)]
    Policy(policy::PolicyCmd),
    /// Client preferences (sbx settings): get, ls, set, unset.
    #[command(subcommand)]
    Settings(settings::SettingsCmd),
    /// Stream the daemon's event frames, one JSON line each.
    #[command(hide = true)]
    Events {
        /// Stop after this many frames.
        #[arg(long)]
        count: Option<usize>,
    },
    /// Create a workspace.
    Create {
        /// Name of the new workspace.
        name: String,
        /// Image to use (name[:version] or hash); default: the default image.
        #[arg(long)]
        image: Option<String>,
        /// Kernel path (instead of an image).
        #[arg(long)]
        kernel: Option<String>,
        /// Root filesystem path (instead of an image).
        #[arg(long)]
        rootfs: Option<String>,
        /// Explicit initrd path.
        #[arg(long)]
        initrd: Option<String>,
        /// Explicit kernel command line.
        #[arg(long)]
        cmdline: Option<String>,
        /// Virtual CPUs.
        #[arg(long)]
        cpus: Option<i64>,
        /// Memory in MiB.
        #[arg(long)]
        mem_mib: Option<i64>,
        /// Root disk size in MiB.
        #[arg(long)]
        root_mib: Option<i64>,
        /// Home disk size in MiB.
        #[arg(long)]
        home_mib: Option<i64>,
        /// A cloud-init payload file (#cloud-config or a #! script); `-` reads stdin.
        #[arg(long, alias = "user-data")]
        user_data_file: Option<String>,
        /// This workspace's ssh public key: a key line or a path to a .pub file
        /// (`-` reads stdin). Without it, `pubkey_file` / `identity_file` of the
        /// client config answer, and a create with neither refuses.
        #[arg(long, alias = "pubkey")]
        ssh_key: Option<String>,
        /// Login user to provision in the guest.
        #[arg(long)]
        user: Option<String>,
        /// A host share, HOST_PATH:GUEST_PATH[:ro|rw]; repeatable.
        #[arg(long = "share")]
        shares: Vec<String>,
        /// Mount a named volume: NAME:GUEST_PATH[:ro|rw]; repeatable (see `msks volume`).
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Stop the workspace after this long (e.g. 8h); see `msks ttl`.
        #[arg(long)]
        ttl: Option<String>,
        /// Apply a kit (see `msks kit`); repeatable. Flags here beat the kit.
        #[arg(long = "kit")]
        kits: Vec<String>,
        /// Mount the host skills store on the agent's skills directory:
        /// off (default), readonly or readwrite (sbx create --skills).
        #[arg(long, default_value = "off")]
        skills: String,
        /// Folder (relative to the home) where --skills mounts the store: the
        /// agent's skills folder.
        #[arg(long, default_value = ".claude/skills")]
        skills_dir: String,
    },
    /// Share a host path into a workspace (applies at the next start).
    Mount {
        workspace: String,
        /// HOST_PATH:GUEST_PATH[:ro|rw]
        spec: String,
    },
    /// Stop sharing a host path with a workspace.
    Umount { workspace: String, host: String },
    /// List workspaces.
    #[command(visible_alias = "list")]
    Ls {
        /// Only the names, one per line.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Show one workspace as JSON.
    #[command(name = "inspect", alias = "info")]
    Info { workspace: String },
    /// Start a workspace; resumes from a snapshot when one is valid.
    #[command(visible_alias = "resume")]
    Start {
        workspace: String,
        /// Ignore and drop any snapshot: boot from scratch.
        #[arg(long)]
        cold: bool,
    },
    /// Stop a workspace (sbx stop). To keep its memory, use `suspend`.
    Stop {
        workspace: String,
        /// Same as the `suspend` command (kept so old scripts work).
        #[arg(long, hide = true)]
        suspend: bool,
        #[arg(long, requires = "suspend", hide = true)]
        trim: bool,
    },
    /// Pause a running workspace into a snapshot and stop its VM; `start`
    /// resumes it where it was (no host mounts; disks must not change).
    Suspend {
        workspace: String,
        /// Drop the guest's page cache first (smaller snapshot, ~3 s slower).
        #[arg(long)]
        trim: bool,
    },
    /// Return a workspace to its image: root disk back to pristine, home kept
    /// (for sbx's reset-everything use `msks prune --all`).
    Reset { workspace: String },
    /// Delete a workspace.
    Rm { workspace: String },
    /// Rename a workspace.
    Rename { workspace: String, new_name: String },
    /// Copy a stopped workspace into a new one.
    Clone {
        workspace: String,
        new_name: String,
        /// Carry the source's egress allowlist over.
        #[arg(long)]
        copy_allowlist: bool,
    },
    /// Resize a stopped workspace's disks or topology.
    Resize {
        workspace: String,
        #[arg(long)]
        root_mib: Option<i64>,
        #[arg(long)]
        home_mib: Option<i64>,
        #[arg(long)]
        cpus: Option<i64>,
        #[arg(long)]
        mem_mib: Option<i64>,
    },
    /// Disk usage and pressure report.
    #[command(name = "df", alias = "storage")]
    Storage,
    /// Show a workspace's public ssh key line (the one planted at create).
    #[command(hide = true)]
    Key { workspace: String },
    /// The image catalog: ls, pull, import, save, prune… (sbx template).
    #[command(name = "template", alias = "image")]
    Image {
        #[command(subcommand)]
        cmd: ImageCmd,
    },
    /// API tokens.
    #[command(hide = true)]
    Tokens {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
}

#[derive(Subcommand)]
enum ImageCmd {
    /// List the images (reference, origin, size, default).
    Ls,
    /// Build an image from a Msksfile (FROM, RUN, COPY, ENV, AGENT): a throwaway
    /// sandbox runs the steps and its disk is saved as the image. No layer cache.
    Build {
        /// The file (default: ./Msksfile).
        #[arg(short = 'f', long = "file", default_value = "Msksfile")]
        file: String,
        /// Name of the image: `name` or `name:version`.
        #[arg(short = 't', long = "tag")]
        tag: String,
        /// Let the build sandbox reach any host (the default is the `balanced` list).
        #[arg(long)]
        open_network: bool,
        /// Show what each step prints, not only when it fails.
        #[arg(long)]
        verbose: bool,
    },
    /// Save a stopped workspace's root disk as a new image (sbx template save).
    Save {
        workspace: String,
        name: String,
        #[arg(long)]
        version: Option<String>,
    },
    /// Check an archive's layout offline (the daemon's import checks, no VM boot).
    Check { archive: String },
    /// Remove the images no workspace uses and that are not the default (sbx template prune).
    Prune {
        /// List what would be removed.
        #[arg(long)]
        dry_run: bool,
    },
    /// One image's full record: ref, origin, hash, kernel, cmdline, default.
    #[command(visible_alias = "inspect")]
    Info { reference: String },
    /// Import an archive readable by the daemon (sbx template load).
    #[command(visible_alias = "load")]
    Import {
        source: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        version: Option<String>,
        /// Expected sha256 of the downloaded file (URL sources).
        #[arg(long)]
        sha256: Option<String>,
    },
    /// Download a published image (default `alpine-base`) from the image catalog and import it.
    /// The catalog is a GitHub release of this project; `--catalog URL` or MSKSD_IMAGE_CATALOG
    /// (on the daemon) point elsewhere.
    Pull {
        /// `name` or `name:version`
        name: Option<String>,
        #[arg(long)]
        catalog: Option<String>,
        /// Only list what the catalog offers.
        #[arg(long)]
        list: bool,
    },
    /// Set the default image (a ref), or clear it with --clear.
    Default {
        reference: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Re-label an image by digest.
    Rename {
        digest: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        version: Option<String>,
    },
    /// Remove an image from the catalog (by digest or reference).
    Rm { digest: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    Create {
        #[arg(default_value = "api")]
        name: String,
    },
    Ls,
    Revoke {
        id: i64,
    },
}

static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static JSON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// `--json` was given: answers print as JSON instead of a table.
/// The saved console holds the guest's questions to its terminal (cursor
/// position `ESC[6n`, status `ESC[5n`, device attributes `ESC[c`). Replayed
/// on the user's terminal they get answered, and the answer lands in the
/// shell as typed text. Drop the questions; keep everything else.
pub(crate) fn strip_terminal_queries(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('\x1b') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let q = [
            "\x1b[6n", "\x1b[5n", "\x1b[0c", "\x1b[c", "\x1b[>c", "\x1bZ", "\x1b[?6n",
        ]
        .iter()
        .find(|q| tail.starts_with(**q));
        match q {
            Some(q) => rest = &tail[q.len()..],
            None => {
                out.push('\x1b');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn as_json() -> bool {
    JSON.get().copied().unwrap_or(false)
}

/// What `now` has beyond `seen` (the daemon keeps only the last 256 KiB, so
/// the old text may have lost its head): the part after the old tail.
fn log_news<'a>(seen: &str, now: &'a str) -> &'a str {
    if seen.is_empty() || seen == now {
        return if seen.is_empty() { now } else { "" };
    }
    if let Some(rest) = now.strip_prefix(seen) {
        return rest;
    }
    let mut tail = seen.len().saturating_sub(64);
    while !seen.is_char_boundary(tail) {
        tail += 1;
    }
    match now.rfind(&seen[tail..]) {
        Some(i) => &now[i + seen.len() - tail..],
        None => now,
    }
}

pub(crate) async fn call(c: &Client, m: Method, path: &str, body: Option<Value>) -> Result<Value> {
    let path = &match OWNER.get() {
        Some(o) => {
            let sep = if path.contains('?') { '&' } else { '?' };
            format!("{path}{sep}owner={o}")
        }
        None => path.to_string(),
    };
    let (status, v) = c.request(m, path, body).await?;
    if status >= 400 {
        let d = v
            .get("detail")
            .map(|d| d.to_string())
            .unwrap_or_else(|| "no detail".into());
        let d = d.trim_matches('"');
        let hint = if d.contains("or a default image) required") {
            "\nmsks: there is no default image yet. Get one with: msks image pull   (then: msks create <name>)"
        } else {
            ""
        };
        bail!("{status}: {d}{hint}");
    }
    Ok(v)
}

async fn disk_to_file(c: &Client, path: &str, dest: &std::path::Path) -> Result<()> {
    let mut out = tokio::fs::File::create(dest).await?;
    c.download(path, &mut out).await?;
    Ok(())
}

async fn workspace_bundle(c: &Client, cmd: &WsCmd) -> Result<()> {
    let q = |p: String| match OWNER.get() {
        Some(o) => format!("{p}?owner={o}"),
        None => p,
    };
    match cmd {
        WsCmd::Export { workspace, output } => {
            let row = call(
                c,
                Method::GET,
                &format!("/api/v1/workspaces/{workspace}"),
                None,
            )
            .await?;
            let id = row["id"]
                .as_str()
                .context("no id in the workspace row")?
                .to_string();
            let out = std::path::PathBuf::from(output);
            let dir = out
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let (r, h) = (
                dir.join(format!(".msks-export-{}-root", std::process::id())),
                dir.join(format!(".msks-export-{}-home", std::process::id())),
            );
            let res = async {
                disk_to_file(c, &q(format!("/api/v1/workspaces/{id}/root")), &r).await?;
                disk_to_file(c, &q(format!("/api/v1/workspaces/{id}/home")), &h).await?;
                let ((rs, rn), (hs, hn)) = (bundle::sha256_file(&r)?, bundle::sha256_file(&h)?);
                let m = bundle::manifest_from_row(&row, &rs, &hs);
                bundle::write_bundle(&out, &m, &r, &h)?;
                println!("exported {id} to {output} (root {rn} bytes, home {hn} bytes)");
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let _ = std::fs::remove_file(&r);
            let _ = std::fs::remove_file(&h);
            if res.is_err() {
                let _ = std::fs::remove_file(&out);
            }
            res
        }
        WsCmd::Import {
            bundle: file,
            name,
            copy_allowlist,
        } => {
            let file = std::path::Path::new(file);
            let dir = file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::path::Path::new("."));
            let (doc, r, h) = bundle::read_bundle(file, dir)?;
            let res = async {
                bundle::checked_manifest(&doc)?;
                for (p, k) in [(&r, "root_sha256"), (&h, "home_sha256")] {
                    if bundle::sha256_file(p)?.0 != doc[k].as_str().unwrap_or_default() {
                        bail!("the bundle's {k} does not match its member");
                    }
                }
                let body = bundle::create_body(&doc, name.as_deref(), *copy_allowlist)?;
                let row = match call(c, Method::POST, "/api/v1/workspaces", Some(body)).await {
                    Ok(r) => r,
                    Err(e) if e.to_string().contains("no such image") => {
                        bail!("{e}\nimport the image first (msks image import), then run the workspace import again")
                    }
                    Err(e) => return Err(e),
                };
                let id = row["id"].as_str().context("no id in the created row")?.to_string();
                for (kind, p) in [("root", &r), ("home", &h)] {
                    let f = tokio::fs::File::open(p).await?;
                    let len = f.metadata().await?.len();
                    let up = c.upload(&q(format!("/api/v1/workspaces/{id}/{kind}")), f, len).await;
                    let bad = match up {
                        Ok((st, _)) if st < 400 => None,
                        Ok((st, v)) => Some(format!("{st}: {}", v["detail"].as_str().unwrap_or("no detail"))),
                        Err(e) => Some(e.to_string()),
                    };
                    if let Some(msg) = bad {
                        let del = call(c, Method::DELETE, &format!("/api/v1/workspaces/{id}"), None).await;
                        if del.is_err() {
                            eprintln!("msks: could not remove the half-imported workspace {id}; run: msks rm {id}");
                        }
                        bail!("uploading {kind}: {msg}");
                    }
                }
                println!("imported {id}");
                Ok(())
            }
            .await;
            let _ = std::fs::remove_file(&r);
            let _ = std::fs::remove_file(&h);
            res
        }
    }
}

async fn volume(c: &Client, kind: &str, vc: &VolCmd) -> Result<()> {
    let with_owner = |w: &str| {
        let p = format!("/api/v1/workspaces/{w}/{kind}");
        match OWNER.get() {
            Some(o) => format!("{p}?owner={o}"),
            None => p,
        }
    };
    match vc {
        VolCmd::Export { workspace, output } => {
            let path = with_owner(workspace);
            let n = match output {
                Some(f) => {
                    let part = format!("{f}.part");
                    let mut out = tokio::fs::File::create(&part).await?;
                    let r = c.download(&path, &mut out).await;
                    drop(out);
                    match r {
                        Ok(n) => {
                            tokio::fs::rename(&part, f).await?;
                            n
                        }
                        Err(e) => {
                            let _ = tokio::fs::remove_file(&part).await;
                            return Err(e);
                        }
                    }
                }
                None => c.download(&path, &mut tokio::io::stdout()).await?,
            };
            eprintln!("exported {n} bytes");
        }
        VolCmd::Import { workspace, file } => {
            let f = tokio::fs::File::open(file).await?;
            let len = f.metadata().await?.len();
            let (status, v) = c.upload(&with_owner(workspace), f, len).await?;
            if status >= 400 {
                bail!("{status}: {}", v["detail"].as_str().unwrap_or("no detail"));
            }
            tabular::print(&v, as_json())?;
        }
    }
    Ok(())
}

/// After a resume the guest clock lags by the time it was suspended: set it
/// from the host once (best effort) and tell the daemon.
async fn fix_guest_clock(c: &Client, workspace: &str) {
    if session::set_clock(c, workspace).await {
        let _ = call(
            c,
            Method::POST,
            &format!("/api/v1/workspaces/{workspace}/clock-synced"),
            None,
        )
        .await;
    }
}

/// Before a snapshot: flush and drop the guest's page cache so the freed pages
/// go back to the host through free-page reporting and the snapshot's memory
/// file is mostly holes. Best effort; waits a moment for the reporting.
async fn trim_guest(c: &Client, workspace: &str) {
    if session::quiet(c, workspace, "sync; echo 3 >/proc/sys/vm/drop_caches").await {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// Percent-encode a query value.
fn pct(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn expand_home(p: &str) -> String {
    match (p.strip_prefix('~'), std::env::var("HOME")) {
        (Some(rest), Ok(h)) if rest.is_empty() || rest.starts_with('/') => format!("{h}{rest}"),
        _ => p.to_string(),
    }
}

/// `HOST_PATH:GUEST_PATH[:ro|rw]` as a mounts entry.
pub(crate) fn mount_spec(spec: &str) -> Result<Value> {
    let parts: Vec<&str> = spec.split(':').collect();
    let (host, guest, mode) = match parts.as_slice() {
        [h, g] => (*h, *g, None),
        [h, g, m] => (*h, *g, Some(*m)),
        _ => anyhow::bail!("a mount is HOST_PATH:GUEST_PATH[:ro|rw], got {spec:?}"),
    };
    if let Some(r) = sbx::reserved_guest_root(guest) {
        anyhow::bail!(
            "guest path {guest:?} is or sits under {r}, which the guest reserves{}; use another path, e.g. {}:{}",
            if r.starts_with("/home") {
                " (the home volume / the user's home; a directory below it is fine)"
            } else {
                ""
            },
            host,
            sbx::alternate_guest_path(host)
        );
    }
    let mut m = json!({"host": expand_home(host), "guest": guest});
    if let Some(mode) = mode {
        m["mode"] = mode.into();
    }
    Ok(m)
}

fn mounts_of(row: &Value) -> Vec<Value> {
    row["mounts"].as_array().cloned().unwrap_or_default()
}

async fn mounts_post(c: &Client, path: &str, list: Vec<Value>) -> Result<Value> {
    call(c, Method::POST, path, Some(json!({"mounts": list}))).await
}

fn mounts_line(row: &Value) -> String {
    let label = row["name"].as_str().or(row["id"].as_str()).unwrap_or("-");
    let mounts = mounts_of(row);
    if mounts.is_empty() {
        return format!("{label} mounts nothing");
    }
    let shown: Vec<String> = mounts
        .iter()
        .map(|m| {
            format!(
                "{}:{}:{}",
                m["host"].as_str().unwrap_or("?"),
                m["guest"].as_str().unwrap_or("?"),
                m["mode"].as_str().unwrap_or("rw")
            )
        })
        .collect();
    let mut line = format!("{label} mounts {}", shown.join(", "));
    for i in row["mount_issues"].as_array().into_iter().flatten() {
        line.push_str(&format!(
            "\n  skipped {}: {}",
            i["host"].as_str().unwrap_or("?"),
            i["detail"].as_str().unwrap_or("")
        ));
    }
    if row["mounts_pending"].as_bool() == Some(true) {
        line.push_str(" (next start)");
    }
    line
}

/// `msks image info`: pick the row for a reference (`name:version`, a bare
/// name for its newest version, or a hash / hash prefix) and format it.
fn image_info(rows: &[Value], reference: &str) -> Result<String> {
    let s = |r: &Value, k: &str| r[k].as_str().unwrap_or("").to_string();
    let refname = |r: &Value| format!("{}:{}", s(r, "name"), s(r, "version"));
    let hit = rows
        .iter()
        .find(|r| refname(r) == reference)
        .or_else(|| rows.iter().find(|r| s(r, "hash") == reference))
        .or_else(|| {
            let m: Vec<_> = rows
                .iter()
                .filter(|r| reference.len() >= 6 && s(r, "hash").starts_with(reference))
                .collect();
            (m.len() == 1).then(|| m[0])
        })
        .or_else(|| {
            // A bare name: the newest registered version (rows come newest-first).
            rows.iter().find(|r| s(r, "name") == reference)
        });
    let Some(r) = hit else {
        bail!("no image matches '{reference}'");
    };
    let dash = |v: String, none: &str| if v.is_empty() { none.to_string() } else { v };
    let origin = if s(r, "origin_name").is_empty() {
        refname(r)
    } else {
        format!("{}:{}", s(r, "origin_name"), s(r, "origin_version"))
    };
    let kernel = format!("{} ({})", s(r, "kernel_version"), s(r, "kernel_format"));
    Ok(format!(
        "ref          {}\norigin       {}\nhash         {}\nkernel       {}\narch         {}\n\
         description  {}\ncmdline      {}\nseed         provisioner {}\ndefault      {}\n",
        refname(r),
        origin,
        s(r, "hash"),
        kernel,
        dash(s(r, "arch"), "- (none declared)"),
        dash(s(r, "description"), "- (none baked)"),
        s(r, "cmdline"),
        dash(s(r, "provisioner"), "- (none declared)"),
        if r["default"] == true { "yes" } else { "no" },
    ))
}

fn opt(m: &mut serde_json::Map<String, Value>, k: &str, v: Option<impl Into<Value>>) {
    if let Some(v) = v {
        m.insert(k.into(), v.into());
    }
}

async fn run(mut cli: Cli) -> Result<()> {
    if matches!(cli.format.as_deref(), Some("json" | "yaml")) {
        cli.json = true;
    }
    if cli.format.as_deref() == Some("yaml") {
        let _ = tabular::YAML.set(true);
    }
    let _ = JSON.set(cli.json);
    if let Some(o) = cli.owner.clone() {
        let _ = OWNER.set(o);
    }
    if let Cmd::Completion { shell } = cli.cmd {
        let mut buf = Vec::new();
        clap_complete::generate(shell, &mut Cli::command(), "msks", &mut buf);
        use std::io::Write;
        // A closed pipe is not an error here (`msks completion bash | head`).
        if !matches!(shell, clap_complete::Shell::Zsh) {
            let _ = std::io::stdout().write_all(&buf);
        }
        match shell {
            clap_complete::Shell::Bash => {
                let _ = std::io::stdout().write_all(bash_dynamic(&Cli::command()).as_bytes());
            }
            clap_complete::Shell::Zsh => {
                let t = String::from_utf8_lossy(&buf)
                    .replace(":workspace:_default", ":workspace:_msks_ws")
                    .replace(":reference:_default", ":reference:_msks_images");
                let mut out = std::io::stdout();
                let _ = out.write_all(t.as_bytes());
                let _ = out.write_all(ZSH_DYNAMIC.as_bytes());
            }
            clap_complete::Shell::Fish => {
                let _ = std::io::stdout().write_all(fish_dynamic(&Cli::command()).as_bytes());
            }
            _ => {}
        }
        return Ok(());
    }
    if let Cmd::Names { filter } = &cli.cmd {
        // Tab completion: quiet and quick whatever goes wrong.
        let Ok(c) = Client::from_env() else {
            return Ok(());
        };
        let f = filter.as_deref();
        if f == Some("volumes") {
            if let Ok(d) = volume::volumes_dir() {
                for n in volume::names(&d) {
                    println!("{n}");
                }
            }
            return Ok(());
        }
        if f == Some("settings") {
            for k in settings::KEYS {
                println!("{}", k.0);
            }
            return Ok(());
        }
        if f == Some("agents") {
            // Agents are defined by the images; nothing to suggest.
            println!("shell");
            return Ok(());
        }
        if f == Some("kits") {
            if let Ok(d) = kit::kits_dir() {
                for n in kit::names(&d) {
                    println!("{n}");
                }
            }
            return Ok(());
        }
        let path = match f {
            Some("images") => "/api/v1/images",
            Some("secrets") => "/api/v1/secrets",
            _ => "/api/v1/workspaces",
        };
        let call = call(&c, Method::GET, path, None);
        if let Ok(Ok(v)) = tokio::time::timeout(std::time::Duration::from_secs(2), call).await {
            let mut seen = std::collections::BTreeSet::new();
            for w in v.as_array().into_iter().flatten() {
                let status = w["status"].as_str().unwrap_or("");
                let keep = match f {
                    Some("stopped") => matches!(status, "stopped" | "created"),
                    Some("active") => !matches!(status, "stopped" | "created" | "absent"),
                    _ => true,
                };
                let name = w["name"].as_str().filter(|n| !n.is_empty());
                let name = if matches!(f, Some("images" | "secrets")) {
                    name
                } else {
                    name.or(w["id"].as_str())
                };
                if keep
                    && let Some(n) = name
                    && seen.insert(n.to_string())
                {
                    println!("{n}");
                }
            }
        }
        return Ok(());
    }
    let c = Client::from_env()?;
    let ws = |w: &str, tail: &str| format!("/api/v1/workspaces/{w}{tail}");
    // The sbx-shaped verbs become the ssh ones (agent sessions).
    if matches!(
        cli.cmd,
        Cmd::Exec { .. }
            | Cmd::Run { .. }
            | Cmd::Prune { .. }
            | Cmd::Agent { .. }
            | Cmd::Attach { .. }
    ) {
        cli.cmd = sbx::translate(&c, std::mem::replace(&mut cli.cmd, Cmd::Health)).await?;
    }
    if let Cmd::Proxy(pc) = cli.cmd {
        let out = match pc {
            ProxyCmd::Add {
                workspace,
                spec: Some(spec),
                ..
            } => publish_port(&c, &workspace, &spec).await?,
            ProxyCmd::Add {
                workspace,
                spec: None,
                local,
                remote,
                label,
            } => {
                let body = match (local, remote) {
                    (Some(s), None) => proxy_spec("forward", &s, label)?,
                    (None, Some(s)) => proxy_spec("remote", &s, label)?,
                    _ => bail!("give exactly one of -L or -R"),
                };
                call(&c, Method::POST, &ws(&workspace, "/proxies"), Some(body)).await?
            }
            ProxyCmd::Ls { workspace } => {
                let v = match workspace {
                    Some(w) => call(&c, Method::GET, &ws(&w, "/proxies"), None).await?,
                    None => call(&c, Method::GET, "/api/v1/proxies", None).await?,
                };
                if let Some(rows) = v.as_array().filter(|a| !a.is_empty())
                    && !as_json()
                    && tabular::color_on()
                {
                    println!("{}", tabular::pretty_proxies(rows));
                    return Ok(());
                }
                v
            }
            ProxyCmd::Rm { workspace, target } if target.contains(':') => {
                unpublish_port(&c, &workspace, &target).await?
            }
            ProxyCmd::Rm { workspace, target } => {
                let id: i64 = target.parse().map_err(|_| {
                    anyhow::anyhow!("{target:?} is neither a proxy id nor a HOST:SANDBOX port")
                })?;
                call(
                    &c,
                    Method::DELETE,
                    &ws(&workspace, &format!("/proxies/{id}")),
                    None,
                )
                .await?
            }
        };
        tabular::print(&out, as_json())?;
        return Ok(());
    }
    if let Cmd::Secret(sc) = cli.cmd {
        return secret::run(&c, sc).await;
    }
    if let Cmd::Login(a) = cli.cmd {
        return login::run_login(&c, a).await;
    }
    if let Cmd::Egress(ec) = cli.cmd {
        return egress::run(&c, ec).await;
    }
    if let Cmd::HostTool(hc) = cli.cmd {
        return match hc {
            host_tool::HostToolCmd::Shim { workspace, tools } => {
                host_tool::shim(&c, &workspace, &tools, false).await
            }
            host_tool::HostToolCmd::Unshim { workspace, tools } => {
                host_tool::shim(&c, &workspace, &tools, true).await
            }
            other => host_tool::run(&c, other).await,
        };
    }
    if let Cmd::Policy(pc) = cli.cmd {
        return policy::run(&c, pc).await;
    }
    if let Cmd::Events { count } = cli.cmd {
        return events(&c, count).await;
    }
    if let Cmd::Image {
        cmd: ImageCmd::Check { archive },
    } = &cli.cmd
    {
        let tmp = std::env::temp_dir().join(format!("msks-image-check-{}", std::process::id()));
        let r = msks_images::import_archive(std::path::Path::new(archive), &tmp, None, None);
        let _ = std::fs::remove_dir_all(&tmp);
        let rec = r.map_err(|e| anyhow::anyhow!("{archive}: {e}"))?;
        println!(
            "layout ok: {} {} (kernel {} {}), initrd and rootfs present",
            rec.name, rec.version, rec.kernel_version, rec.kernel_format
        );
        eprintln!(
            "msks: only the archive layout was checked; booting the image (the guest contract) needs KVM and is not done"
        );
        return Ok(());
    }
    if let Cmd::Mcp(mc) = &cli.cmd
        && !matches!(mc, mcp::McpCmd::Load { .. } | mcp::McpCmd::Unload { .. })
        && let Cmd::Mcp(mc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return mcp::run(mc, as_json());
    }
    if let Cmd::Skills(sc) = &cli.cmd
        && !matches!(
            sc,
            skills::SkillsCmd::Load { .. } | skills::SkillsCmd::Unload { .. }
        )
        && let Cmd::Skills(sc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return skills::run_host(sc, as_json());
    }
    if let Cmd::Logout { .. } = &cli.cmd {
        return login::run_logout();
    }
    if let Cmd::Kit(_) = &cli.cmd
        && let Cmd::Kit(kc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return kit::run_host(kc, as_json());
    }
    if let Cmd::Volume(_) = &cli.cmd
        && let Cmd::Volume(vc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return volume::run(vc, as_json()).await;
    }
    if let Cmd::Env { .. } = &cli.cmd
        && let Cmd::Env { file, cmd } = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return envfile::run(cmd, file.as_deref());
    }
    if let Cmd::Daemon(_) = &cli.cmd
        && let Cmd::Daemon(dc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return daemon::run(dc);
    }
    if let Cmd::Settings(_) = &cli.cmd
        && let Cmd::Settings(sc) = std::mem::replace(&mut cli.cmd, Cmd::Health)
    {
        return settings::run(sc, as_json());
    }
    if let Cmd::Doctor { args } = &cli.cmd {
        let exe = std::env::current_exe()?;
        let sib = exe.with_file_name("msksd");
        let prog = if sib.exists() { sib } else { "msksd".into() };
        if cli.format.as_deref() == Some("github-issue") {
            let o = std::process::Command::new(&prog)
                .arg("doctor")
                .args(args)
                .output()
                .with_context(|| format!("cannot run {}", prog.display()))?;
            let text = String::from_utf8_lossy(&o.stdout).into_owned()
                + &String::from_utf8_lossy(&o.stderr);
            let text: String = text.chars().filter(|c| *c != '\u{1b}').collect();
            println!(
                "<!-- msks diagnose --format github-issue -->\n**msks** {}\n\n<details><summary>msks doctor</summary>\n\n```\n{}\n```\n</details>",
                env!("CARGO_PKG_VERSION"),
                text.trim_end()
            );
            std::process::exit(o.status.code().unwrap_or(1));
        }
        let st = std::process::Command::new(&prog)
            .arg("doctor")
            .args(args)
            .status()
            .with_context(|| format!("cannot run {}", prog.display()))?;
        std::process::exit(st.code().unwrap_or(1));
    }
    if let Cmd::Version = &cli.cmd {
        println!("msks {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Cmd::Setup { args } = &cli.cmd {
        return run_msksd_as_root("installing msks", &["setup"], args);
    }
    if let Cmd::Uninstall { args } = &cli.cmd {
        return run_msksd_as_root("removing msks", &["setup", "--uninstall"], args);
    }
    if let Cmd::Cp {
        src,
        dst,
        follow_link,
    } = &cli.cmd
    {
        return cp::run(&c, src, dst, *follow_link).await;
    }
    if let Cmd::Workspace(wc) = &cli.cmd {
        return workspace_bundle(&c, wc).await;
    }
    if let Cmd::Home(vc) | Cmd::Root(vc) = &cli.cmd {
        let kind = if matches!(cli.cmd, Cmd::Home(_)) {
            "home"
        } else {
            "root"
        };
        return volume(&c, kind, vc).await;
    }
    if let Cmd::Ssh { workspace, args } = &cli.cmd {
        let mut opts = session::parse(args)?;
        let row = call(&c, Method::GET, &ws(workspace, ""), None).await?;
        opts.user = session::login_user(opts.user.as_deref(), &row);
        let id = row["id"].as_str().unwrap_or(workspace).to_string();
        let clock = call(&c, Method::GET, &ws(workspace, "/clock-synced"), None).await;
        if clock.is_ok_and(|v| v["stale"] == true) {
            fix_guest_clock(&c, workspace).await;
        }
        // Only a shell is a session; a remote command is a connection.
        let guard = opts.command.is_empty().then(|| {
            sshsessions::Session::open(&sshsessions::state_dir(), &id, sshsessions::HEARTBEAT)
        });
        let code = session::run(&c, workspace, &opts).await;
        drop(guard);
        std::process::exit(code?);
    }
    if let Cmd::Tui = &cli.cmd {
        return tui::run(&c).await;
    }
    if let Cmd::Logs {
        workspace,
        tail,
        follow,
    } = &cli.cmd
    {
        let q = tail.map(|n| format!("?tail={n}")).unwrap_or_default();
        let path = ws(workspace, &format!("/logs{q}"));
        let v = call(&c, Method::GET, &path, None).await?;
        if cli.json {
            println!("{}", serde_json::to_string_pretty(&v)?);
            return Ok(());
        }
        let mut seen = v["log"].as_str().unwrap_or_default().to_string();
        print!("{}", strip_terminal_queries(&seen));
        if *follow {
            use std::io::Write;
            let full = ws(workspace, "/logs");
            loop {
                std::io::stdout().flush().ok();
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let Ok(v) = call(&c, Method::GET, &full, None).await else {
                    continue;
                };
                let now = v["log"].as_str().unwrap_or_default().to_string();
                print!("{}", strip_terminal_queries(log_news(&seen, &now)));
                // Remember only the end: the daemon trims the head of the file.
                seen = now;
            }
        }
        return Ok(());
    }
    match std::mem::replace(&mut cli.cmd, Cmd::Health) {
        Cmd::Ttl(t) => return timers::run_ttl(&c, t, as_json()).await,
        Cmd::Schedule(t) => return timers::run_schedule(&c, t, as_json()).await,
        other => cli.cmd = other,
    }
    if let Cmd::Forward {
        workspace,
        port,
        listen,
    } = &cli.cmd
    {
        let path = ws(workspace, &format!("/forward/{port}"));
        return forward::run(c, path, listen.clone()).await;
    }
    let out = match cli.cmd {
        Cmd::Events { .. }
        | Cmd::Egress(_)
        | Cmd::Policy(_)
        | Cmd::HostTool(_)
        | Cmd::Exec { .. }
        | Cmd::Cp { .. }
        | Cmd::Run { .. }
        | Cmd::Prune { .. }
        | Cmd::Completion { .. }
        | Cmd::Volume(_)
        | Cmd::Kit(_)
        | Cmd::Ttl(_)
        | Cmd::Schedule(_)
        | Cmd::Secret(_)
        | Cmd::Login(_)
        | Cmd::Logout { .. }
        | Cmd::Proxy(_)
        | Cmd::Forward { .. }
        | Cmd::Ssh { .. }
        | Cmd::Agent { .. }
        | Cmd::Attach { .. }
        | Cmd::Home(_)
        | Cmd::Root(_)
        | Cmd::Workspace(_)
        | Cmd::Doctor { .. }
        | Cmd::Settings(_)
        | Cmd::Daemon(_)
        | Cmd::Env { .. }
        | Cmd::Uninstall { .. }
        | Cmd::Setup { .. }
        | Cmd::Version
        | Cmd::Names { .. }
        | Cmd::Tui
        | Cmd::Logs { .. } => {
            unreachable!()
        }
        Cmd::Mcp(mc) => {
            let (ws, script, verb) = match mc {
                mcp::McpCmd::Load { workspace, name } => {
                    (workspace, mcp::load_script(&mcp::pick(&name)?), "loaded")
                }
                mcp::McpCmd::Unload { workspace, name } => {
                    let names: Vec<String> = match name {
                        Some(n) => vec![n],
                        None => mcp::load().keys().cloned().collect(),
                    };
                    (workspace, mcp::unload_script(&names), "unloaded")
                }
                _ => unreachable!(),
            };
            if !session::quiet(&c, &ws, &script).await {
                bail!(
                    "could not apply the MCP servers in {ws} (is it running, with an agent that supports MCP?)"
                );
            }
            json!({"workspace": ws, "result": verb})
        }
        Cmd::Skills(sc) => skills::run_client(&c, sc).await?,
        Cmd::Health => call(&c, Method::GET, "/api/v1/health", None).await?,
        Cmd::Create {
            name,
            image,
            kernel,
            rootfs,
            initrd,
            cmdline,
            cpus,
            mem_mib,
            root_mib,
            home_mib,
            user_data_file,
            ssh_key,
            user,
            shares,
            mut volumes,
            ttl,
            kits,
            skills,
            skills_dir,
        } => {
            let kit = if kits.is_empty() {
                None
            } else {
                Some(kit::load_all(&kits)?)
            };
            let (mut image, mut cpus, mut mem_mib, mut ttl, mut skills) =
                (image, cpus, mem_mib, ttl, skills);
            if let Some(k) = &kit {
                image = image.or(k.image.clone());
                cpus = cpus.or(k.cpus);
                mem_mib = mem_mib.or(k.mem_mib);
                ttl = ttl.or(k.ttl.clone());
                if skills == "off" {
                    skills = k.skills.clone().unwrap_or(skills);
                }
                volumes.extend(
                    k.volumes
                        .iter()
                        .filter(|v| !volumes.contains(v))
                        .cloned()
                        .collect::<Vec<_>>(),
                );
            }
            let ttl_secs = match &ttl {
                Some(t) => Some(
                    msks_core::sched::parse_duration(t)
                        .map_err(anyhow::Error::msg)?
                        .max(1),
                ),
                None => None,
            };
            let mut m = serde_json::Map::new();
            let mut list: Vec<Value> = shares
                .iter()
                .map(|s| mount_spec(s))
                .collect::<Result<_>>()?;
            for v in &volumes {
                list.push(mount_spec(&volume::share_text(v)?)?);
            }
            list.extend(skills::skills_mount(&skills, &skills_dir)?);
            if !list.is_empty() {
                m.insert("mounts".into(), Value::Array(list));
            }
            m.insert("name".into(), name.into());
            if let Some(f) = user_data_file {
                let text = if f == "-" {
                    let mut t = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)?;
                    t
                } else {
                    std::fs::read_to_string(&f)
                        .with_context(|| format!("cannot read the user-data file {f}"))?
                };
                m.insert("user_data".into(), text.into());
            }
            if let Some(k) = ssh_key {
                let line = if k == "-" {
                    let mut t = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)?;
                    one_pubkey_line(&t)?
                } else {
                    match std::fs::read_to_string(&k) {
                        Ok(t) => t.trim().to_string(),
                        Err(_) => k,
                    }
                };
                m.insert("ssh_pubkey".into(), line.into());
            } else if let Some(line) = configured_pubkey()? {
                m.insert("ssh_pubkey".into(), line.into());
            } else {
                // Nothing configured and no ~/.ssh key: make msks' own key.
                let k = identity::generate_dedicated()?;
                eprintln!(
                    "msks: no ssh key found; generated {k} (ed25519, no passphrase) for your workspaces.\n      \
                     To use another key: identity_file in ~/.config/msks/msks.yaml or MSKSC_IDENTITY_FILE."
                );
                let text = std::fs::read_to_string(format!("{k}.pub"))?;
                m.insert("ssh_pubkey".into(), one_pubkey_line(&text)?.into());
            }
            opt(&mut m, "user", user);
            opt(&mut m, "image", image);
            opt(&mut m, "kernel", kernel);
            opt(&mut m, "rootfs", rootfs);
            opt(&mut m, "initrd", initrd);
            opt(&mut m, "cmdline", cmdline);
            opt(&mut m, "cpus", cpus);
            opt(&mut m, "mem_mib", mem_mib);
            opt(&mut m, "root_mib", root_mib);
            opt(&mut m, "home_mib", home_mib);
            let v = call(
                &c,
                Method::POST,
                "/api/v1/workspaces",
                Some(Value::Object(m)),
            )
            .await?;
            if let Some(secs) = ttl_secs {
                let id = v["id"].as_str().unwrap_or_default();
                call(
                    &c,
                    Method::PUT,
                    &ws(id, "/ttl"),
                    Some(json!({"seconds": secs, "action": "stop"})),
                )
                .await?;
            }
            if let Some(k) = &kit {
                let id = v["id"].as_str().unwrap_or_default().to_string();
                let hosts = kit::hosts(k);
                if !hosts.is_empty() {
                    egress::allow_hosts(&c, &id, &hosts).await?;
                    eprintln!(
                        "msks: kit {} allows network access to {}",
                        k.name,
                        hosts.join(", ")
                    );
                }
                if kit::guest_script(k).is_some() {
                    // The guest script needs a running guest: boot, apply, stop again.
                    eprintln!("msks: applying kit {} in the guest...", k.name);
                    call(&c, Method::POST, &ws(&id, "/start"), None).await?;
                    let r = kit::apply_in_guest(&c, &id, k).await;
                    call(&c, Method::POST, &ws(&id, "/stop"), None).await?;
                    r?;
                }
            }
            if !cli.json
                && let Some(h) = v["image_hash"].as_str().filter(|h| !h.is_empty())
                && let Ok(r) = call(&c, Method::GET, &format!("/api/v1/images/{h}/agent"), None).await
                && r["agent"] == false
            {
                eprintln!(
                    "warning: image {} has no guest agent (msks-guestd): `msks shell` and `msks agent` will not get in. Use an image built for msks (`msks image ls`, `msks template build`).",
                    v["image_hash"].as_str().unwrap_or("").chars().take(12).collect::<String>()
                );
            }
            if !cli.json
                && v["egress_mode"] == "static"
                && std::io::IsTerminal::is_terminal(&std::io::stderr())
            {
                eprintln!(
                    "network: closed except {} hosts (packages, GitHub, LLM APIs); more: msks egress allow {} <host>",
                    v["egress_allowlist"].as_array().map_or(0, Vec::len),
                    v["name"].as_str().unwrap_or("<workspace>")
                );
            }
            if !cli.json && tabular::color_on() {
                println!("{}", tabular::pretty_info(&v));
                return Ok(());
            }
            v
        }
        Cmd::Mount { workspace, spec } => {
            let row = call(&c, Method::GET, &ws(&workspace, ""), None).await?;
            let mut list = mounts_of(&row);
            list.push(mount_spec(&spec)?);
            let fresh = mounts_post(&c, &ws(&workspace, "/mounts"), list).await?;
            println!("{}", mounts_line(&fresh));
            return Ok(());
        }
        Cmd::Umount { workspace, host } => {
            let row = call(&c, Method::GET, &ws(&workspace, ""), None).await?;
            let wanted = expand_home(&host);
            if !wanted.starts_with('/') {
                anyhow::bail!("umount takes a host path (~ expands)");
            }
            let wanted = wanted.trim_end_matches('/').to_string();
            let list = mounts_of(&row);
            let kept: Vec<Value> = list
                .iter()
                .filter(|m| m["host"].as_str() != Some(wanted.as_str()))
                .cloned()
                .collect();
            if kept.len() == list.len() {
                anyhow::bail!("workspace {workspace} mounts no {host:?}");
            }
            let fresh = mounts_post(&c, &ws(&workspace, "/mounts"), kept).await?;
            println!("{}", mounts_line(&fresh));
            return Ok(());
        }
        Cmd::Ls { quiet } => {
            let v = call(&c, Method::GET, "/api/v1/workspaces", None).await?;
            if quiet {
                for w in v.as_array().into_iter().flatten() {
                    println!("{}", w["name"].as_str().unwrap_or_default());
                }
                return Ok(());
            }
            if cli.json {
                println!("{}", tabular::dump(&v)?);
                return Ok(());
            }
            let pretty = tabular::color_on();
            if pretty && v.as_array().is_some_and(|a| !a.is_empty()) {
                println!("{}", tabular::pretty_ls(v.as_array().unwrap()));
            }
            for w in v.as_array().into_iter().flatten() {
                let s = |k: &str| w.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
                if !pretty {
                    println!("{:<24} {:<10} {}", s("name"), s("status"), s("id"));
                }
                for line in w["warnings"].as_array().into_iter().flatten() {
                    eprintln!("warning: {}: {}", s("name"), line.as_str().unwrap_or(""));
                }
            }
            if let Ok(expected) = std::env::var("MSKSC_EXPECTED_IMAGE")
                && !expected.is_empty()
                && let Ok(h) = call(&c, Method::GET, "/api/v1/health", None).await
                && let Some(n) = stale_image_notice(&expected, &h)
            {
                eprintln!("{n}");
            }
            return Ok(());
        }
        Cmd::Key { workspace } => {
            let v = call(&c, Method::GET, &ws(&workspace, "/ssh-key"), None).await?;
            println!("{}", v["public_key"].as_str().unwrap_or_default());
            return Ok(());
        }
        Cmd::Info { workspace } => {
            let v = call(&c, Method::GET, &ws(&workspace, ""), None).await?;
            if !cli.json && tabular::color_on() {
                println!("{}", tabular::pretty_info(&v));
                return Ok(());
            }
            v
        }
        Cmd::Start { workspace, cold } => {
            let path = if cold { "/start?cold=1" } else { "/start" };
            call(&c, Method::POST, &ws(&workspace, path), None).await?
        }
        Cmd::Suspend { workspace, trim } => {
            if trim {
                trim_guest(&c, &workspace).await;
            }
            call(&c, Method::POST, &ws(&workspace, "/suspend"), None).await?
        }
        Cmd::Stop {
            workspace,
            suspend,
            trim,
        } => {
            if suspend && trim {
                trim_guest(&c, &workspace).await;
            }
            let path = if suspend { "/stop?suspend=1" } else { "/stop" };
            call(&c, Method::POST, &ws(&workspace, path), None).await?
        }
        Cmd::Reset { workspace } => call(&c, Method::POST, &ws(&workspace, "/reset"), None).await?,
        Cmd::Rm { workspace } => {
            if let Some(id) = call(&c, Method::GET, &ws(&workspace, ""), None).await?["id"].as_str() {
                sbx::revoke_minted(&c, id).await;
            }
            call(&c, Method::DELETE, &ws(&workspace, ""), None).await?
        }
        Cmd::Rename {
            workspace,
            new_name,
        } => {
            call(
                &c,
                Method::POST,
                &ws(&workspace, "/rename"),
                Some(json!({"name": new_name})),
            )
            .await?
        }
        Cmd::Clone {
            workspace,
            new_name,
            copy_allowlist,
        } => {
            call(
                &c,
                Method::POST,
                &ws(&workspace, "/clone"),
                Some(json!({"name": new_name, "copy_allowlist": copy_allowlist})),
            )
            .await?
        }
        Cmd::Resize {
            workspace,
            root_mib,
            home_mib,
            cpus,
            mem_mib,
        } => {
            let mut m = serde_json::Map::new();
            opt(&mut m, "root_mib", root_mib);
            opt(&mut m, "home_mib", home_mib);
            opt(&mut m, "cpus", cpus);
            opt(&mut m, "mem_mib", mem_mib);
            call(
                &c,
                Method::POST,
                &ws(&workspace, "/resize"),
                Some(Value::Object(m)),
            )
            .await?
        }
        Cmd::Storage => {
            let v = call(&c, Method::GET, "/api/v1/storage", None).await?;
            if !as_json() {
                println!("{}", tabular::pretty_df(&v));
                return Ok(());
            }
            v
        }
        Cmd::Image { cmd } => match cmd {
            ImageCmd::Check { .. } => unreachable!(),
            ImageCmd::Ls => {
                let v = call(&c, Method::GET, "/api/v1/images", None).await?;
                if v.as_array().is_some_and(|a| a.is_empty()) && !as_json() {
                    eprintln!(
                        "msks: no images yet. Get one with: msks image pull   (or build one: scripts/build-image.sh base)"
                    );
                }
                if let Some(rows) = v.as_array().filter(|a| !a.is_empty())
                    && !as_json()
                    && tabular::color_on()
                {
                    println!("{}", tabular::pretty_images(rows));
                    return Ok(());
                }
                v
            }
            ImageCmd::Info { reference } => {
                let v = call(&c, Method::GET, "/api/v1/images", None).await?;
                let rows = v.as_array().cloned().unwrap_or_default();
                print!("{}", image_info(&rows, &reference)?);
                return Ok(());
            }
            ImageCmd::Import {
                source,
                name,
                version,
                sha256,
            } => {
                // A local file is streamed by the client: the daemon runs as
                // its own account and often cannot enter the user's home.
                let is_url = source.starts_with("http://") || source.starts_with("https://");
                if !is_url {
                    if let Ok(f) = tokio::fs::File::open(&source).await
                        && let Ok(meta) = f.metadata().await
                        && meta.is_file()
                    {
                        let mut qs = vec![];
                        for (k, v) in [("name", &name), ("version", &version)] {
                            if let Some(v) = v {
                                qs.push(format!("{k}={}", pct(v)));
                            }
                        }
                        let path = if qs.is_empty() {
                            "/api/v1/images/upload".to_string()
                        } else {
                            format!("/api/v1/images/upload?{}", qs.join("&"))
                        };
                        match c.upload_as(Method::POST, &path, f, meta.len()).await {
                            Ok((status, v)) if status < 400 => {
                                tabular::print(&v, as_json())?;
                                return Ok(());
                            }
                            // An older daemon has no upload route (it answers 404/405 and may
                            // cut the connection mid-body): use the path.
                            Ok((404 | 405, _)) | Err(_) => eprintln!(
                                "msks: the running daemon does not accept uploads (it is older than this client); \
                                 trying by path. After installing, restart it: sudo systemctl restart msksd"
                            ),
                            Ok((status, v)) => {
                                bail!("{status}: {}", v["detail"].as_str().unwrap_or("no detail"))
                            }
                        }
                    }
                }
                let mut m = serde_json::Map::new();
                m.insert("source".into(), source.into());
                opt(&mut m, "sha256", sha256);
                opt(&mut m, "name", name);
                opt(&mut m, "version", version);
                call(&c, Method::POST, "/api/v1/images", Some(Value::Object(m))).await?
            }
            ImageCmd::Pull {
                name,
                catalog,
                list,
            } => {
                if list {
                    let path = match &catalog {
                        Some(u) => format!("/api/v1/images/catalog?catalog={}", pct(u)),
                        None => "/api/v1/images/catalog".to_string(),
                    };
                    let v = call(&c, Method::GET, &path, None).await?;
                    v["images"].clone()
                } else {
                    let mut m = serde_json::Map::new();
                    opt(&mut m, "name", name);
                    opt(&mut m, "catalog", catalog);
                    eprintln!(
                        "msks: downloading the image (the daemon fetches and checks its sha256)…"
                    );
                    call(
                        &c,
                        Method::POST,
                        "/api/v1/images/pull",
                        Some(Value::Object(m)),
                    )
                    .await?
                }
            }
            ImageCmd::Default { reference, clear } => {
                if clear {
                    call(&c, Method::DELETE, "/api/v1/images/default", None).await?
                } else {
                    let r = reference.ok_or_else(|| anyhow::anyhow!("give a ref or --clear"))?;
                    call(
                        &c,
                        Method::POST,
                        "/api/v1/images/default",
                        Some(json!({"ref": r})),
                    )
                    .await?
                }
            }
            ImageCmd::Build {
                file,
                tag,
                open_network,
                verbose,
            } => {
                build::run(
                    &c,
                    build::Args {
                        file: file.into(),
                        tag,
                        open_network,
                        verbose,
                    },
                )
                .await?
            }
            ImageCmd::Save {
                workspace,
                name,
                version,
            } => {
                let mut b = json!({"workspace": workspace, "name": name});
                if let Some(v) = version {
                    b["version"] = json!(v);
                }
                call(&c, Method::POST, "/api/v1/images/save", Some(b)).await?
            }
            ImageCmd::Rename {
                digest,
                name,
                version,
            } => {
                let mut m = serde_json::Map::new();
                opt(&mut m, "name", name);
                opt(&mut m, "version", version);
                call(
                    &c,
                    Method::PATCH,
                    &format!("/api/v1/images/{digest}"),
                    Some(Value::Object(m)),
                )
                .await?
            }
            ImageCmd::Prune { dry_run } => {
                let images = call(&c, Method::GET, "/api/v1/images", None).await?;
                let wss = call(&c, Method::GET, "/api/v1/workspaces", None).await?;
                let used: std::collections::HashSet<String> = wss
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|w| w["image_ref"].as_str().map(String::from))
                    .collect();
                let mut gone = Vec::new();
                for i in images.as_array().into_iter().flatten() {
                    let r = format!(
                        "{}:{}",
                        i["name"].as_str().unwrap_or_default(),
                        i["version"].as_str().unwrap_or_default()
                    );
                    if i["default"].as_bool().unwrap_or(false) || used.contains(&r) {
                        continue;
                    }
                    let Some(h) = i["hash"].as_str() else {
                        continue;
                    };
                    if !dry_run {
                        call(&c, Method::DELETE, &format!("/api/v1/images/{h}"), None).await?;
                    }
                    gone.push(r);
                }
                json!({"removed": !dry_run, "images": gone})
            }
            ImageCmd::Rm { digest } => {
                call(
                    &c,
                    Method::DELETE,
                    &format!("/api/v1/images/{digest}"),
                    None,
                )
                .await?
            }
        },
        Cmd::Tokens { cmd } => match cmd {
            TokenCmd::Create { name } => {
                call(
                    &c,
                    Method::POST,
                    "/api/v1/tokens",
                    Some(json!({"name": name})),
                )
                .await?
            }
            TokenCmd::Ls => call(&c, Method::GET, "/api/v1/tokens", None).await?,
            TokenCmd::Revoke { id } => {
                call(&c, Method::DELETE, &format!("/api/v1/tokens/{id}"), None).await?
            }
        },
    };
    let mut out = out;
    if !as_json() {
        split_warnings(&mut out);
    }
    tabular::print(&out, as_json())?;
    Ok(())
}

/// Daemon warnings on a workspace row (`warnings`, a msks-rs extension) go to
/// stderr as `warning: ...` lines instead of a table row. JSON keeps them.
fn split_warnings(v: &mut Value) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(split_warnings),
        Value::Object(o) => {
            if let Some(Value::Array(w)) = o.remove("warnings") {
                let who = o.get("name").and_then(Value::as_str).unwrap_or("workspace");
                for line in w.iter().filter_map(Value::as_str) {
                    eprintln!("warning: {who}: {line}");
                }
            }
        }
        _ => {}
    }
}

async fn events(c: &Client, count: Option<usize>) -> Result<()> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let mut sock = c.websocket("/api/v1/events").await?;
    let mut seen = 0usize;
    while let Some(m) = sock.next().await {
        match m? {
            Message::Text(t) => {
                println!("{t}");
                seen += 1;
                if count.is_some_and(|n| seen >= n) {
                    break;
                }
            }
            Message::Close(f) => {
                if let Some(f) = f
                    && u16::from(f.code) == 4401
                {
                    bail!("unauthorized (4401)");
                }
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

fn main() {
    // A closed stdout (`msks ls | head`) ends the process quietly, as with any
    // Unix tool, instead of a panic message. SIGPIPE stays ignored: a daemon
    // socket closing mid-request must stay an error, not a silent death.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if text.contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
    let cli = help::parse();
    if let Err(e) = config::apply(cli.daemon.as_deref(), cli.config.as_deref()) {
        eprintln!("msks: {e:#}");
        std::process::exit(1);
    }
    settings::apply();
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    if let Err(e) = rt.block_on(run(cli)) {
        eprintln!("{}", friendly_error(&format!("{e:#}"), stderr_is_tty()));
        std::process::exit(1);
    }
    // A finished session leaves a read of stdin pending in a blocking thread;
    // dropping the runtime would wait for the next Enter. Do not wait.
    rt.shutdown_background();
}

/// Run `msksd <pre…> <args…>` as root (through sudo when needed); exits with its status.
fn run_msksd_as_root(what: &str, pre: &[&str], args: &[String]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let sib = exe.with_file_name("msksd");
    let prog = if sib.exists() { sib } else { "msksd".into() };
    // SAFETY: plain identity query.
    let root = unsafe { client_euid() } == 0;
    let mut cmd = if root {
        std::process::Command::new(&prog)
    } else {
        eprintln!("msks: {what} needs root; running it through sudo");
        let mut s = std::process::Command::new("sudo");
        s.arg(&prog);
        s
    };
    let st = cmd
        .args(pre)
        .args(args)
        .status()
        .with_context(|| format!("cannot run {}", prog.display()))?;
    std::process::exit(st.code().unwrap_or(1));
}

fn stderr_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

/// On a terminal an API error reads as the daemon's own sentence ("no such
/// workspace"), without the `msks:` prefix or the HTTP status. Piped output
/// keeps `msks: 404: …` so scripts can match it.
fn friendly_error(msg: &str, tty: bool) -> String {
    if !tty {
        return format!("msks: {msg}");
    }
    let rest = match msg.split_once(": ") {
        Some((code, rest)) if code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => return format!("msks: {msg}"),
    };
    rest.to_string()
}

#[cfg(test)]
mod friendly_tests {
    use super::friendly_error;
    #[test]
    fn terminal_errors_drop_the_prefix_and_status() {
        assert_eq!(
            friendly_error("404: no such workspace", true),
            "no such workspace"
        );
        assert_eq!(
            friendly_error("404: no such workspace", false),
            "msks: 404: no such workspace"
        );
        assert_eq!(
            friendly_error("connection refused", true),
            "msks: connection refused"
        );
    }
}

#[cfg(test)]
mod image_info_tests {
    use super::*;

    #[test]
    fn info_picks_by_ref_name_and_hash_prefix() {
        let rows = vec![
            json!({"name":"alpine","version":"3.22","hash":"aabbccddeeff","origin_name":"","origin_version":"",
                   "kernel_version":"6.12","kernel_format":"bzImage","cmdline":"c","default":true,
                   "provisioner":"script","description":"d","arch":"x86_64"}),
            json!({"name":"alpine","version":"3.21","hash":"112233445566","default":false}),
        ];
        let t = image_info(&rows, "alpine:3.21").unwrap();
        assert!(t.starts_with("ref          alpine:3.21\n"), "{t}");
        assert!(image_info(&rows, "alpine").unwrap().contains("alpine:3.22"));
        assert!(
            image_info(&rows, "aabbcc")
                .unwrap()
                .contains("default      yes")
        );
        assert!(image_info(&rows, "nope").is_err());
        let t = image_info(&rows, "alpine:3.22").unwrap();
        assert!(t.contains("seed         provisioner script"));
        assert!(t.contains("kernel       6.12 (bzImage)"));
    }
}

/// The one-line drift notice of `msks ls` (the original's, #160): both the
/// expected reference and the image the daemon's /health names must be known
/// and differ. An unknown side (or a /health without a string image) is silent.
fn stale_image_notice(expected: &str, health: &Value) -> Option<String> {
    let image = health.get("image")?.as_str()?;
    if expected.is_empty() || image.is_empty() || image == expected {
        return None;
    }
    let base = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    Some(format!(
        "msks: daemon serves a different image: {}; the expected reference is {}; align them by restarting the daemon on the expected image",
        base(image),
        base(expected)
    ))
}

/// The operator's configured public key for a create without `--ssh-key`:
/// the file `pubkey_file` / `MSKSC_PUBKEY_FILE` names; else the public half of
/// `identity_file` / `MSKSC_IDENTITY_FILE` (its `.pub` sibling, or what
/// `ssh-keygen -y` derives). A named file that cannot be read is an error, not a
/// silent skip; nothing configured gives `None`.
fn configured_pubkey() -> Result<Option<String>> {
    let env = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    if let Some(f) = env("MSKSC_PUBKEY_FILE") {
        let text = std::fs::read_to_string(&f).with_context(|| {
            format!("cannot read the public key file {f} (pubkey_file / MSKSC_PUBKEY_FILE)")
        })?;
        return one_pubkey_line(&text).map(Some);
    }
    if let Some(f) = identity::identity_file() {
        if env("MSKSC_IDENTITY_FILE").is_none() && identity::has_passphrase(&f) {
            eprintln!(
                "msks: using {f}, which has a passphrase; msks cannot unlock it, so anything that signs or decrypts with it will fail.\n      \
                 For no prompts, let msks make its own key (move this one aside) or set identity_file to another key."
            );
        }
        if let Ok(text) = std::fs::read_to_string(format!("{f}.pub")) {
            return one_pubkey_line(&text).map(Some);
        }
        if let Some(line) = identity::public_line(&f) {
            return one_pubkey_line(&line).map(Some);
        }
        anyhow::bail!(
            "cannot derive the public key of the identity file {f}: no {f}.pub and the key could not be read (passphrase?); \
             point pubkey_file / MSKSC_PUBKEY_FILE at the public half or pass --ssh-key"
        );
    }
    Ok(None)
}

/// Exactly one non-empty line with at least `algorithm key`.
fn one_pubkey_line(text: &str) -> Result<String> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 1 {
        anyhow::bail!(
            "the public key file must carry exactly one line (found {})",
            lines.len()
        );
    }
    let line = lines[0].trim();
    if line.split_whitespace().count() < 2 {
        anyhow::bail!("that line does not look like a public key");
    }
    Ok(line.to_string())
}

#[cfg(test)]
mod pubkey_tests {
    use super::*;

    #[test]
    fn stale_notice() {
        let h = |i: Value| serde_json::json!({ "image": i });
        assert!(stale_image_notice("a/b:1", &h(Value::Null)).is_none());
        assert!(stale_image_notice("a/b:1", &h("a/b:1".into())).is_none());
        assert!(stale_image_notice("", &h("x".into())).is_none());
        assert!(stale_image_notice("a/b:1", &serde_json::json!("garbage")).is_none());
        let n = stale_image_notice("reg/b:2", &h("/srv/b:1".into())).unwrap();
        assert!(
            n.contains("b:1") && n.contains("b:2") && !n.contains("/srv"),
            "{n}"
        );
    }

    #[test]
    fn one_line_checks() {
        assert!(one_pubkey_line("ssh-ed25519 AAAA c\n").is_ok());
        assert!(one_pubkey_line("").is_err());
        assert!(one_pubkey_line("ssh-ed25519 AAAA\nssh-rsa BBBB\n").is_err());
        assert!(one_pubkey_line("garbage\n").is_err());
    }
}

/// Same inputs and expected results as the original's `test_client_proxies.py`
/// (spec grammar and the wire body of `proxy add`).
#[cfg(test)]
mod proxy_spec_tests {
    use super::*;

    fn err(r: Result<Value>) -> String {
        r.unwrap_err().to_string()
    }

    #[test]
    fn local_spec_forms() {
        assert_eq!(
            parse_local_spec("2201:localhost:22").unwrap(),
            json!({"direction": "forward", "listen_port": 2201, "target_port": 22})
        );
        assert_eq!(
            parse_local_spec("0.0.0.0:2201:127.0.0.1:22").unwrap(),
            json!({"direction": "forward", "listen_host": "0.0.0.0", "listen_port": 2201, "target_port": 22})
        );
        assert_eq!(
            parse_local_spec("[::1]:2201:localhost:22").unwrap(),
            json!({"direction": "forward", "listen_host": "::1", "listen_port": 2201, "target_port": 22})
        );
        assert_eq!(
            parse_local_spec("8080:db.internal:5432").unwrap(),
            json!({"direction": "forward", "listen_port": 8080, "target_host": "db.internal", "target_port": 5432})
        );
    }

    #[test]
    fn remote_spec_forms() {
        assert_eq!(
            parse_remote_spec("9200:localhost:9200").unwrap(),
            json!({"direction": "remote", "listen_port": 9200, "target_host": "localhost", "target_port": 9200})
        );
        assert_eq!(
            parse_remote_spec("5432:db.internal:5432").unwrap()["target_host"],
            "db.internal"
        );
        assert_eq!(
            parse_remote_spec("80:[::1]:8080").unwrap()["target_host"],
            "::1"
        );
        assert!(parse_remote_spec("9200").is_err());
        assert!(parse_remote_spec("9200:db.internal").is_err());
        assert!(parse_remote_spec("9200:db::5432").is_err());
    }

    #[test]
    fn refused_shapes_and_ports() {
        assert!(err(parse_local_spec("2201:localhost:70000")).contains("out of range"));
        assert!(err(parse_local_spec("[::1]:2201:localhost:22:extra")).contains("wants"));
        assert!(err(parse_local_spec("2201:localhost:22:x")).contains("wants ports"));
        assert!(err(parse_local_spec("[::1:2201:localhost:22")).contains("bracket closed"));
        assert!(err(parse_local_spec("0:localhost:22")).contains("out of range"));
        assert!(err(parse_remote_spec("0:localhost:22")).contains("out of range"));
    }

    #[test]
    fn logs_drop_terminal_queries() {
        assert_eq!(strip_terminal_queries("a\x1b[6nb\x1b[31mc"), "ab\x1b[31mc");
    }
    #[test]
    fn log_news_prints_only_what_is_new() {
        assert_eq!(log_news("", "abc"), "abc");
        assert_eq!(log_news("abc", "abc"), "");
        assert_eq!(log_news("abc", "abcdef"), "def");
        // the head was trimmed away
        let old = format!("{}abc", "x".repeat(600));
        let now = format!("{}abcdef", "x".repeat(500));
        assert_eq!(log_news(&old, &now), "def");
        assert_eq!(log_news("abc", "xyz"), "xyz");
    }

    #[test]
    fn add_body_carries_the_label() {
        assert_eq!(
            proxy_spec("forward", "2201:localhost:22", Some("ssh".into())).unwrap(),
            json!({"direction": "forward", "listen_port": 2201, "target_port": 22, "label": "ssh"})
        );
        assert!(
            proxy_spec("forward", "2201:localhost:22", None)
                .unwrap()
                .get("label")
                .is_none()
        );
    }
}

unsafe fn client_euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

/// Command paths (`stop`, `proxy add`…) whose first positional is a workspace,
/// with the state filter that makes sense for it.
fn workspace_paths(cmd: &clap::Command) -> Vec<(String, &'static str)> {
    fn walk(c: &clap::Command, prefix: &str, out: &mut Vec<(String, &'static str)>) {
        for s in c.get_subcommands().filter(|s| !s.is_hide_set()) {
            let path = if prefix.is_empty() {
                s.get_name().to_string()
            } else {
                format!("{prefix} {}", s.get_name())
            };
            let first = s.get_positionals().next().map(|p| p.get_id().to_string());
            if matches!(path.as_str(), "run" | "login" | "logout")
                && first.as_deref() == Some("agent")
            {
                out.push((path.clone(), "agents"));
            } else if prefix == "settings" && first.as_deref() == Some("key") {
                out.push((path.clone(), "settings"));
            } else if prefix == "kit" && matches!(first.as_deref(), Some("name" | "names")) {
                out.push((path.clone(), "kits"));
            } else if prefix == "template"
                && s.get_positionals()
                    .next()
                    .is_some_and(|p| p.get_id() == "reference")
            {
                out.push((path.clone(), "images"));
            } else if prefix == "volume"
                && s.get_name() != "create"
                && s.get_positionals()
                    .next()
                    .is_some_and(|p| matches!(p.get_id().as_str(), "name" | "names"))
            {
                out.push((path.clone(), "volumes"));
            } else if s
                .get_positionals()
                .next()
                .is_some_and(|p| p.get_id() == "workspace")
            {
                let filter = match path.as_str() {
                    "stop" | "suspend" | "shell" | "exec" => "active",
                    "start" | "resume" => "stopped",
                    _ => "",
                };
                out.push((path.clone(), filter));
            }
            walk(s, &path, out);
        }
    }
    let mut v = Vec::new();
    walk(cmd, "", &mut v);
    v
}

/// zsh: the workspace and image-reference positionals call these (the script
/// clap writes uses `_default` for them; `completion zsh` swaps it).
const ZSH_DYNAMIC: &str = r#"
_msks_ws() {
    local f=
    case $words[2] in
        stop|suspend|shell|exec) f=active ;;
        start|resume) f=stopped ;;
    esac
    local -a names
    names=(${(f)"$(command msks __names $f 2>/dev/null)"})
    compadd -a names
}
_msks_images() {
    local -a names
    names=(${(f)"$(command msks __names images 2>/dev/null)"})
    compadd -a names
}
"#;

/// fish: names after the commands that take a workspace or an image reference.
fn fish_dynamic(cmd: &clap::Command) -> String {
    let mut out = String::new();
    for (path, filter) in workspace_paths(cmd) {
        let words: Vec<&str> = path.split(' ').collect();
        let mut cond = format!("__fish_msks_using_subcommand {}", words[0]);
        for w in &words[1..] {
            cond.push_str(&format!("; and __fish_seen_subcommand_from {w}"));
        }
        out.push_str(&format!(
            "complete -c msks -f -n \"{cond}\" -a \"(msks __names {filter} 2>/dev/null)\"\n"
        ));
    }
    out
}

/// Bash glue appended to the generated completion: after a command that takes
/// a workspace, Tab lists the workspaces (`msks __names`) instead of files.
fn bash_dynamic(cmd: &clap::Command) -> String {
    let mut cases = String::new();
    for (path, filter) in workspace_paths(cmd) {
        cases.push_str(&format!("    \"{path}\") f={filter:?} ;;\n"));
    }
    format!(
        r#"
# workspace names after the commands that take one
_msks_dyn() {{
    local cur=${{COMP_WORDS[COMP_CWORD]}} i f= skip=0
    local -a w=()
    for ((i = 1; i < COMP_CWORD; i++)); do
        if ((skip)); then skip=0; continue; fi
        case ${{COMP_WORDS[i]}} in
            --owner|--daemon|--config|--workspace|--name) skip=1 ;;
            -*) ;;
            *) w+=("${{COMP_WORDS[i]}}") ;;
        esac
    done
    case ${{COMP_WORDS[COMP_CWORD-1]}} in
        --workspace) COMPREPLY=($(compgen -W "$(command msks __names 2>/dev/null)" -- "$cur")); return ;;
        --image) COMPREPLY=($(compgen -W "$(command msks __names images 2>/dev/null)" -- "$cur")); return ;;
        --volume) COMPREPLY=($(compgen -W "$(command msks __names volumes 2>/dev/null)" -- "$cur")); return ;;
        --kit) COMPREPLY=($(compgen -W "$(command msks __names kits 2>/dev/null)" -- "$cur")); return ;;
        --name)
            case "${{w[*]}}" in
                "secret revoke"|"secret rm"|"secret renew")
                    COMPREPLY=($(compgen -W "$(command msks __names secrets 2>/dev/null)" -- "$cur")); return ;;
            esac ;;
    esac
    case "${{w[*]}}" in
{cases}    *) _msks "$@"; return ;;
    esac
    [[ $cur == -* ]] && {{ _msks "$@"; return; }}
    COMPREPLY=($(compgen -W "$(command msks __names $f 2>/dev/null)" -- "$cur"))
}}
complete -F _msks_dyn -o bashdefault -o default msks
"#
    )
}

#[cfg(test)]
mod publish_tests {
    use super::parse_publish;
    #[test]
    fn publish_follows_the_sbx_forms() {
        assert_eq!(parse_publish("8080").unwrap(), (None, 8080, 8080));
        assert_eq!(parse_publish("9000:8080/tcp").unwrap(), (None, 9000, 8080));
        assert_eq!(
            parse_publish("127.0.0.1:9000:8080").unwrap(),
            (Some("127.0.0.1".into()), 9000, 8080)
        );
        assert_eq!(
            parse_publish("[::1]:9000:8080").unwrap(),
            (Some("::1".into()), 9000, 8080)
        );
        assert!(parse_publish("8080/udp").is_err());
        assert!(parse_publish("a:b:c:d").is_err());
        assert!(parse_publish("0").is_err());
    }
}
