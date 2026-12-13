//! `msks host-tool`: which programs of this host a guest may run (through
//! the shim that calls the daemon over vsock), and the audit of the calls.
//! Rules live in the daemon (`host-tools.json`); the model is in
//! `docs/host-tools.md`.

use anyhow::Result;
use clap::Subcommand;
use hyper::Method;
use serde_json::{Value, json};

use crate::call;
use crate::client::Client;

/// Where `msks-guestd` lives in the images.
const GUESTD: &str = "/usr/sbin/msks-guestd";

#[derive(Subcommand)]
pub enum HostToolCmd {
    /// Allow a host program: `msks host-tool allow git status`, `… git log **`, `… git --any-args`.
    /// Patterns: a literal, `*` (one argument), `prefix*`, last `**` (any rest).
    /// Without arguments the tool may run with none.
    Allow(RuleArgs),
    /// Deny a call (deny wins over allow).
    Deny(RuleArgs),
    /// List the rules.
    Ls,
    /// Remove a rule by id.
    Rm { id: u64 },
    /// The audit of calls, newest first.
    Log {
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u32,
    },
    /// Link tools into a running workspace so they call the host
    /// (`/usr/local/bin/<tool>` → msks-guestd).
    Shim { workspace: String, tools: Vec<String> },
    /// Remove those links.
    Unshim { workspace: String, tools: Vec<String> },
}

#[derive(clap::Args)]
pub struct RuleArgs {
    /// Only calls whose working directory (a guest path) is this or below.
    #[arg(long)]
    cwd: Option<String>,
    /// One workspace only.
    #[arg(short, long)]
    workspace: Option<String>,
    /// Accept any arguments (same as a final `**`).
    #[arg(long)]
    any_args: bool,
    tool: String,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

fn body(action: &str, a: RuleArgs) -> Value {
    let mut args = a.args;
    if a.any_args {
        args.push("**".into());
    }
    json!({"action": action, "tool": a.tool, "args": args, "cwd": a.cwd, "workspace": a.workspace})
}

fn script(tools: &[String], remove: bool) -> Result<String> {
    let mut s = String::new();
    for t in tools {
        anyhow::ensure!(
            !t.is_empty() && !t.starts_with(['-', '.']) && t.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)),
            "not a program name: {t:?}"
        );
        if remove {
            s += &format!("[ \"$(readlink /usr/local/bin/{t})\" = {GUESTD} ] && rm -f /usr/local/bin/{t}; ");
        } else {
            s += &format!("mkdir -p /usr/local/bin && ln -sf {GUESTD} /usr/local/bin/{t} || exit 1; ");
        }
    }
    s += "true";
    Ok(s)
}

pub async fn run(c: &Client, cmd: HostToolCmd) -> Result<()> {
    let out = match cmd {
        HostToolCmd::Allow(a) => call(c, Method::POST, "/api/v1/host-tools", Some(body("allow", a))).await?,
        HostToolCmd::Deny(a) => call(c, Method::POST, "/api/v1/host-tools", Some(body("deny", a))).await?,
        HostToolCmd::Ls => {
            let v = call(c, Method::GET, "/api/v1/host-tools", None).await?;
            if crate::as_json() { v } else { v["rules"].clone() }
        }
        HostToolCmd::Rm { id } => call(c, Method::DELETE, &format!("/api/v1/host-tools/{id}"), None).await?,
        HostToolCmd::Log { limit } => {
            let v = call(c, Method::GET, &format!("/api/v1/host-tools/log?limit={limit}"), None).await?;
            if crate::as_json() { v } else { v["calls"].clone() }
        }
        HostToolCmd::Shim { workspace, tools } | HostToolCmd::Unshim { workspace, tools } => {
            unreachable!("handled below: {workspace} {tools:?}")
        }
    };
    crate::tabular::print(&out, crate::as_json())?;
    Ok(())
}

/// `shim`/`unshim`: run the link commands in the guest as root.
pub async fn shim(c: &Client, workspace: &str, tools: &[String], remove: bool) -> Result<()> {
    let sc = script(tools, remove)?;
    if !crate::session::quiet(c, workspace, &sc).await {
        anyhow::bail!("could not {} the links in {workspace} (is it running?)", if remove { "remove" } else { "create" });
    }
    println!("{} {}: {}", if remove { "unlinked" } else { "linked" }, workspace, tools.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shim_script_is_valid_and_checks_names() {
        let s = script(&["git".into(), "gh".into()], false).unwrap();
        assert!(s.contains("ln -sf /usr/sbin/msks-guestd /usr/local/bin/git"));
        assert!(std::process::Command::new("sh").args(["-n", "-c", &s]).status().unwrap().success());
        assert!(script(&["a b".into()], false).is_err());
        assert!(script(&["../x".into()], true).is_err());
    }
}
