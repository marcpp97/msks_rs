//! Live resource figures for running workspaces (`GET /api/v1/stats`).
//!
//! Read from `/proc` and the disk files; the client turns the CPU seconds
//! into a percentage between two samples. Not part of the original API.

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use msks_vmm::paths;
use serde_json::{Value, json};
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use crate::api::{ApiError, AppState};
use crate::auth::Caller;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/stats", get(get_stats))
        .route("/api/v1/stats/history", get(get_history))
}

/// Seconds between samples, and how many are kept (720 × 5 s = one hour).
const KEEP: usize = 720;

fn tick_ms() -> u64 {
    std::env::var("MSKSD_STATS_TICK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 20)
        .unwrap_or(5000)
}

/// One workspace sample: time, rss bytes, cpu percent of one core, disk bytes.
type WsSample = [f64; 4];
/// One host sample: time, cpu percent of the whole host, ram used, disk free.
type HostSample = [f64; 4];

#[derive(Default)]
struct History {
    ws: HashMap<String, VecDeque<WsSample>>,
    host: VecDeque<HostSample>,
    /// Last cpu seconds per workspace and the host's (busy, total) ticks.
    last_cpu: HashMap<String, (f64, f64)>,
    last_host: Option<(u64, u64)>,
}

static HISTORY: OnceLock<Mutex<History>> = OnceLock::new();

fn history() -> &'static Mutex<History> {
    HISTORY.get_or_init(|| Mutex::new(History::default()))
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() >= KEEP {
        q.pop_front();
    }
    q.push_back(v);
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// `/proc/stat` first line → (busy ticks, total ticks).
pub fn parse_host_cpu(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().next()?;
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 5 {
        return None;
    }
    let total: u64 = v.iter().take(8).sum();
    let idle = v[3] + v[4];
    Some((total.saturating_sub(idle), total))
}

/// `/proc/meminfo` → (MemTotal, MemAvailable) in bytes.
pub fn parse_meminfo(t: &str) -> Option<(u64, u64)> {
    let get = |k: &str| {
        t.lines()
            .find_map(|l| l.strip_prefix(k))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|n| n.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    Some((get("MemTotal:")?, get("MemAvailable:")?))
}

fn disk_space(p: &Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: statvfs fills a zeroed struct for a valid NUL-terminated path.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut s) != 0 {
            return None;
        }
        let f = s.f_frsize as u64;
        Some((s.f_blocks as u64 * f, s.f_bavail as u64 * f))
    }
}

fn host_figures(sd: &Path) -> (u64, u64, u64, u64) {
    let (mt, ma) = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| parse_meminfo(&t))
        .unwrap_or((0, 0));
    let (dt, df) = disk_space(&msks_images::storage::heavy_dir(sd)).unwrap_or((0, 0));
    (mt, ma, dt, df)
}

/// Take one sample of every running workspace and of the host.
async fn sample_once(st: &Arc<AppState>) {
    let s = st.store.clone();
    let Ok(Ok(rows)) = tokio::task::spawn_blocking(move || s.list_workspaces(msks_store::Viewer::Daemon)).await
    else {
        return;
    };
    let sd = st.vmm.state_dir.clone();
    let t = now_secs();
    let mut h = history().lock().unwrap_or_else(|e| e.into_inner());
    let live: std::collections::HashSet<&str> = rows.iter().map(|w| w.id.as_str()).collect();
    h.ws.retain(|id, _| live.contains(id.as_str()));
    h.last_cpu.retain(|id, _| live.contains(id.as_str()));
    for w in &rows {
        let Some(pid) = st.driver.vmm_pid(&w.id) else {
            h.last_cpu.remove(&w.id);
            continue;
        };
        let Some((rss, cpu, _)) = proc_figures(pid) else { continue };
        let disk = allocated(&paths::overlay_path(&sd, &w.id)) + allocated(&paths::home_volume_path(&sd, &w.id));
        let pct = h.last_cpu.get(&w.id).map_or(0.0, |(c0, t0)| {
            let dt = t - t0;
            if dt > 0.05 { ((cpu - c0) / dt * 100.0).max(0.0) } else { 0.0 }
        });
        h.last_cpu.insert(w.id.clone(), (cpu, t));
        push(h.ws.entry(w.id.clone()).or_default(), [t, rss as f64, pct, disk as f64]);
    }
    let cur = std::fs::read_to_string("/proc/stat").ok().and_then(|t| parse_host_cpu(&t));
    let pct = match (h.last_host, cur) {
        (Some((b0, t0)), Some((b1, t1))) if t1 > t0 => (b1 - b0) as f64 * 100.0 / (t1 - t0) as f64,
        _ => 0.0,
    };
    h.last_host = cur;
    let (mt, ma, _, df) = host_figures(&sd);
    push(&mut h.host, [t, pct, mt.saturating_sub(ma) as f64, df as f64]);
}

pub fn spawn(st: &Arc<AppState>) {
    let st = st.clone();
    tokio::spawn(async move {
        loop {
            sample_once(&st).await;
            tokio::time::sleep(std::time::Duration::from_millis(tick_ms())).await;
        }
    });
}

#[derive(Deserialize)]
struct HistQuery {
    /// Only this workspace (id or name); default every visible one.
    id: Option<String>,
}

async fn get_history(
    State(st): State<Arc<AppState>>,
    caller: Caller,
    Query(q): Query<HistQuery>,
) -> Result<Json<Value>, ApiError> {
    let s = st.store.clone();
    let rows = tokio::task::spawn_blocking(move || s.list_workspaces(caller.viewer()))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    let (mt, ma, dt, df) = host_figures(&st.vmm.state_dir);
    let load1 = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|t| t.split_whitespace().next().and_then(|n| n.parse::<f64>().ok()))
        .unwrap_or(0.0);
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let h = history().lock().unwrap_or_else(|e| e.into_inner());
    let mut ws = serde_json::Map::new();
    for w in &rows {
        if q.id.as_ref().is_some_and(|i| *i != w.id && Some(i) != w.name.as_ref()) {
            continue;
        }
        if let Some(d) = h.ws.get(&w.id) {
            ws.insert(w.id.clone(), json!(d));
        }
    }
    Ok(Json(json!({
        "interval": tick_ms() as f64 / 1000.0,
        "now": now_secs(),
        "host": {
            "cpus": cpus, "load1": load1,
            "mem_total": mt, "mem_available": ma,
            "disk_total": dt, "disk_free": df,
            "samples": h.host,
        },
        "workspaces": ws,
    })))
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
            "disk_root_bytes": allocated(&paths::overlay_path(&sd, &w.id)),
            "disk_home_bytes": allocated(&paths::home_volume_path(&sd, &w.id)),
        }));
    }
    Ok(Json(json!(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_cpu_and_memory_parse() {
        assert_eq!(parse_host_cpu("cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2"), Some((150, 1000)));
        assert_eq!(parse_host_cpu("nope"), None);
        let m = "MemTotal:       16000 kB\nMemFree: 1 kB\nMemAvailable:    4000 kB\n";
        assert_eq!(parse_meminfo(m), Some((16000 * 1024, 4000 * 1024)));
    }

    #[test]
    fn history_is_a_ring() {
        let mut q = VecDeque::new();
        for i in 0..(KEEP + 10) {
            push(&mut q, i);
        }
        assert_eq!((q.len(), q[0]), (KEEP, 10));
    }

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
