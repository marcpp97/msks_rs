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
    /// Allow-list presets (opt-in, nothing is applied by default): without a
    /// name it lists them; with one it adds an allow rule per host.
    Preset {
        name: Option<String>,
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
    /// Held requests of an interactive workspace (sbx policy approval): ls, respond, watch.
    #[command(subcommand)]
    Approval(ApprovalCmd),
    /// The latest decisions, newest first.
    Log {
        #[arg(short, long)]
        workspace: Option<String>,
        #[arg(short, long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum ApprovalCmd {
    /// Requests held for a decision (`--decision pending` is the default).
    Ls {
        workspace: String,
        #[arg(long, default_value = "pending")]
        decision: String,
    },
    /// Answer one held request: `--option allow|deny` (`--duration tilrestart|once|5m|15m|forever`).
    Respond {
        workspace: String,
        request: String,
        #[arg(long, value_parser = ["allow", "deny"])]
        option: String,
        #[arg(long, default_value = "tilrestart")]
        duration: String,
    },
    /// Answer held requests interactively (= `msks egress watch`).
    Watch { workspace: String },
}

/// Hosts a coding agent usually needs, grouped (rules are `host`; `*.` covers subdomains).
pub const PRESETS: &[(&str, &[&str])] = &[
    (
        "llm",
        &[
            "api.anthropic.com",
            "api.openai.com",
            "generativelanguage.googleapis.com",
            "api.githubcopilot.com",
            "api.mistral.ai",
            "api.groq.com",
            "api.deepseek.com",
            "openrouter.ai",
        ],
    ),
    (
        "packages",
        &[
            "registry.npmjs.org",
            "pypi.org",
            "files.pythonhosted.org",
            "crates.io",
            "static.crates.io",
            "index.crates.io",
            "static.rust-lang.org",
            "proxy.golang.org",
            "sum.golang.org",
            "rubygems.org",
            "repo.maven.apache.org",
            "dl-cdn.alpinelinux.org",
        ],
    ),
    (
        "github",
        &[
            "github.com",
            "api.github.com",
            "raw.githubusercontent.com",
            "objects.githubusercontent.com",
            "codeload.github.com",
        ],
    ),
];

/// Hosts of the named preset; `balanced` is all of them.
pub fn preset_hosts(name: &str) -> Option<Vec<&'static str>> {
    if name == "balanced" {
        return Some(PRESETS.iter().flat_map(|(_, h)| h.iter().copied()).collect());
    }
    PRESETS.iter().find(|(n, _)| *n == name).map(|(_, h)| h.to_vec())
}

pub async fn run(c: &Client, cmd: PolicyCmd) -> Result<()> {
    let out = match cmd {
        PolicyCmd::Approval(a) => {
            let e = match a {
                ApprovalCmd::Ls { workspace, decision } => crate::egress::EgressCmd::Ls {
                    workspace,
                    decision: Some(decision),
                    limit: 100,
                },
                ApprovalCmd::Respond {
                    workspace,
                    request,
                    option,
                    duration,
                } => crate::egress::EgressCmd::Decide {
                    workspace,
                    request,
                    decision: option,
                    duration,
                },
                ApprovalCmd::Watch { workspace } => crate::egress::EgressCmd::Watch {
                    workspace,
                    auto: None,
                    duration: "tilrestart".into(),
                    count: None,
                },
            };
            return crate::egress::run(c, e).await;
        }
        PolicyCmd::Preset { name: None, .. } => {
            let mut list: Vec<Value> = PRESETS
                .iter()
                .map(|(n, h)| json!({"preset": n, "hosts": h.join(" ")}))
                .collect();
            list.push(json!({"preset": "balanced", "hosts": "all of the above"}));
            rows(json!({"presets": list}), "presets")
        }
        PolicyCmd::Preset { name: Some(n), workspace } => {
            let hosts = preset_hosts(&n).ok_or_else(|| anyhow::anyhow!("unknown preset '{n}' (llm, packages, github, balanced)"))?;
            let mut added = 0;
            for h in &hosts {
                add(c, "allow", (*h).to_string(), workspace.clone()).await?;
                added += 1;
            }
            json!({"preset": n, "allowed": added})
        }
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

#[cfg(test)]
mod tests {
    #[test]
    fn presets_resolve_and_balanced_is_the_union() {
        let all = super::preset_hosts("balanced").unwrap();
        assert!(all.contains(&"api.anthropic.com") && all.contains(&"registry.npmjs.org") && all.contains(&"github.com"));
        assert_eq!(super::preset_hosts("github").unwrap().len(), 5);
        assert!(super::preset_hosts("nope").is_none());
    }
}
