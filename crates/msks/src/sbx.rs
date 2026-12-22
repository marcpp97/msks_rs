//! The sbx-shaped verbs on top of the existing ones: `exec`, `cp`, `prune`
//! and `run <agent>`. They add no daemon API; each is built from `ssh`,
//! `ls`/`rm` and `create`/`start`.

use anyhow::{Result, bail};


/// Name of the persistent session (in the guest agent) that holds the agent.
pub const SESSION: &str = "msks-agent";

/// Arguments for `msks shell` that run `line` in the persistent agent session:
/// it is created, or taken over if it is already running (then `line` is not
/// started again). Closing the terminal or pressing the detach key leaves it
/// running.
pub fn session_args(line: &str, detach_key: &str) -> Result<Vec<String>> {
    crate::session::detach_byte(detach_key)?;
    let mut a = ssh_agent_args(line.to_string());
    // After `-l user -t`, before the command.
    a.splice(
        3..3,
        [
            "--session".into(),
            SESSION.into(),
            "--detach-keys".into(),
            detach_key.into(),
        ],
    );
    Ok(a)
}

/// Attach to the running agent session only (`msks attach`).
pub fn attach_args(detach_key: &str) -> Result<Vec<String>> {
    crate::session::detach_byte(detach_key)?;
    let mut a = ssh_agent_args(String::new());
    a.pop();
    a.extend([
        "--session".into(),
        SESSION.into(),
        "--attach-only".into(),
        "--detach-keys".into(),
        detach_key.into(),
    ]);
    Ok(a)
}

/// Guest user the agents run as: `msks` by default (uid 1000, passwordless
/// `sudo`). `MSKSC_AGENT_USER=root` runs them as root.
pub fn ssh_agent_args(line: String) -> Vec<String> {
    let user = std::env::var("MSKSC_AGENT_USER")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "msks".into());
    // Claude Code refuses its no-prompt mode as root unless told it is in a sandbox.
    let line = format!("export IS_SANDBOX=1; {line}");
    vec!["-l".into(), user, "-t".into(), line]
}

/// Single-quote a word for the guest's shell.
pub fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-=:,@%+".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `KEY=VALUE`, or a bare `KEY` taking the value from this process.
pub fn env_pair(spec: &str) -> Result<(String, String)> {
    let (k, v) = match spec.split_once('=') {
        Some((k, v)) => (k, v.to_string()),
        None => (spec, std::env::var(spec).unwrap_or_default()),
    };
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("not an environment variable name: {k:?}");
    }
    Ok((k.to_string(), v))
}

/// The arguments `msks shell <workspace>` takes for an `exec`.
pub fn exec_ssh_args(
    user: Option<&str>,
    workdir: Option<&str>,
    env: &[(String, String)],
    tty: bool,
    cmd: &[String],
) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    if let Some(u) = user {
        a.extend(["-l".into(), u.into()]);
    }
    a.push(if tty { "-t" } else { "-T" }.into());
    if cmd.is_empty() && workdir.is_none() && env.is_empty() {
        // A plain login shell.
        a.retain(|x| x != "-T");
        return a;
    }
    let mut line = String::new();
    if let Some(w) = workdir {
        line.push_str(&format!("cd {} && ", quote(w)));
    }
    line.push_str("exec ");
    if !env.is_empty() {
        line.push_str("env ");
        for (k, v) in env {
            line.push_str(&format!("{k}={} ", quote(v)));
        }
    }
    if cmd.is_empty() {
        line.push_str("\"${SHELL:-sh}\" -l");
    } else {
        line.push_str(&cmd.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" "));
    }
    a.push(line);
    a
}

/// A sandbox name from an agent and a directory: 2–63 of `[a-z0-9-.]`.
pub fn sandbox_name(agent: &str, dir: &str) -> String {
    let base = dir.rsplit('/').find(|s| !s.is_empty()).unwrap_or("work");
    let clean: String = format!("{agent}-{base}")
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let t = clean.trim_matches(|c| c == '-' || c == '.');
    let t: String = t.chars().take(63).collect();
    if t.len() < 2 {
        format!("{agent}-sandbox")
    } else {
        t
    }
}

/// Guest roots a mount may not sit at or under (the daemon refuses them).
const RESERVED_GUEST: [&str; 4] = ["/proc", "/sys", "/dev", "/run"];

/// The reserved path `guest` is or sits under, if any. `/home` and the default
/// user's home are reserved only as exact paths: anything below them is fine.
pub fn reserved_guest_root(guest: &str) -> Option<&'static str> {
    let g = guest.trim_end_matches('/');
    if let Some(h) = msks_core::mounts::HOME_GUEST_EXACT
        .iter()
        .copied()
        .find(|h| g == *h)
    {
        return Some(h);
    }
    RESERVED_GUEST
        .iter()
        .copied()
        .find(|r| guest == *r || guest.starts_with(&format!("{r}/")))
}

/// A valid guest path for a host directory: `/workspace/<basename>`.
pub fn alternate_guest_path(host: &str) -> String {
    let base = host.rsplit('/').find(|s| !s.is_empty()).unwrap_or("work");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.trim_matches('.');
    format!(
        "/workspace/{}",
        if clean.is_empty() { "work" } else { clean }
    )
}

/// Where `msks run` mounts `dir` in the guest: the same path (also under
/// `/home`, like sbx), or `/workspace/<name>` when that path is reserved. The
/// note is printed after the directory; it also warns about a whole home.
pub fn guest_dir_for(dir: &str) -> (String, Option<String>) {
    let home = std::env::var("HOME").unwrap_or_default();
    let whole_home = !home.is_empty() && dir.trim_end_matches('/') == home.trim_end_matches('/');
    let warn = "WARNING: this is your whole home directory (ssh keys, tokens...): \
                run from a project directory to share less";
    match reserved_guest_root(dir) {
        None => (
            dir.to_string(),
            whole_home.then(|| format!("mounted at the same path; {warn}")),
        ),
        Some(r) => {
            let alt = alternate_guest_path(dir);
            let mut note = format!("mounted at {alt} because {r} is reserved in the guest");
            if whole_home {
                note.push_str("; ");
                note.push_str(warn);
            }
            (alt, Some(note))
        }
    }
}

/// Where `run --clone` mounts the host repository and where it clones it.
pub const CLONE_SOURCE: &str = "/run/sandbox/source";
pub const CLONE_DIR: &str = "$HOME/workspace";

/// Clone the read-only source once; later runs keep the clone and its commits.
pub fn clone_line() -> String {
    format!(
        "{}[ -d {CLONE_DIR}/.git ] || git clone -q {CLONE_SOURCE} {CLONE_DIR} || exit 1; ",
        wait_mounted(CLONE_SOURCE)
    )
}

/// Shell text that waits (up to 30 s: the seed mounts the shares at the end of
/// boot, a moment after the agent is up) for `path` to be a mount point, and
/// otherwise stops with a clear message instead of carrying on without it.
pub fn wait_mounted(path: &str) -> String {
    let p = quote(path);
    format!(
        "i=0; while ! mountpoint -q {p} 2>/dev/null; do i=$((i+1)); \
         [ $i -gt 60 ] && {{ echo \"msks: the host directory is not mounted at \"{p}\" in the guest (see: msks logs <workspace>)\" >&2; exit 1; }}; \
         sleep 0.5; done; "
    )
}

/// A one-line spinner on stderr for steps that take a moment. Silent when
/// stderr is not a terminal (the caller prints plain text then).
pub struct Spinner {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Spinner {
    pub fn start(msg: &str) -> Self {
        use std::io::{IsTerminal, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        if !std::io::stderr().is_terminal() {
            return Self { stop, thread: None };
        }
        let (flag, msg) = (stop.clone(), msg.to_string());
        let thread = std::thread::spawn(move || {
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut i = 0;
            while !flag.load(Ordering::Relaxed) {
                eprint!("\r\x1b[K{} {msg}", frames[i % frames.len()]);
                std::io::stderr().flush().ok();
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            eprint!("\r\x1b[K");
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    pub fn active(&self) -> bool {
        self.thread.is_some()
    }

    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The daemon accepts only letters, digits and `_` in a secret name.
fn secret_name(svc: &str) -> String {
    svc.replace('-', "_")
}

const SERVICES: &[&str] = &["anthropic", "openai", "github", "google"];

fn cache_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    std::path::PathBuf::from(base).join("msks/sentinels.json")
}

/// For each well-known service whose key is set on the host, mint a
/// placeholder scoped to this workspace (once; the sentinel prints only at
/// mint time, so it is kept in a 0600 client cache) and return the
/// `export VAR=sentinel; ` prefix. The real value never enters the guest.
async fn sentinel_exports(c: &Client, ws_id: &str) -> Result<String> {
    let path = cache_path();
    let mut cache: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    let mut out = String::new();
    let mut dirty = false;
    for svc in SERVICES.iter().chain(&["claude-oauth"]) {
        let (dests, var) = crate::secret::preset(svc)?;
        let val = if *svc == "claude-oauth" {
            crate::login::claude_token()
        } else {
            std::env::var(var).ok().filter(|v| !v.trim().is_empty())
        };
        let Some(val) = val else {
            continue;
        };
        let key = format!("{ws_id}/{svc}");
        let mut sentinel = cache[&key].as_str().map(str::to_string);
        if sentinel.is_none() {
            let body = json!({"name": secret_name(svc), "dests": dests, "value": val.trim(), "workspaces": [ws_id]});
            match call(c, Method::POST, "/api/v1/secrets", Some(body)).await {
                Ok(row) => {
                    sentinel = row["sentinel"].as_str().map(str::to_string);
                    cache[&key] = json!(sentinel);
                    dirty = true;
                }
                Err(e) => eprintln!("warning: no placeholder for {svc}: {e}"),
            }
        }
        if let Some(sn) = sentinel {
            out.push_str(&format!("export {var}={}; ", quote(&sn)));
        }
    }
    if dirty {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&path, serde_json::to_string_pretty(&cache)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(out)
}

/// Ids of the placeholders `run`/`agent` minted for workspace `ws_id`: named
/// after a service and scoped to that workspace alone. Placeholders minted by
/// hand (other names, several workspaces, owner-wide) are not theirs.
pub fn minted_for(rows: &Value, ws_id: &str) -> Vec<i64> {
    let names: Vec<String> = SERVICES.iter().chain(&["claude-oauth"]).map(|s| secret_name(s)).collect();
    rows.as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["name"].as_str().is_some_and(|n| names.iter().any(|m| m == n)))
        .filter(|r| r["workspaces"] == json!([ws_id]))
        .filter_map(|r| r["id"].as_i64())
        .collect()
}

/// Before a workspace is removed: revoke the placeholders `run`/`agent`
/// minted for it and forget their cached sentinels (the daemon keeps a
/// placeholder after its workspace is gone, and then it cannot be revoked by
/// name). Failures only warn: the removal goes on.
pub async fn revoke_minted(c: &Client, ws_id: &str) {
    match call(c, Method::GET, "/api/v1/secrets", None).await {
        Ok(rows) => {
            for id in minted_for(&rows, ws_id) {
                if let Err(e) = call(c, Method::DELETE, &format!("/api/v1/secrets/{id}"), None).await {
                    eprintln!("warning: placeholder {id} of {ws_id} not revoked: {e}");
                }
            }
        }
        Err(e) => eprintln!("warning: placeholders of {ws_id} not checked: {e}"),
    }
    let path = cache_path();
    let Some(Value::Object(mut m)) = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok())
    else {
        return;
    };
    let n = m.len();
    m.retain(|k, _| !k.starts_with(&format!("{ws_id}/")));
    if m.len() != n {
        if let Err(e) = serde_json::to_string_pretty(&Value::Object(m)).map_err(anyhow::Error::from).and_then(|t| Ok(std::fs::write(&path, t)?)) {
            eprintln!("warning: {}: {e}", path.display());
        }
    }
}

/// File in the image that names its default agent.
pub const AGENT_FILE: &str = "/etc/msks/agent";

/// Folder in the image with one definition per agent: a `key=value` file the
/// shell reads. Keys: `command` (required), `auto` (flags that make it act
/// without asking), `install` (shell that installs it when missing), `resume`
/// (flags that pick up the last conversation), `skills` (skills folder,
/// relative to the home), `mcp` (claude, codex, gemini or none: how MCP
/// servers are registered) and `seed` (claude or none).
pub const AGENTS_DIR: &str = "/etc/msks/agents.d";

/// The keys of a definition.
pub const DEF_KEYS: [&str; 7] = ["command", "auto", "install", "resume", "skills", "mcp", "seed"];

/// Helpers the definitions can use in `install`, and where vendor installers
/// put their binaries. `msks_node` installs Node and npm when `npm` is
/// missing, with whichever package manager the distro has.
const GUEST_HELPERS: &str = "msks_node() { command -v npm >/dev/null 2>&1 && return 0; \
if command -v apk >/dev/null 2>&1; then sudo apk add --no-cache nodejs npm; \
elif command -v apt-get >/dev/null 2>&1; then sudo apt-get update -qq && sudo apt-get install -y nodejs npm; \
elif command -v dnf >/dev/null 2>&1; then sudo dnf install -y nodejs npm; \
else echo 'no apk, apt-get or dnf: cannot install Node' >&2; false; fi; }; \
export PATH=\"$HOME/.local/bin:$HOME/.factory/bin:$HOME/.cursor/bin:$PATH\"; ";

/// Guest shell that loads the definition of the agent `name_sh` (a shell
/// word) into variables (`command`, `auto`, `install`, `resume`, `skills`,
/// `mcp`, `seed`) and `$A`. `shell` needs none.
pub fn def_loader(name_sh: &str) -> String {
    format!(
        "A={name_sh}; command=; auto=; install=; resume=; skills=; mcp=none; seed=none; \
if [ \"$A\" = shell ]; then command='bash -l'; \
else [ -r {AGENTS_DIR}/\"$A\" ] || {{ echo \"this image has no definition for the agent $A ({AGENTS_DIR}/$A)\" >&2; exit 1; }}; \
. {AGENTS_DIR}/\"$A\"; fi; \
[ -n \"$command\" ] || {{ echo \"the definition of $A has no command\" >&2; exit 1; }}; "
    )
}

/// `def_loader` for the image's default agent (`/etc/msks/agent`).
pub fn default_def_loader() -> String {
    format!(
        "A=$(cat {AGENT_FILE} 2>/dev/null); \
[ -n \"$A\" ] || {{ echo 'this image does not declare an agent (/etc/msks/agent); use msks shell' >&2; exit 1; }}; {}",
        def_loader("\"$A\"")
    )
}

/// Guest check `msks agent` runs before minting placeholders: the image names
/// an agent and has its definition, else the loader's notice and exit 1.
pub fn agent_check_line() -> String {
    format!("{}exit 0", default_def_loader())
}

/// Installs the agent when its command is missing, or stops.
const INSTALL: &str = "c=${command%% *}; command -v \"$c\" >/dev/null 2>&1 || { [ -n \"$install\" ] && eval \"$install\"; }; \
command -v \"$c\" >/dev/null 2>&1 || { echo \"the agent $A needs $c and it could not be installed\" >&2; exit 1; }; ";

/// Starts the agent. By default agents run in their automatic mode (no
/// permission prompts): the microVM is the sandbox, and the egress policy and
/// the interceptor bound what they can reach. `MSKSC_AGENT_ASK=1` starts them
/// in their normal, asking mode. `cont` continues the last conversation.
fn start_part(cont: bool, extra: &[String]) -> String {
    let ask = std::env::var("MSKSC_AGENT_ASK").is_ok_and(|v| !v.is_empty() && v != "0");
    let mut s = String::new();
    if ask {
        s.push_str("auto=; ");
    }
    s.push_str("L=\"$command\"; ");
    if cont {
        s.push_str("[ -n \"$resume\" ] && L=\"$L $resume\"; ");
    }
    s.push_str("[ -n \"$auto\" ] && L=\"$L $auto\"; set --");
    for e in extra {
        s.push(' ');
        s.push_str(&quote(e));
    }
    s.push_str("; eval \"exec $L \\\"\\$@\\\"\"");
    s
}

/// Seed (Claude: skip onboarding, trust and bypass questions, see
/// `login::seed_line`) and MCP registration, according to the definition.
fn prepare_part() -> String {
    format!(
        "[ \"$seed\" = claude ] && {{ {}}}; {}",
        crate::login::seed_line("\"$D\"", &crate::login::host_settings()),
        crate::mcp::setup_block()
    )
}

/// The command `run` sends: load the agent's definition, install it when
/// missing, go to the workspace directory and start it.
pub fn run_line(name: &str, dir: &str, extra: &[String]) -> String {
    let target = if dir == CLONE_DIR {
        format!("\"{dir}\"")
    } else {
        quote(dir)
    };
    let mut s = format!("{GUEST_HELPERS}{}{INSTALL}", def_loader(&quote(name)));
    if dir != CLONE_DIR {
        s.push_str(&wait_mounted(dir));
    }
    s.push_str(&format!(
        "cd {target} && D=$(pwd); {}{}",
        prepare_part(),
        start_part(false, extra)
    ));
    s
}

/// Remote command for `msks agent`, after `exports` (placeholders, `--env`):
/// the image's environment, the workspace directory (or the home), then the
/// agent named in `/etc/msks/agent`, defined in `/etc/msks/agents.d`. Without
/// them it prints a notice and exits: no agent is guessed.
pub fn agent_line(exports: &str, cont: bool, dir: Option<&str>) -> String {
    let start = match dir {
        Some(d) => format!("cd {} 2>/dev/null || cd \"$HOME\" || exit 1; ", quote(d)),
        None => "cd \"$HOME\" || exit 1; ".to_string(),
    };
    format!(
        "{exports}[ -r /etc/profile.d/claude.sh ] && . /etc/profile.d/claude.sh; {GUEST_HELPERS}{start}D=$(pwd); {}{INSTALL}{}{}",
        default_def_loader(),
        prepare_part(),
        start_part(cont, &[])
    )
}

#[cfg(test)]
mod tests {
    fn syntax_ok(script: &str) -> bool {
        std::process::Command::new("sh")
            .args(["-n", "-c", script])
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn every_service_has_a_name_the_daemon_accepts() {
        for svc in super::SERVICES.iter().chain(&["claude-oauth"]) {
            let n = super::secret_name(svc);
            assert!(
                n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{n}"
            );
        }
    }

    /// Runs the guest part of an agent line against a fake definitions
    /// folder, replacing the final `exec` by `echo`.
    fn try_line(line: &str, defs: &[(&str, &str)]) -> (bool, String) {
        let d = std::env::temp_dir().join(format!("msks-agdefs-{}-{}", std::process::id(), defs.len()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (n, t) in defs {
            std::fs::write(d.join(n), t).unwrap();
        }
        let l = line.replace(super::AGENTS_DIR, d.to_str().unwrap()).replace("exec $L", "echo $L");
        let o = std::process::Command::new("sh").args(["-c", &l]).env("HOME", &d).output().unwrap();
        let _ = std::fs::remove_dir_all(&d);
        (
            o.status.success(),
            format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        )
    }

    #[test]
    fn definitions_decide_how_each_agent_starts() {
        let defs = [("fake", "command=true\nauto='--go now'\nresume=--again\n")];
        let (ok, out) = try_line(&super::run_line("fake", "/", &["x y".into()]), &defs);
        assert!(ok, "{out}");
        assert!(out.contains("true --go now x y"), "{out}");
        let (ok, out) = try_line(&super::run_line("nada", "/", &[]), &defs);
        assert!(!ok && out.contains("no definition for the agent nada"), "{out}");
        assert!(super::agent_line("", true, None).contains("L=\"$L $resume\""));
        assert!(!super::agent_line("", false, None).contains("$L $resume"));
    }

    #[test]
    fn a_missing_command_is_installed_with_the_definition() {
        let defs = [("x", "command=zz-no-such-cmd\ninstall='echo installing >&2; false'\n")];
        let (ok, out) = try_line(&super::run_line("x", "/", &[]), &defs);
        assert!(!ok && out.contains("installing") && out.contains("could not be installed"), "{out}");
        assert!(super::run_line("x", "/", &[]).contains("sudo apk add --no-cache nodejs npm"));
    }

    #[test]
    fn detach_keys_accept_docker_and_short_spelling() {
        use crate::session::detach_byte;
        assert_eq!(detach_byte("ctrl-q").unwrap(), 0x11);
        assert_eq!(detach_byte("C-\\").unwrap(), 0x1c);
        assert_eq!(detach_byte("ctrl-\\").unwrap(), 0x1c);
        assert!(detach_byte("ctrl-p,ctrl-q").is_err());
        assert!(detach_byte("ctrl-1").is_err());
    }

    #[test]
    fn session_args_name_the_session_and_parse_back() {
        let a = super::session_args(&super::agent_line("", false, None), "ctrl-q").unwrap();
        let o = crate::session::parse(&a).unwrap();
        assert_eq!(o.session.as_deref(), Some("msks-agent"));
        assert_eq!(
            (o.user.as_deref(), o.tty, o.detach, o.attach_only),
            (Some("msks"), Some(true), Some(0x11), false)
        );
        assert_eq!(o.command.len(), 1);
        assert!(syntax_ok(&o.command[0]), "{}", o.command[0]);
        let o = crate::session::parse(&super::attach_args("C-\\").unwrap()).unwrap();
        assert!(o.attach_only && o.command.is_empty() && o.session.is_some());
        assert!(super::attach_args("nope").is_err());
    }

    #[test]
    fn agents_run_as_msks_with_is_sandbox() {
        let a = super::ssh_agent_args("echo hi".into());
        assert_eq!(a[..3], ["-l", "msks", "-t"]);
        assert!(a[3].starts_with("export IS_SANDBOX=1; echo hi"));
    }

    #[test]
    fn agent_line_follows_the_image_and_installs_only_what_it_names() {
        let l = super::agent_line("export K=v; ", false, None);
        assert!(
            l.starts_with("export K=v; [ -r /etc/profile.d/claude.sh ]"),
            "{l}"
        );
        // Generic: the definition is read in the guest; nothing about any agent is built in.
        assert!(l.contains("agents.d/\"$A\"") && l.contains("eval \"$install\""), "{l}");
        assert!(!l.contains("codex") && !l.contains("--dangerously-skip-permissions"), "{l}");
        assert!(l.contains("does not declare an agent"));
        let sh = |script: &str| {
            std::process::Command::new("sh")
                .args(["-c", script])
                .output()
                .unwrap()
        };
        assert!(
            sh(&format!("sh -n -c '{}'", l.replace('\'', "'\\''")))
                .status
                .success()
        );
        // No agent file here (the tests run on a host without /etc/msks/agent): notice, exit 1.
        if !std::path::Path::new("/etc/msks/agent").exists() {
            let o = std::process::Command::new("sh")
                .args(["-c", &l])
                .env("HOME", "/")
                .output()
                .unwrap();
            assert_eq!(o.status.code(), Some(1));
            assert!(
                String::from_utf8_lossy(&o.stderr).contains("does not declare an agent"),
                "{:?}",
                o
            );
        }
    }

    #[test]
    fn agent_check_mints_nothing_without_a_definition() {
        let l = super::agent_check_line();
        assert!(l.ends_with("exit 0") && l.contains("agents.d/\"$A\""), "{l}");
        let run = |root: &std::path::Path| {
            let l = l.replace("/etc/msks", &root.display().to_string());
            std::process::Command::new("sh").args(["-c", &l]).output().unwrap()
        };
        let root = std::env::temp_dir().join(format!("msks-agent-check-{}", std::process::id()));
        std::fs::create_dir_all(root.join("agents.d")).unwrap();
        let o = run(&root);
        assert_eq!(o.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&o.stderr).contains("does not declare an agent"), "{o:?}");
        std::fs::write(root.join("agent"), "claude\n").unwrap();
        let o = run(&root);
        assert_eq!(o.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&o.stderr).contains("no definition for the agent claude"), "{o:?}");
        std::fs::write(root.join("agents.d/claude"), "command=claude\n").unwrap();
        assert_eq!(run(&root).status.code(), Some(0));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_placeholders_run_minted_for_the_workspace_are_revoked() {
        let rows = json!([
            {"id": 1, "name": "claude_oauth", "workspaces": ["aa"]},
            {"id": 2, "name": "anthropic", "workspaces": ["aa"]},
            {"id": 3, "name": "claude_oauth", "workspaces": ["bb"]},
            {"id": 4, "name": "claude_oauth", "workspaces": ["aa", "bb"]},
            {"id": 5, "name": "claude_oauth", "workspaces": []},
            {"id": 6, "name": "my_token", "workspaces": ["aa"]},
        ]);
        assert_eq!(super::minted_for(&rows, "aa"), vec![1, 2]);
        assert!(super::minted_for(&json!([]), "aa").is_empty());
    }

    #[test]
    fn reserved_guest_paths_get_an_alternate() {
        assert_eq!(guest_dir_for("/srv/proj"), ("/srv/proj".to_string(), None));
        // Under /home the path is kept (the guest mounts it after the home volume).
        assert_eq!(
            guest_dir_for("/home/marc/my proj"),
            ("/home/marc/my proj".to_string(), None)
        );
        assert_eq!(guest_dir_for("/home/marc").0, "/home/marc");
        // The guest user's own home and /home itself are taken.
        let (g, n) = guest_dir_for("/home/msks");
        assert_eq!(g, "/workspace/msks");
        assert!(n.unwrap().contains("because /home/msks is reserved"));
        assert_eq!(guest_dir_for("/home").0, "/workspace/home");
        assert_eq!(guest_dir_for("/run/x").0, "/workspace/x");
        assert_eq!(guest_dir_for("/homework/a").1, None);
        assert_eq!(reserved_guest_root("/home"), Some("/home"));
        assert_eq!(reserved_guest_root("/home/marc"), None);
        assert_eq!(alternate_guest_path("/"), "/workspace/work");
    }

    use super::*;

    #[test]
    fn clone_mode_line() {
        let l = format!("{}{}", clone_line(), run_line("shell", CLONE_DIR, &[]));
        assert!(
            l.contains("git clone -q /run/sandbox/source $HOME/workspace"),
            "{l}"
        );
        assert!(l.contains("cd \"$HOME/workspace\" && D=$(pwd);"), "{l}");
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("abc/def-1.txt"), "abc/def-1.txt");
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), "'it'\\''s'");
        assert_eq!(quote(""), "''");
        assert_eq!(quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn env_specs() {
        assert_eq!(env_pair("A=b=c").unwrap(), ("A".into(), "b=c".into()));
        assert!(env_pair("a b=1").is_err());
        assert!(env_pair("=1").is_err());
    }

    #[test]
    fn exec_builds_ssh_args() {
        let a = exec_ssh_args(None, None, &[], true, &[]);
        assert_eq!(a, vec!["-t"]);
        let a = exec_ssh_args(
            Some("root"),
            Some("/srv/my dir"),
            &[("K".into(), "v w".into())],
            false,
            &["ls".into(), "-l".into(), "a b".into()],
        );
        assert_eq!(a[..3], ["-l", "root", "-T"]);
        assert_eq!(a[3], "cd '/srv/my dir' && exec env K='v w' ls -l 'a b'");
        let a = exec_ssh_args(None, Some("/x"), &[], true, &[]);
        assert_eq!(a[1], "cd /x && exec \"${SHELL:-sh}\" -l");
    }

    #[test]
    fn names_and_agents() {
        assert_eq!(
            sandbox_name("claude", "/home/me/My Project/"),
            "claude-my-project"
        );
        assert_eq!(sandbox_name("codex", "/"), "codex-work");
        assert!(sandbox_name("claude", &"x".repeat(200)).len() <= 63);
        let c = run_line("claude", "/w", &[]);
        assert!(c.contains("mountpoint -q /w") && c.contains("cd /w && D=$(pwd);"), "{c}");
        assert!(syntax_ok(&c), "{c}");
        let ok = std::process::Command::new("sh")
            .args(["-c", &format!("{}true", wait_mounted("/"))])
            .status()
            .unwrap();
        assert!(ok.success());
    }
}

// ---- the verbs themselves ----

use hyper::Method;
use serde_json::{Value, json};

use crate::{Client, Cmd, call};

fn env_from_args(files: &[String], specs: &[String]) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut put = |k: String, v: String| {
        out.retain(|(o, _)| *o != k);
        out.push((k, v));
    };
    for f in files {
        for line in std::fs::read_to_string(f)?.lines() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with('#') {
                let (k, v) = env_pair(line)?;
                put(k, v);
            }
        }
    }
    for s in specs {
        let (k, v) = env_pair(s)?;
        put(k, v);
    }
    Ok(out)
}

/// `msks agent ls [ws]`: the agent sessions of the running workspaces.
async fn list_sessions(c: &Client, only: Option<&str>) -> Result<Cmd> {
    let rows = call(c, Method::GET, "/api/v1/workspaces", None).await?;
    let mut out = Vec::new();
    for w in rows.as_array().into_iter().flatten() {
        let name = w["name"].as_str().or(w["id"].as_str()).unwrap_or("?");
        if w["status"] != "running"
            || only.is_some_and(|o| o != name && Some(o) != w["id"].as_str())
        {
            continue;
        }
        for r in crate::session::list(c, name).await.unwrap_or_default() {
            out.push(json!({
                "workspace": name,
                "session": r["name"],
                "attached": r["attached"],
                "created": r["created"],
            }));
        }
    }
    finish(&Value::Array(out))
}

fn finish(v: &Value) -> ! {
    let _ = crate::tabular::print(v, crate::as_json());
    std::process::exit(0)
}

/// Turn an sbx-shaped command into the one that does the work. `prune` and
/// `run --detach` finish here.
pub async fn translate(c: &Client, cmd: Cmd) -> Result<Cmd> {
    match cmd {
        Cmd::Exec {
            workspace,
            user,
            workdir,
            env,
            env_file,
            tty,
            cmd,
            ..
        } => {
            let env = env_from_args(&env_file, &env)?;
            let args = exec_ssh_args(user.as_deref(), workdir.as_deref(), &env, tty, &cmd);
            Ok(Cmd::Ssh { workspace, args })
        }
        Cmd::Attach {
            workspace,
            detach_keys,
        } => Ok(Cmd::Ssh {
            workspace,
            args: attach_args(&detach_keys)?,
        }),
        Cmd::Agent {
            workspace,
            target,
            cont,
            detach_keys,
        } if workspace == "ls" => {
            let _ = (cont, detach_keys);
            list_sessions(c, target.as_deref()).await
        }
        Cmd::Agent {
            workspace,
            cont,
            detach_keys,
            ..
        } => {
            crate::session::DROP_RESUME_HINT.store(true, std::sync::atomic::Ordering::Relaxed);
            let row = call(
                c,
                Method::GET,
                &format!("/api/v1/workspaces/{workspace}"),
                None,
            )
            .await?;
            let id = row["id"].as_str().unwrap_or_default().to_string();
            let dir = row["mounts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|m| m["mode"].as_str().unwrap_or("rw") == "rw")
                .and_then(|m| m["guest"].as_str())
                .map(str::to_string);
            // Check the image's agent first: a start that fails must not leave
            // placeholders behind.
            let check = crate::session::Opts {
                user: None,
                tty: Some(false),
                command: vec![agent_check_line()],
                session: None,
                attach_only: false,
                detach: None,
            };
            let code = crate::session::run(c, &workspace, &check).await?;
            if code != 0 {
                std::process::exit(code);
            }
            // Same placeholders as `run`: the guest never sees the real keys.
            let exports = sentinel_exports(c, &id).await?;
            Ok(Cmd::Ssh {
                workspace,
                args: session_args(&agent_line(&exports, cont, dir.as_deref()), &detach_keys)?,
            })
        }
        Cmd::Prune {
            dry_run,
            force,
            all,
        } => {
            let rows = call(c, Method::GET, "/api/v1/workspaces", None).await?;
            let stale: Vec<Value> = rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|w| all || matches!(w["status"].as_str(), Some("stopped" | "created")))
                .collect();
            let name = |w: &Value| {
                w["name"]
                    .as_str()
                    .or(w["id"].as_str())
                    .unwrap_or("?")
                    .to_string()
            };
            let names: Vec<String> = stale.iter().map(name).collect();
            if (dry_run || names.is_empty()) && !crate::as_json() {
                if names.is_empty() {
                    println!("Nothing to remove.");
                } else {
                    println!(
                        "Would remove {} workspace{} (dry run):",
                        names.len(),
                        if names.len() == 1 { "" } else { "s" }
                    );
                    for w in &stale {
                        println!("  {}  ({})", name(w), w["status"].as_str().unwrap_or("?"));
                    }
                    println!("Run `msks prune` to remove them.");
                }
                std::process::exit(0);
            }
            if dry_run || names.is_empty() {
                finish(&json!({"would_remove": names}));
            }
            if !force {
                use std::io::{BufRead, IsTerminal, Write};
                if !std::io::stdin().is_terminal() {
                    bail!(
                        "refusing to remove {} workspaces without --force",
                        names.len()
                    );
                }
                eprint!("Remove {}? [y/N] ", names.join(", "));
                std::io::stderr().flush().ok();
                let mut l = String::new();
                std::io::stdin().lock().read_line(&mut l)?;
                if !l.trim().eq_ignore_ascii_case("y") {
                    bail!("aborted");
                }
            }
            let mut removed = Vec::new();
            for w in &stale {
                let id = w["id"].as_str().unwrap_or_default();
                if !matches!(w["status"].as_str(), Some("stopped" | "created" | "absent")) {
                    call(
                        c,
                        Method::POST,
                        &format!("/api/v1/workspaces/{id}/stop"),
                        None,
                    )
                    .await?;
                }
                revoke_minted(c, id).await;
                call(c, Method::DELETE, &format!("/api/v1/workspaces/{id}"), None).await?;
                removed.push(name(w));
            }
            finish(&json!({"removed": removed}));
        }
        Cmd::Run {
            agent: a,
            path,
            name,
            image,
            cpus,
            mem_mib,
            env,
            clone,
            skills,
            skills_dir,
            volumes,
            ttl,
            kits,
            detach,
            agent_args,
        } => {
            crate::session::DROP_RESUME_HINT.store(true, std::sync::atomic::Ordering::Relaxed);
            let dir = std::fs::canonicalize(path.as_deref().unwrap_or("."))?
                .to_string_lossy()
                .into_owned();
            let name = name.unwrap_or_else(|| sandbox_name(&a, &dir));
            let (gdir, gnote) = guest_dir_for(&dir);
            let row = match call(c, Method::GET, &format!("/api/v1/workspaces/{name}"), None).await
            {
                Ok(r) => Some(r),
                Err(e) if e.to_string().contains("404") => None,
                Err(e) => return Err(e),
            };
            if row.is_none() {
                let spin = Spinner::start(&format!("Creating {name}…"));
                if !spin.active() {
                    match &gnote {
                        Some(n) => eprintln!("== creating {name} from {image}, {dir} {n}"),
                        None => eprintln!(
                            "== creating {name} from {image}, {dir} mounted at the same path"
                        ),
                    }
                }
                let mut args = vec![
                    "create".to_string(),
                    name.clone(),
                    "--image".into(),
                    image,
                    "--share".into(),
                    if clone {
                        format!("{dir}:{CLONE_SOURCE}:ro")
                    } else {
                        format!("{dir}:{gdir}:rw")
                    },
                ];
                for v in &volumes {
                    args.extend(["--volume".to_string(), v.clone()]);
                }
                for k in &kits {
                    args.extend(["--kit".to_string(), k.clone()]);
                }
                if let Some(t) = &ttl {
                    args.extend(["--ttl".to_string(), t.clone()]);
                }
                if skills != "off" {
                    args.extend([
                        "--skills".to_string(),
                        skills.clone(),
                        "--skills-dir".into(),
                        skills_dir.clone(),
                    ]);
                }
                for (flag, v) in [("--cpus", cpus), ("--mem-mib", mem_mib)] {
                    if let Some(v) = v {
                        args.extend([flag.to_string(), v.to_string()]);
                    }
                }
                let mut cmd = std::process::Command::new(std::env::current_exe()?);
                cmd.args(&args).stdout(std::process::Stdio::null());
                if spin.active() {
                    // The spinner owns the line: show the child's words only if it fails.
                    let o = cmd.stderr(std::process::Stdio::piped()).output()?;
                    spin.stop();
                    if !o.status.success() {
                        eprint!("{}", String::from_utf8_lossy(&o.stderr));
                        bail!("could not create {name}");
                    }
                } else if !cmd.status()?.success() {
                    bail!("could not create {name}");
                }
            }
            let running = match &row {
                Some(r) => r["status"] == "running",
                None => false,
            };
            if !running {
                let spin = Spinner::start(&format!("Starting {name}…"));
                if !spin.active() {
                    eprintln!("== starting {name}");
                }
                let r = call(
                    c,
                    Method::POST,
                    &format!("/api/v1/workspaces/{name}/start"),
                    None,
                )
                .await;
                spin.stop();
                r?;
            }
            let id = call(c, Method::GET, &format!("/api/v1/workspaces/{name}"), None).await?["id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let exports = sentinel_exports(c, &id).await?;
            if detach {
                finish(&json!({"name": name, "status": "running"}));
            }
            let mut line = exports;
            for (k, v) in env_from_args(&[], &env)? {
                line.push_str(&format!("export {k}={}; ", quote(&v)));
            }
            let wd = if clone {
                line.push_str(&clone_line());
                CLONE_DIR.to_string()
            } else {
                gdir
            };
            line.push_str(&run_line(&a, &wd, &agent_args));
            Ok(Cmd::Ssh {
                workspace: name,
                args: ssh_agent_args(line),
            })
        }
        other => Ok(other),
    }
}
