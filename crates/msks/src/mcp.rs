//! `msks mcp` (sbx mcp): MCP servers the agents in the VMs get. The list
//! lives in `~/.config/msks/mcp.json`; when `msks agent` or `msks run` opens
//! an agent, a few lines register the servers with that agent's own CLI
//! first. A stdio server runs inside the VM (its `env` values are literal:
//! use a secret placeholder, never the real key); a `--url` server is
//! reached from the VM through the egress policy.

use anyhow::{Result, bail};
use clap::Subcommand;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

use crate::sbx::quote;

#[derive(Subcommand)]
pub enum McpCmd {
    /// Add (or replace) a server: `msks mcp add NAME -- cmd args…` or `--url URL`.
    Add {
        name: String,
        #[arg(long)]
        url: Option<String>,
        /// KEY=VALUE for a stdio server; repeatable.
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// List the servers.
    Ls,
    /// Remove a server.
    Rm { name: String },
    /// Which agents get the servers and how.
    Status,
    /// One server's entry as stored.
    Inspect { name: String },
    /// Register the servers (or one) with the agent of a running workspace now
    /// (sbx mcp load); `agent` and `run` do it on their own when they open.
    Load { workspace: String, name: Option<String> },
    /// Remove the servers (or one) from the agent of a running workspace.
    Unload { workspace: String, name: Option<String> },
}

/// A guest script that registers `servers` with the agent `/etc/msks/agent`
/// names, the way its definition's `mcp` says.
pub fn load_script(servers: &Map<String, Value>) -> String {
    let mut s = String::from("[ -r /etc/profile.d/claude.sh ] && . /etc/profile.d/claude.sh; export PATH=\"$HOME/.local/bin:$PATH\"; ");
    s += &crate::sbx::default_def_loader();
    s += &case_mcp(|k| format!("{}true", setup_line_for(servers, k)));
    s
}

/// The inverse of `load_script` for the named servers.
pub fn unload_script(names: &[String]) -> String {
    let mut s = String::from("[ -r /etc/profile.d/claude.sh ] && . /etc/profile.d/claude.sh; export PATH=\"$HOME/.local/bin:$PATH\"; ");
    s += &crate::sbx::default_def_loader();
    s += &case_mcp(|k| {
        let f = match k {
            "claude" => "claude mcp remove -s user",
            "codex" => "codex mcp remove",
            _ => "gemini mcp remove -s user",
        };
        let mut l = String::new();
        for n in names {
            l += &format!("{f} {} >/dev/null 2>&1; ", quote(n));
        }
        l + "true"
    });
    s
}

/// `case "$mcp"` over the kinds the guest definition can name.
fn case_mcp(body: impl Fn(&str) -> String) -> String {
    let mut s = String::from("case \"$mcp\" in ");
    for k in ["claude", "codex", "gemini"] {
        s += &format!("{k}) {};; ", body(k));
    }
    s + "*) echo \"the agent $A has no MCP support (mcp= in its definition)\" >&2; exit 1;; esac"
}

/// For `run`/`agent`: registers the stored servers according to `$mcp`
/// (best effort; nothing when there are none).
pub fn setup_block() -> String {
    let servers = load();
    if servers.is_empty() {
        return String::new();
    }
    let mut s = String::from("case \"$mcp\" in ");
    for k in ["claude", "codex", "gemini"] {
        s += &format!("{k}) {}true;; ", setup_line_for(&servers, k));
    }
    s + "esac; "
}

/// The servers `load`/`unload` act on: all, or the one named.
pub fn pick(name: &Option<String>) -> Result<Map<String, Value>> {
    let m = load();
    match name {
        None => Ok(m),
        Some(n) => match m.get(n) {
            Some(e) => Ok(Map::from_iter([(n.clone(), e.clone())])),
            None => bail!("no MCP server {n:?}"),
        },
    }
}

fn path() -> Option<PathBuf> {
    Some(crate::identity::config_dir()?.join("mcp.json"))
}

pub fn load() -> Map<String, Value> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(m: &Map<String, Value>) -> Result<()> {
    let p = path().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(m)? + "\n")?;
    Ok(())
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn run(c: McpCmd, json_out: bool) -> Result<()> {
    let mut m = load();
    match c {
        McpCmd::Add { name, url, env, command } => {
            if !valid_name(&name) {
                bail!("a server name is letters, digits, - and _ (got {name:?})");
            }
            let entry = match (url, command.split_first()) {
                (Some(u), None) => {
                    if !(u.starts_with("https://") || u.starts_with("http://")) {
                        bail!("--url wants an http(s) URL");
                    }
                    json!({"url": u})
                }
                (None, Some((cmd, args))) => {
                    let mut e = Map::new();
                    for kv in &env {
                        let (k, v) = crate::sbx::env_pair(kv)?;
                        e.insert(k, Value::String(v));
                    }
                    json!({"command": cmd, "args": args, "env": e})
                }
                _ => bail!("give either --url URL or a command after --"),
            };
            m.insert(name, entry);
            save(&m)?;
        }
        McpCmd::Rm { name } => {
            if m.remove(&name).is_none() {
                bail!("no MCP server {name:?}");
            }
            save(&m)?;
        }
        McpCmd::Inspect { name } => match m.get(&name) {
            Some(e) => println!("{}", serde_json::to_string_pretty(e)?),
            None => bail!("no MCP server {name:?}"),
        },
        McpCmd::Load { .. } | McpCmd::Unload { .. } => unreachable!("handled with a client"),
        McpCmd::Ls | McpCmd::Status => {
            if json_out {
                println!("{}", serde_json::to_string_pretty(&Value::Object(m))?);
            } else if m.is_empty() {
                println!("no MCP servers; add one with `msks mcp add NAME -- command args`");
            } else {
                for (n, e) in &m {
                    let what = e["url"].as_str().map(str::to_string).unwrap_or_else(|| {
                        let a: Vec<&str> = e["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                        format!("{} {}", e["command"].as_str().unwrap_or(""), a.join(" "))
                    });
                    println!("{n:<16} {what}");
                }
                println!("applied when an agent opens: claude, codex, gemini");
            }
        }
    }
    Ok(())
}

/// The shell lines that register `servers` with `agent`'s CLI (best effort:
/// a failure never stops the agent from opening). Empty for other agents.
pub fn setup_line_for(servers: &Map<String, Value>, agent: &str) -> String {
    let mut s = String::new();
    for (name, e) in servers {
        let n = quote(name);
        let line = match agent {
            "claude" => {
                let mut j = e.clone();
                j["type"] = json!(if e.get("url").is_some() { "http" } else { "stdio" });
                format!(
                    "claude mcp remove -s user {n} >/dev/null 2>&1; claude mcp add-json -s user {n} {} >/dev/null 2>&1",
                    quote(&j.to_string())
                )
            }
            "codex" if e.get("command").is_some() => {
                let mut l = format!("codex mcp remove {n} >/dev/null 2>&1; codex mcp add {n}");
                for (k, v) in e["env"].as_object().into_iter().flatten() {
                    l += &format!(" --env {}", quote(&format!("{k}={}", v.as_str().unwrap_or(""))));
                }
                l += " --";
                l += &format!(" {}", quote(e["command"].as_str().unwrap_or("")));
                for a in e["args"].as_array().into_iter().flatten() {
                    l += &format!(" {}", quote(a.as_str().unwrap_or("")));
                }
                l + " >/dev/null 2>&1"
            }
            "gemini" => {
                if let Some(u) = e["url"].as_str() {
                    format!("gemini mcp add -s user -t http {n} {} >/dev/null 2>&1", quote(u))
                } else {
                    let mut l = "gemini mcp add -s user".to_string();
                    for (k, v) in e["env"].as_object().into_iter().flatten() {
                        l += &format!(" -e {}", quote(&format!("{k}={}", v.as_str().unwrap_or(""))));
                    }
                    l += &format!(" {n} {}", quote(e["command"].as_str().unwrap_or("")));
                    for a in e["args"].as_array().into_iter().flatten() {
                        l += &format!(" {}", quote(a.as_str().unwrap_or("")));
                    }
                    l + " >/dev/null 2>&1"
                }
            }
            _ => continue,
        };
        s += &format!("{line} || true; ");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_gets_add_json_and_others_their_own_cli() {
        let mut m = Map::new();
        m.insert("fs".into(), json!({"command": "npx", "args": ["-y", "srv"], "env": {"K": "v w"}}));
        m.insert("web".into(), json!({"url": "https://x.example/mcp"}));
        let c = setup_line_for(&m, "claude");
        assert!(c.contains("claude mcp add-json -s user fs '") && c.contains("\"type\":\"stdio\""), "{c}");
        assert!(c.contains("\"type\":\"http\""), "{c}");
        let x = setup_line_for(&m, "codex");
        assert!(x.contains("codex mcp add fs --env 'K=v w' -- npx -y srv"), "{x}");
        assert!(!x.contains("web"), "codex has no url servers here: {x}");
        assert!(setup_line_for(&m, "copilot").is_empty());
        let sh = std::process::Command::new("sh").args(["-n", "-c", &c]).status().unwrap();
        assert!(sh.success());
    }

    #[test]
    fn load_and_unload_scripts_are_valid_shell() {
        let mut m = Map::new();
        m.insert("fs".into(), json!({"command": "npx", "args": ["-y", "srv"], "env": {}}));
        let l = load_script(&m);
        assert!(l.contains("claude) claude mcp remove -s user fs"), "{l}");
        let u = unload_script(&["fs".into()]);
        assert!(u.contains("codex) codex mcp remove fs"), "{u}");
        for sc in [l, u] {
            assert!(std::process::Command::new("sh").args(["-n", "-c", &sc]).status().unwrap().success());
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("a-b_1") && !valid_name("a b") && !valid_name(""));
    }
}
