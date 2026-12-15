//! Workspace TTLs and scheduled commands (not part of the original API).
//!
//! A TTL stops (default) or removes a workspace once it expires; a schedule
//! runs a shell line inside a running workspace over the guest agent, every N
//! seconds or daily at a local time. One loop in the daemon checks both.

use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use msks_agent_proto::{Exec, Frame, Kind};
use msks_store::sched::{NewSchedule, next_daily};
use msks_store::{Viewer, Workspace};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::api::{ApiError, ApiResult, AppState, Shared, db, host_mismatch, workspace_or_404};
use crate::auth::Scoped;

const OUTPUT_KEEP: usize = 2000;
const RUN_LIMIT: Duration = Duration::from_secs(3600);

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/ttl", get(list_ttls))
        .route("/api/v1/workspaces/{id}/ttl", get(get_ttl).put(put_ttl).delete(delete_ttl))
        .route("/api/v1/schedules", get(list_all_schedules))
        .route("/api/v1/workspaces/{id}/schedules", get(list_schedules).post(add_schedule))
        .route("/api/v1/workspaces/{id}/schedules/{sid}", delete(delete_schedule))
        .route("/api/v1/workspaces/{id}/schedules/{sid}/run", post(run_now))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct TtlBody {
    seconds: i64,
    #[serde(default)]
    action: Option<String>,
}

fn ttl_json(ws: &str, at: i64, action: &str) -> Value {
    json!({"workspace_id": ws, "expires_at": at, "remaining_secs": (at - unix_now()).max(0), "action": action})
}

async fn put_ttl(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
    Json(b): Json<TtlBody>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    if b.seconds < 1 || b.seconds > msks_core::sched::MAX_SECS as i64 {
        return Err(ApiError::validation("seconds", "must be between 1 second and 366 days"));
    }
    let action = b.action.unwrap_or_else(|| "stop".into());
    if action != "stop" && action != "rm" {
        return Err(ApiError::validation("action", "must be stop or rm"));
    }
    let at = unix_now() + b.seconds;
    let (id, a) = (w.id.clone(), action.clone());
    db(&st, move |s| s.set_ttl(&id, at, &a)).await?;
    Ok(Json(ttl_json(&w.id, at, &action)))
}

async fn get_ttl(State(st): Shared, scope: Scoped, Path(r): Path<String>) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let id = w.id.clone();
    Ok(Json(match db(&st, move |s| s.get_ttl(&id)).await? {
        Some((at, a)) => ttl_json(&w.id, at, &a),
        None => json!({"workspace_id": w.id, "expires_at": null, "action": null}),
    }))
}

async fn delete_ttl(State(st): Shared, scope: Scoped, Path(r): Path<String>) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let id = w.id.clone();
    let removed = db(&st, move |s| s.clear_ttl(&id)).await?;
    Ok(Json(json!({"workspace_id": w.id, "cleared": removed})))
}

async fn list_ttls(State(st): Shared, scope: Scoped) -> ApiResult<Json<Vec<Value>>> {
    let rows = db(&st, move |s| Ok((s.list_workspaces(scope.0)?, s.list_ttls()?))).await?;
    let (wss, ttls) = rows;
    Ok(Json(
        ttls.iter()
            .filter_map(|(id, at, a)| {
                let w = wss.iter().find(|w| &w.id == id)?;
                let mut v = ttl_json(id, *at, a);
                v["name"] = json!(w.name);
                Some(v)
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
struct ScheduleBody {
    command: String,
    #[serde(default)]
    every_secs: Option<i64>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

async fn add_schedule(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
    Json(b): Json<ScheduleBody>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    if b.command.trim().is_empty() {
        return Err(ApiError::validation("command", "must not be empty"));
    }
    let now = unix_now();
    let (every, at, next) = match (b.every_secs, b.at.as_deref()) {
        (Some(e), None) if (1..=msks_core::sched::MAX_SECS as i64).contains(&e) => (Some(e), None, now + e),
        (Some(_), None) => return Err(ApiError::validation("every_secs", "must be between 1 second and 366 days")),
        (None, Some(t)) => {
            let (h, m) = msks_core::sched::parse_hhmm(t).map_err(|e| ApiError::validation("at", e))?;
            (None, Some(format!("{h:02}:{m:02}")), next_daily(now, h, m))
        }
        _ => return Err(ApiError::validation("every_secs", "give exactly one of every_secs or at")),
    };
    let user = b.user.unwrap_or_else(|| "root".into());
    let (id, cmd) = (w.id.clone(), b.command);
    let row = db(&st, move |s| {
        s.add_schedule(&id, &NewSchedule { every_secs: every, daily_at: at.as_deref(), command: &cmd, run_as: &user, next_run: next })
    })
    .await?;
    Ok(Json(row))
}

async fn list_schedules(State(st): Shared, scope: Scoped, Path(r): Path<String>) -> ApiResult<Json<Vec<Value>>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let id = w.id.clone();
    Ok(Json(db(&st, move |s| s.list_schedules(Some(&id))).await?))
}

async fn list_all_schedules(State(st): Shared, scope: Scoped) -> ApiResult<Json<Vec<Value>>> {
    let (wss, rows) = db(&st, move |s| Ok((s.list_workspaces(scope.0)?, s.list_schedules(None)?))).await?;
    Ok(Json(
        rows.into_iter()
            .filter_map(|mut v| {
                let w = wss.iter().find(|w| Some(w.id.as_str()) == v["workspace_id"].as_str())?;
                v["name"] = json!(w.name);
                Some(v)
            })
            .collect(),
    ))
}

async fn delete_schedule(
    State(st): Shared,
    scope: Scoped,
    Path((r, sid)): Path<(String, i64)>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let id = w.id.clone();
    let gone = db(&st, move |s| s.delete_schedule(&id, sid)).await?;
    if !gone {
        return Err(ApiError::new(axum::http::StatusCode::NOT_FOUND, "no such schedule"));
    }
    Ok(Json(json!({"deleted": sid})))
}

async fn run_now(
    State(st): Shared,
    scope: Scoped,
    Path((r, sid)): Path<(String, i64)>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    let id = w.id.clone();
    let row = db(&st, move |s| s.get_schedule(&id, sid))
        .await?
        .ok_or_else(|| ApiError::new(axum::http::StatusCode::NOT_FOUND, "no such schedule"))?;
    let (status, output) = run_once(&st, &w, &row).await;
    let (id, st2, out2) = (sid, status.clone(), output.clone());
    db(&st, move |s| s.finish_schedule(id, unix_now(), &st2, &out2)).await?;
    Ok(Json(json!({"id": sid, "status": status, "output": output})))
}

/// Run a shell line in the guest as `user`: (exit code, the last of its output).
pub(crate) async fn guest_exec(st: &Arc<AppState>, id: &str, user: &str, command: &str) -> Result<(i32, String), String> {
    guest_exec_keep(st, id, user, command, OUTPUT_KEEP).await
}

/// Like `guest_exec`, keeping the last `keep` bytes of output.
pub(crate) async fn guest_exec_keep(
    st: &Arc<AppState>,
    id: &str,
    user: &str,
    command: &str,
    keep: usize,
) -> Result<(i32, String), String> {
    let mut s = st.driver.agent(id).await.map_err(|e| e.to_string())?;
    let ex = Exec {
        argv: vec!["sh".into(), "-lc".into(), command.into()],
        user: Some(user.into()),
        ..Default::default()
    };
    let mut out = Vec::from(Frame::json(Kind::Exec, &ex).encode());
    out.extend(Frame::new(Kind::Eof, Vec::new()).encode());
    s.write_all(&out).await.map_err(|e| e.to_string())?;
    let (mut buf, mut text, mut chunk) = (Vec::new(), Vec::<u8>::new(), [0u8; 8192]);
    let work = async {
        loop {
            while let Some(f) = Frame::decode(&mut buf).map_err(|e| e.to_string())? {
                match f.kind {
                    Kind::Stdout | Kind::Stderr | Kind::Error => text.extend_from_slice(&f.payload),
                    Kind::Exit => return Ok(f.parse::<msks_agent_proto::Exit>().map(|e| e.code).unwrap_or(-1)),
                    _ => {}
                }
            }
            let n = s.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("the guest agent closed the connection".to_string());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    };
    let code = tokio::time::timeout(RUN_LIMIT, work)
        .await
        .map_err(|_| "timed out after 1h".to_string())??;
    let tail = &text[text.len().saturating_sub(keep)..];
    Ok((code, String::from_utf8_lossy(tail).into_owned()))
}

async fn run_once(st: &Arc<AppState>, w: &Workspace, row: &Value) -> (String, String) {
    if w.status != "running" {
        return ("skipped: workspace not running".into(), String::new());
    }
    let (user, cmd) = (row["user"].as_str().unwrap_or("root"), row["command"].as_str().unwrap_or(""));
    match guest_exec(st, &w.id, user, cmd).await {
        Ok((0, out)) => ("ok".into(), out),
        Ok((n, out)) => (format!("exit {n}"), out),
        Err(e) => (format!("failed: {e}"), String::new()),
    }
}

pub fn spawn(st: &Arc<AppState>) {
    let st = st.clone();
    let tick = std::env::var("MSKSD_LIFECYCLE_TICK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 50)
        .unwrap_or(15_000);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(tick)).await;
            tick_once(&st).await;
        }
    });
}

async fn tick_once(st: &Arc<AppState>) {
    let now = unix_now();
    for (id, action) in db(st, move |s| s.due_ttls(now)).await.unwrap_or_default() {
        let id2 = id.clone();
        let w = db(st, move |s| s.resolve(&id2, Viewer::Daemon)).await.ok().flatten();
        let done = match (&w, action.as_str()) {
            (None, _) => Ok(true),
            (Some(w), "rm") => crate::api::remove_workspace(st, w).await.map(|_| true),
            (Some(w), _) if w.status == "running" => crate::api::stop_clean(st, w).await.map(|_| true),
            (Some(_), _) => Ok(true),
        }
        .unwrap_or_else(|e| {
            tracing::warn!("ttl of {id}: {} (retrying in 5 min)", e.detail());
            false
        });
        let id3 = id.clone();
        let _ = if done {
            db(st, move |s| s.clear_ttl(&id3)).await.map(|_| ())
        } else {
            db(st, move |s| s.set_ttl(&id3, now + 300, &action)).await
        };
        if done && w.is_some() {
            tracing::info!("ttl of {id} expired");
        }
    }
    for row in db(st, move |s| s.due_schedules(now)).await.unwrap_or_default() {
        let (sid, ws) = (row["id"].as_i64().unwrap_or(0), row["workspace_id"].as_str().unwrap_or("").to_string());
        let next = match (row["every_secs"].as_i64(), row["at"].as_str().and_then(|t| msks_core::sched::parse_hhmm(t).ok())) {
            (Some(e), _) => now + e,
            (None, Some((h, m))) => next_daily(now, h, m),
            _ => now + 86_400,
        };
        let _ = db(st, move |s| s.set_next_run(sid, next)).await;
        let st = st.clone();
        tokio::spawn(async move {
            let ws2 = ws.clone();
            let Some(w) = db(&st, move |s| s.resolve(&ws2, Viewer::Daemon)).await.ok().flatten() else {
                return;
            };
            let (status, output) = run_once(&st, &w, &row).await;
            tracing::info!("schedule {sid} of {ws}: {status}");
            let _ = db(&st, move |s| s.finish_schedule(sid, now, &status, &output)).await;
        });
    }
}
