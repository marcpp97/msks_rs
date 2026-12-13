//! Live resource figures for running workspaces (`GET /api/v1/stats`).
//!
//! Read from `/proc` and the disk files; the client turns the CPU seconds
//! into a percentage between two samples. Not part of the original API.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use msks_vmm::paths;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use crate::api::{ApiError, AppState};
use crate::auth::Caller;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/stats", get(get_stats))
}

/// Process figures: (rss bytes, cpu seconds, uptime seconds).
fn proc_figures(pid: u32) -> Option<(u64, f64, f64)> {
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (cpu, start) = parse_stat(&stat)?;
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let up: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some((rss_pages * page, cpu as f64 / hz, (up - start as f64 / hz).max(0.0)))
}

/// `/proc/<pid>/stat` → (utime+stime ticks, starttime ticks). The command
/// name may contain spaces and parentheses, so count from the last `)`.
pub fn parse_stat(stat: &str) -> Option<(u64, u64)> {
    let rest = &stat[stat.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // after the name: field 3 is f[0]; utime=14 → f[11], stime=15 → f[12], starttime=22 → f[19]
    let utime: u64 = f.get(11)?.parse().ok()?;
    let stime: u64 = f.get(12)?.parse().ok()?;
    let start: u64 = f.get(19)?.parse().ok()?;
    Some((utime + stime, start))
}

fn allocated(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.blocks() * 512).unwrap_or(0)
}

async fn get_stats(
    State(st): State<Arc<AppState>>,
    caller: Caller,
) -> Result<Json<Value>, ApiError> {
    let s = st.store.clone();
    let rows = tokio::task::spawn_blocking(move || s.list_workspaces(caller.viewer()))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    let sd = st.vmm.state_dir.clone();
    let mut out = Vec::new();
    for w in rows {
        let Some(pid) = st.driver.vmm_pid(&w.id) else { continue };
        let Some((rss, cpu, up)) = proc_figures(pid) else { continue };
        let disk = allocated(&paths::overlay_path(&sd, &w.id))
            + allocated(&paths::home_volume_path(&sd, &w.id));
        out.push(json!({
            "id": w.id, "rss_bytes": rss, "cpu_seconds": cpu,
            "uptime_seconds": up, "disk_bytes": disk,
        }));
    }
    Ok(Json(json!(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_with_awkward_name() {
        let line = "42 (cloud (hyper) visor) S 1 2 3 4 5 6 7 8 9 10 111 22 0 0 20 0 3 0 5000 1 2";
        assert_eq!(parse_stat(line), Some((133, 5000)));
    }

    #[test]
    fn own_process_has_figures() {
        let (rss, _cpu, up) = proc_figures(std::process::id()).unwrap();
        assert!(rss > 0 && up >= 0.0);
    }
}
