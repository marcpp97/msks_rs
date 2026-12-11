//! The sbx-shaped verbs on top of the existing ones: `exec`, `cp`, `prune`
//! and `run <agent>`. They add no daemon API; each is built from `ssh`,
//! `rsync`, `ls`/`rm` and `create`/`start`.

use anyhow::{Result, bail};

/// An agent `run` knows: the npm package that provides it (None when the
/// image already carries it) and the command that starts it.
pub struct Agent {
    pub name: &'static str,
    pub package: Option<&'static str>,
    pub command: &'static str,
}

pub const AGENTS: &[Agent] = &[
    Agent { name: "claude", package: None, command: "claude" },
    Agent { name: "codex", package: Some("@openai/codex"), command: "codex" },
    Agent { name: "gemini", package: Some("@google/gemini-cli"), command: "gemini" },
    Agent { name: "opencode", package: Some("opencode-ai"), command: "opencode" },
    Agent { name: "copilot", package: Some("@github/copilot"), command: "copilot" },
    Agent { name: "shell", package: None, command: "bash -l" },
];

pub fn agent(name: &str) -> Result<&'static Agent> {
    AGENTS.iter().find(|a| a.name == name).ok_or_else(|| {
        let known: Vec<&str> = AGENTS.iter().map(|a| a.name).collect();
        anyhow::anyhow!("unknown agent {name:?}; known: {}", known.join(", "))
    })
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

/// The arguments `msks ssh <workspace>` takes for an `exec`.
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

/// The rsync arguments for `cp`: `-a`, plus link following when asked.
pub fn cp_rsync_args(src: &str, dst: &str, follow_links: bool) -> Result<Vec<String>> {
    let is_remote = |p: &str| crate::ssh::remote_spec(p).is_some();
    match (is_remote(src), is_remote(dst)) {
        (true, true) => bail!("copy between two sandboxes is not supported; go through the host"),
        (false, false) => bail!("one side must be `sandbox:/path`"),
        _ => {}
    }
    let mut a = vec!["-a".to_string()];
    if follow_links {
        a.push("--copy-links".into());
    }
    a.extend([src.to_string(), dst.to_string()]);
    Ok(a)
}

/// A sandbox name from an agent and a directory: 2–63 of `[a-z0-9-.]`.
pub fn sandbox_name(agent: &str, dir: &str) -> String {
    let base = dir.rsplit('/').find(|s| !s.is_empty()).unwrap_or("work");
    let clean: String = format!("{agent}-{base}")
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' })
        .collect();
    let t = clean.trim_matches(|c| c == '-' || c == '.');
    let t: String = t.chars().take(63).collect();
    if t.len() < 2 { format!("{agent}-sandbox") } else { t }
}

/// The command `run` sends: install the agent when missing, go to the
/// workspace directory and start it.
pub fn run_line(a: &Agent, dir: &str, extra: &[String]) -> String {
    let mut s = String::new();
    if let Some(p) = a.package {
        s.push_str(&format!(
            "command -v {c} >/dev/null 2>&1 || sudo npm install -g {p} || exit 1; ",
            c = a.command,
            p = p
        ));
    }
    s.push_str(&format!("cd {} && exec {}", quote(dir), a.command));
    for e in extra {
        s.push(' ');
        s.push_str(&quote(e));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn cp_needs_exactly_one_remote_side() {
        assert_eq!(
            cp_rsync_args("./a", "box:/home/msks/", false).unwrap(),
            vec!["-a", "./a", "box:/home/msks/"]
        );
        assert!(cp_rsync_args("box:/x", "./", true).unwrap().contains(&"--copy-links".to_string()));
        assert!(cp_rsync_args("a", "b", false).is_err());
        assert!(cp_rsync_args("a:/x", "b:/y", false).is_err());
    }

    #[test]
    fn names_and_agents() {
        assert_eq!(sandbox_name("claude", "/home/me/My Project/"), "claude-my-project");
        assert_eq!(sandbox_name("codex", "/"), "codex-work");
        assert!(sandbox_name("claude", &"x".repeat(200)).len() <= 63);
        assert!(agent("claude").is_ok());
        assert!(agent("nope").is_err());
        let l = run_line(agent("codex").unwrap(), "/w", &["--help".into()]);
        assert!(l.contains("npm install -g @openai/codex") && l.ends_with("cd /w && exec codex --help"));
        assert_eq!(run_line(agent("claude").unwrap(), "/w", &[]), "cd /w && exec claude");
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

fn finish(v: &Value) -> ! {
    let _ = crate::tabular::print(v, crate::as_json());
    std::process::exit(0)
}

/// Turn an sbx-shaped command into the one that does the work. `prune` and
/// `run --detach` finish here.
pub async fn translate(c: &Client, cmd: Cmd) -> Result<Cmd> {
    match cmd {
        Cmd::Exec { workspace, user, workdir, env, env_file, tty, cmd, .. } => {
            let env = env_from_args(&env_file, &env)?;
            let args = exec_ssh_args(user.as_deref(), workdir.as_deref(), &env, tty, &cmd);
            Ok(Cmd::Ssh { workspace, args })
        }
        Cmd::Cp { src, dst, follow_link } => Ok(Cmd::Rsync {
            args: cp_rsync_args(&src, &dst, follow_link)?,
        }),
        Cmd::Prune { dry_run, force } => {
            let rows = call(c, Method::GET, "/api/v1/workspaces", None).await?;
            let stale: Vec<Value> = rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|w| matches!(w["status"].as_str(), Some("stopped" | "created")))
                .collect();
            let name = |w: &Value| w["name"].as_str().or(w["id"].as_str()).unwrap_or("?").to_string();
            let names: Vec<String> = stale.iter().map(name).collect();
            if dry_run || names.is_empty() {
                finish(&json!({"would_remove": names}));
            }
            if !force {
                use std::io::{BufRead, IsTerminal, Write};
                if !std::io::stdin().is_terminal() {
                    bail!("refusing to remove {} workspaces without --force", names.len());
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
                call(c, Method::DELETE, &format!("/api/v1/workspaces/{id}"), None).await?;
                removed.push(name(w));
            }
            finish(&json!({"removed": removed}));
        }
        Cmd::Run { agent: a, path, name, image, cpus, mem_mib, env, detach, agent_args } => {
            let ag = agent(&a)?;
            let dir = std::fs::canonicalize(path.as_deref().unwrap_or("."))?
                .to_string_lossy()
                .into_owned();
            let name = name.unwrap_or_else(|| sandbox_name(ag.name, &dir));
            let row = match call(c, Method::GET, &format!("/api/v1/workspaces/{name}"), None).await {
                Ok(r) => Some(r),
                Err(e) if e.to_string().contains("404") => None,
                Err(e) => return Err(e),
            };
            if row.is_none() {
                eprintln!("== creating {name} from {image}, {dir} mounted at the same path");
                let mut args = vec![
                    "create".to_string(), name.clone(), "--image".into(), image,
                    "--share".into(), format!("{dir}:{dir}:rw"),
                ];
                for (flag, v) in [("--cpus", cpus), ("--mem-mib", mem_mib)] {
                    if let Some(v) = v {
                        args.extend([flag.to_string(), v.to_string()]);
                    }
                }
                let st = std::process::Command::new(std::env::current_exe()?)
                    .args(&args)
                    .stdout(std::process::Stdio::null())
                    .status()?;
                if !st.success() {
                    bail!("could not create {name}");
                }
            }
            let running = match &row {
                Some(r) => r["status"] == "running",
                None => false,
            };
            if !running {
                eprintln!("== starting {name}");
                call(c, Method::POST, &format!("/api/v1/workspaces/{name}/start"), None).await?;
            }
            if detach {
                finish(&json!({"name": name, "status": "running"}));
            }
            let mut line = String::new();
            for (k, v) in env_from_args(&[], &env)? {
                line.push_str(&format!("export {k}={}; ", quote(&v)));
            }
            line.push_str(&run_line(ag, &dir, &agent_args));
            Ok(Cmd::Ssh { workspace: name, args: vec!["-t".into(), line] })
        }
        other => Ok(other),
    }
}
