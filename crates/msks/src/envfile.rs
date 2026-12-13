//! `msks env` (sbx env / sbxenv.yaml): a sandbox described in a file,
//! `msksenv.yaml`, in the project directory. Every step runs through this
//! same binary's other verbs, so the file can say nothing the CLI cannot.
//!
//! ```yaml
//! name: demo            # workspace name (default: the directory's name)
//! agent: claude         # `env run` opens it (default: shell)
//! image: alpine-dev
//! cpus: 2
//! mem_mib: 2048
//! env: {RUST_LOG: debug}
//! ports: ["8080", "9000:3000"]
//! setup: ["apk add --no-cache python3"]   # once, as root, after create
//! ```

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const FILE: &str = "msksenv.yaml";

#[derive(Subcommand)]
pub enum EnvCmd {
    /// Show what `create` would do.
    Plan,
    /// Create the workspace, publish its ports and run the setup steps.
    Create,
    /// `create` if needed, then open the agent.
    Run {
        /// Arguments for the agent, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run a command in the environment's workspace.
    Exec {
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Remove the workspace.
    Rm,
}

#[derive(Deserialize, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Env {
    pub name: Option<String>,
    pub agent: Option<String>,
    pub image: Option<String>,
    pub cpus: Option<i64>,
    pub mem_mib: Option<i64>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub setup: Vec<String>,
}

/// The file in `dir` or the nearest parent, with the directory it sits in.
pub fn find(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().map(|d| d.join(FILE)).find(|p| p.is_file())
}

pub fn parse(text: &str) -> Result<Env> {
    if text.trim().is_empty() {
        return Ok(Env::default());
    }
    serde_yaml_ng::from_str(text).map_err(|e| anyhow::anyhow!("{e}"))
}

/// The steps as argv lists for this binary, in order.
pub fn steps(e: &Env, dir: &Path, name: &str) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let agent = e.agent.clone().unwrap_or_else(|| "shell".into());
    let mut run = s(&["run", &agent, &dir.display().to_string(), "--name", name, "--detach"]);
    if let Some(i) = &e.image {
        run.extend(["--image".into(), i.clone()]);
    }
    if let Some(c) = e.cpus {
        run.extend(["--cpus".into(), c.to_string()]);
    }
    if let Some(m) = e.mem_mib {
        run.extend(["--mem-mib".into(), m.to_string()]);
    }
    for (k, v) in &e.env {
        run.extend(["-e".into(), format!("{k}={v}")]);
    }
    let mut out = vec![run];
    for p in &e.ports {
        out.push(vec!["port".into(), "publish".into(), name.into(), p.clone()]);
    }
    for (i, cmd) in e.setup.iter().enumerate() {
        // Once per step text: the marker lives in the guest's root.
        let id = format!("{:x}", cmd.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64));
        let script = format!(
            "m=/var/lib/msks-env-{i}-{id}; [ -e \"$m\" ] || {{ {cmd}; }} && touch \"$m\""
        );
        out.push(vec!["exec".into(), "-u".into(), "root".into(), name.into(), "sh".into(), "-c".into(), script]);
    }
    out
}

fn workspace_name(e: &Env, dir: &Path) -> String {
    let raw = e
        .name
        .clone()
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "env".into());
    let mut n: String = raw
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    n = n.trim_matches('-').to_string();
    if n.is_empty() { "env".into() } else { n }
}

fn me(args: &[String]) -> Result<std::process::ExitStatus> {
    std::process::Command::new(std::env::current_exe()?)
        .args(args)
        .status()
        .context("cannot run msks")
}

pub fn run(c: EnvCmd, file: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let path = match file {
        Some(f) => PathBuf::from(f),
        None => find(&cwd).ok_or_else(|| anyhow::anyhow!("no {FILE} in {} or its parents", cwd.display()))?,
    };
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let env = parse(&text).with_context(|| path.display().to_string())?;
    let dir = path.parent().map(Path::to_path_buf).unwrap_or(cwd);
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let name = workspace_name(&env, &dir);
    let mut forward = |args: &[String]| -> Result<()> {
        let st = me(args)?;
        if !st.success() {
            std::process::exit(st.code().unwrap_or(1));
        }
        Ok(())
    };
    match c {
        EnvCmd::Plan => {
            for s in steps(&env, &dir, &name) {
                println!("msks {}", s.iter().map(|w| crate::sbx::quote(w)).collect::<Vec<_>>().join(" "));
            }
        }
        EnvCmd::Create => {
            for s in steps(&env, &dir, &name) {
                forward(&s)?;
            }
        }
        EnvCmd::Run { args } => {
            let mut s = steps(&env, &dir, &name);
            // The first step is the detached `run`: drop the flag to open the agent.
            let mut first = s.remove(0);
            first.retain(|w| w != "--detach");
            let (rest, last) = (s, first);
            // Ports and setup need the workspace up: create detached, then session.
            let mut detached = last.clone();
            detached.push("--detach".into());
            forward(&detached)?;
            for r in rest {
                forward(&r)?;
            }
            let mut open = last;
            if !args.is_empty() {
                open.push("--".into());
                open.extend(args);
            }
            let st = me(&open)?;
            std::process::exit(st.code().unwrap_or(1));
        }
        EnvCmd::Exec { cmd } => {
            if cmd.is_empty() {
                bail!("give a command after --");
            }
            let mut a = vec!["exec".to_string(), name];
            a.extend(cmd);
            let st = me(&a)?;
            std::process::exit(st.code().unwrap_or(1));
        }
        EnvCmd::Rm => forward(&["rm".into(), name])?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_becomes_run_port_and_setup_steps() {
        let e = parse("name: Demo App\nagent: claude\ncpus: 2\nenv: {A: b}\nports: ['8080']\nsetup: ['apk add jq']\n").unwrap();
        let n = workspace_name(&e, Path::new("/x/y"));
        assert_eq!(n, "demo-app");
        let s = steps(&e, Path::new("/x/y"), &n);
        assert_eq!(s[0][..3], ["run", "claude", "/x/y"]);
        assert!(s[0].contains(&"--detach".to_string()) && s[0].contains(&"A=b".to_string()));
        assert_eq!(s[1], ["port", "publish", "demo-app", "8080"]);
        assert_eq!(s[2][..4], ["exec", "-u", "root", "demo-app"]);
        assert!(s[2][6].contains("apk add jq"));
    }

    #[test]
    fn unknown_keys_and_empty_files() {
        assert!(parse("nope: 1").is_err());
        assert_eq!(parse("").unwrap(), Env::default());
        assert_eq!(workspace_name(&Env::default(), Path::new("/p/My_Proj")), "my-proj");
    }
}
