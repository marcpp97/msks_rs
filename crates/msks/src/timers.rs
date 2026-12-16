//! `msks ttl` and `msks schedule`: a workspace's lifetime and the commands the
//! daemon runs inside it on a timer (see `msksd/src/lifecycle.rs`).

use anyhow::{Result, bail};
use clap::Subcommand;
use hyper::Method;
use msks_core::sched::{human, parse_duration, parse_hhmm, parse_span};
use serde_json::{Value, json};

use crate::client::Client;

#[derive(Subcommand)]
pub enum TtlCmd {
    /// Stop a workspace after DURATION (e.g. 2h, 1d); with --rm, remove it instead.
    Set {
        workspace: String,
        duration: String,
        /// Remove the workspace (and its disks) when the time is up, not just stop it.
        #[arg(long)]
        rm: bool,
    },
    /// List the workspaces that have a TTL.
    #[command(alias = "list")]
    Ls,
    /// Drop a workspace's TTL.
    #[command(alias = "clear", alias = "remove")]
    Rm { workspace: String },
}

#[derive(Subcommand)]
pub enum ScheduleCmd {
    /// Run a command inside a workspace on a timer: --every 30m or --at 03:00 (local time).
    Add {
        workspace: String,
        /// Interval (at least 1m): 30m, 2h, 1d…
        #[arg(long, conflicts_with = "at")]
        every: Option<String>,
        /// Daily at HH:MM, in the host's local time.
        #[arg(long)]
        at: Option<String>,
        /// Guest user the command runs as.
        #[arg(short, long, default_value = "root")]
        user: String,
        /// The command line, after `--`.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// List scheduled commands (of one workspace, or all).
    #[command(alias = "list")]
    Ls { workspace: Option<String> },
    /// Remove a scheduled command.
    #[command(alias = "remove")]
    Rm { workspace: String, id: i64 },
    /// Run a scheduled command now and print its result.
    Run { workspace: String, id: i64 },
}

fn when(secs: i64) -> String {
    human(secs.max(0) as u64)
}

pub async fn run_ttl(c: &Client, cmd: TtlCmd, json_out: bool) -> Result<()> {
    let w = |r: &str| format!("/api/v1/workspaces/{r}/ttl");
    match cmd {
        TtlCmd::Set { workspace, duration, rm } => {
            let secs = parse_duration(&duration).map_err(anyhow::Error::msg)?;
            if secs == 0 {
                bail!("a TTL must be at least 1s");
            }
            let action = if rm { "rm" } else { "stop" };
            let v = crate::call(c, Method::PUT, &w(&workspace), Some(json!({"seconds": secs, "action": action}))).await?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                let verb = if rm { "removed" } else { "stopped" };
                println!("{workspace} will be {verb} in {}", human(secs));
            }
        }
        TtlCmd::Rm { workspace } => {
            let v = crate::call(c, Method::DELETE, &w(&workspace), None).await?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else if v["cleared"] == true {
                println!("Removed the TTL of {workspace}");
            } else {
                println!("{workspace} has no TTL");
            }
        }
        TtlCmd::Ls => {
            let v = crate::call(c, Method::GET, "/api/v1/ttl", None).await?;
            let rows = v.as_array().cloned().unwrap_or_default();
            if json_out {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No workspace has a TTL");
            } else {
                println!("{:<24} {:<8} EXPIRES IN", "WORKSPACE", "ACTION");
                for r in &rows {
                    println!(
                        "{:<24} {:<8} {}",
                        r["name"].as_str().unwrap_or(r["workspace_id"].as_str().unwrap_or("")),
                        r["action"].as_str().unwrap_or(""),
                        when(r["remaining_secs"].as_i64().unwrap_or(0))
                    );
                }
            }
        }
    }
    Ok(())
}

fn schedule_body(every: Option<&str>, at: Option<&str>, user: &str, command: &[String]) -> Result<Value> {
    let mut b = json!({"command": command.join(" "), "user": user});
    match (every, at) {
        (Some(e), None) => b["every_secs"] = parse_span(e).map_err(anyhow::Error::msg)?.into(),
        (None, Some(t)) => {
            parse_hhmm(t).map_err(anyhow::Error::msg)?;
            b["at"] = t.into();
        }
        _ => bail!("give exactly one of --every DURATION or --at HH:MM"),
    }
    Ok(b)
}

fn timing(r: &Value) -> String {
    match (r["every_secs"].as_i64(), r["at"].as_str()) {
        (Some(e), _) => format!("every {}", human(e as u64)),
        (None, Some(t)) => format!("daily {t}"),
        _ => "-".into(),
    }
}

pub async fn run_schedule(c: &Client, cmd: ScheduleCmd, json_out: bool) -> Result<()> {
    match cmd {
        ScheduleCmd::Add { workspace, every, at, user, command } => {
            let b = schedule_body(every.as_deref(), at.as_deref(), &user, &command)?;
            let v = crate::call(c, Method::POST, &format!("/api/v1/workspaces/{workspace}/schedules"), Some(b)).await?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                println!("Scheduled #{} on {workspace}: {} — {}", v["id"], timing(&v), v["command"].as_str().unwrap_or(""));
            }
        }
        ScheduleCmd::Ls { workspace } => {
            let path = match &workspace {
                Some(w) => format!("/api/v1/workspaces/{w}/schedules"),
                None => "/api/v1/schedules".into(),
            };
            let v = crate::call(c, Method::GET, &path, None).await?;
            let rows = v.as_array().cloned().unwrap_or_default();
            if json_out {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("No scheduled commands");
            } else {
                println!("{:<4} {:<20} {:<14} {:<26} COMMAND", "ID", "WORKSPACE", "WHEN", "LAST");
                for r in &rows {
                    println!(
                        "{:<4} {:<20} {:<14} {:<26} {}",
                        r["id"],
                        r["name"].as_str().unwrap_or(r["workspace_id"].as_str().unwrap_or("")),
                        timing(r),
                        r["last_status"].as_str().unwrap_or("never ran"),
                        r["command"].as_str().unwrap_or("")
                    );
                }
            }
        }
        ScheduleCmd::Rm { workspace, id } => {
            crate::call(c, Method::DELETE, &format!("/api/v1/workspaces/{workspace}/schedules/{id}"), None).await?;
            println!("Removed schedule #{id}");
        }
        ScheduleCmd::Run { workspace, id } => {
            let v = crate::call(c, Method::POST, &format!("/api/v1/workspaces/{workspace}/schedules/{id}/run"), None).await?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                print!("{}", v["output"].as_str().unwrap_or(""));
                println!("-- {}", v["status"].as_str().unwrap_or(""));
            }
            if v["status"] != "ok" {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        let cmd = vec!["apk".to_string(), "upgrade".into()];
        let b = schedule_body(Some("2h"), None, "root", &cmd).unwrap();
        assert_eq!((b["every_secs"].as_u64(), b["command"].as_str()), (Some(7200), Some("apk upgrade")));
        assert_eq!(schedule_body(None, Some("03:30"), "msks", &cmd).unwrap()["at"], "03:30");
        assert!(schedule_body(Some("10s"), None, "root", &cmd).is_err());
        assert!(schedule_body(None, Some("25:00"), "root", &cmd).is_err());
        assert!(schedule_body(None, None, "root", &cmd).is_err());
        assert!(schedule_body(Some("1h"), Some("03:00"), "root", &cmd).is_err());
    }

    #[test]
    fn timing_text() {
        assert_eq!(timing(&json!({"every_secs": 5400})), "every 1h30m");
        assert_eq!(timing(&json!({"at": "03:00"})), "daily 03:00");
    }
}
