//! `msks policy`: runtime HTTP allow/deny rules, a request check and the
//! decision log (the counterpart of `sbx policy`).

use anyhow::Result;
use clap::Subcommand;
use hyper::Method;
use serde_json::{Value, json};

use crate::call;
use crate::client::Client;

#[derive(Subcommand)]
pub enum PolicyCmd {
    /// Allow requests: `[METHOD ]host[/path][?query]`. Once any allow rule
    /// names a host, only requests matching an allow rule reach it.
    Allow {
        rule: String,
        /// Apply to one workspace only.
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// Deny requests matching the rule (deny wins over allow).
    Deny {
        rule: String,
        #[arg(short, long)]
        workspace: Option<String>,
    },
    /// List the stored rules.
    Ls,
    /// Remove a rule by id.
    Rm { id: u64 },
    /// Remove every stored rule.
    Reset,
    /// What the rules decide for a request, without sending it.
    Check {
        host: String,
        #[arg(short, long)]
        workspace: Option<String>,
        #[arg(short, long, default_value = "GET")]
        method: String,
        #[arg(short, long, default_value = "/")]
        path: String,
    },
    /// The latest decisions, newest first.
    Log {
        #[arg(short, long)]
        workspace: Option<String>,
        #[arg(short, long, default_value_t = 50)]
        limit: u32,
    },
}

pub async fn run(c: &Client, cmd: PolicyCmd) -> Result<()> {
    let out = match cmd {
        PolicyCmd::Allow { rule, workspace } => add(c, "allow", rule, workspace).await?,
        PolicyCmd::Deny { rule, workspace } => add(c, "deny", rule, workspace).await?,
        PolicyCmd::Ls => {
            let v = call(c, Method::GET, "/api/v1/policy", None).await?;
            rows(v, "rules")
        }
        PolicyCmd::Rm { id } => {
            call(c, Method::DELETE, &format!("/api/v1/policy/{id}"), None).await?
        }
        PolicyCmd::Reset => call(c, Method::DELETE, "/api/v1/policy", None).await?,
        PolicyCmd::Check {
            host,
            workspace,
            method,
            path,
        } => {
            let body = json!({"host": host, "workspace": workspace, "method": method, "path": path});
            call(c, Method::POST, "/api/v1/policy/check", Some(body)).await?
        }
        PolicyCmd::Log { workspace, limit } => {
            let mut p = format!("/api/v1/policy/log?limit={limit}");
            if let Some(w) = workspace {
                p.push_str(&format!("&workspace={w}"));
            }
            rows(call(c, Method::GET, &p, None).await?, "decisions")
        }
    };
    crate::tabular::print(&out, crate::as_json())?;
    Ok(())
}

async fn add(c: &Client, action: &str, rule: String, ws: Option<String>) -> Result<Value> {
    let body = json!({"action": action, "rule": rule, "workspace": ws});
    call(c, Method::POST, "/api/v1/policy", Some(body)).await
}

/// `{key: [...]}` as the bare list, so the table has one row per entry. With
/// `--json` the whole answer is kept.
fn rows(v: Value, key: &str) -> Value {
    if crate::as_json() {
        return v;
    }
    v.get(key).cloned().unwrap_or(v)
}
