//! The `/api/v1` REST surface (original: `msks.server.api`). Phase 2 serves
//! health, tokens and the workspace lifecycle.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use msks_core::MicrovmError;
use msks_core::egress::parse_allowlist;
use msks_core::settings::{ServerSettings, VmmSettings};
use msks_core::spec::VmSpec;
use msks_store::{NewWorkspace, Store, StoreError, Viewer, Workspace};
use msks_vmm::LocalCloudHypervisor;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

use crate::auth::{Caller, Scoped};

pub struct AppState {
    pub store: Store,
    pub driver: LocalCloudHypervisor,
    pub vmm: VmmSettings,
    pub server: ServerSettings,
    pub host_name: String,
    /// Serializes image imports and renames (the catalog swaps directories).
    pub catalog_lock: tokio::sync::Mutex<()>,
    pub hub: Arc<crate::events::EventHub>,
    pub consent: Arc<crate::consent::ConsentEngine>,
    pub proxies: crate::proxies::Proxies,
    pub host_tools: Arc<crate::host_tools::HostTools>,
    pub secrets: Arc<crate::secrets::SecretState>,
    pub interceptor: Arc<crate::interceptor::Interceptor>,
    /// Workspaces with a start or stop in flight in this process: the
    /// status watcher leaves their rows alone (`watcher.rs`).
    pub in_flight: std::sync::Mutex<std::collections::HashSet<String>>,
}

/// An error answered as `{"detail": ...}` like FastAPI's.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    detail: Value,
}

impl ApiError {
    pub(crate) fn detail(&self) -> String {
        self.detail.to_string()
    }
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: Value::String(detail.into()),
        }
    }
    pub fn internal(e: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
    pub fn validation(loc: &str, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!([{"type": "value_error", "loc": ["body", loc], "msg": msg.into()}]),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"detail": self.detail}))).into_response()
    }
}

impl From<MicrovmError> for ApiError {
    fn from(e: MicrovmError) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, e.to_string())
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Conflict => Self::new(StatusCode::CONFLICT, "workspace exists"),
            StoreError::Ambiguous(..) => Self::new(StatusCode::CONFLICT, e.to_string()),
            other => Self::internal(other),
        }
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;
pub(crate) type Shared = State<Arc<AppState>>;

/// Run a blocking store call off the async threads.
pub(crate) async fn db<T: Send + 'static>(
    st: &Arc<AppState>,
    f: impl FnOnce(Store) -> Result<T, StoreError> + Send + 'static,
) -> ApiResult<T> {
    let store = st.store.clone();
    tokio::task::spawn_blocking(move || f(store))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::from)
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/events", get(crate::events::events_ws))
        .route("/api/v1/proxies", get(crate::proxies::list_all))
        .route(
            "/api/v1/workspaces/{id}/proxies",
            get(crate::proxies::list_workspace).post(crate::proxies::create),
        )
        .route(
            "/api/v1/workspaces/{id}/proxies/{pid}",
            axum::routing::patch(crate::proxies::update).delete(crate::proxies::delete),
        )
        .route(
            "/api/v1/workspaces/{id}/console",
            get(crate::forward::console_ws),
        )
        .route(
            "/api/v1/workspaces/{id}/exec",
            get(crate::forward::exec_ws),
        )
        .route(
            "/api/v1/workspaces/{id}/forward/{port}",
            get(crate::forward::forward_ws),
        )
        .route(
            "/api/v1/policy",
            get(crate::policy::list)
                .post(crate::policy::add)
                .delete(crate::policy::reset),
        )
        .route(
            "/api/v1/host-tools",
            get(crate::host_tools::list).post(crate::host_tools::add),
        )
        .route("/api/v1/host-tools/log", get(crate::host_tools::log))
        .route("/api/v1/host-tools/{id}", delete(crate::host_tools::remove))
        .route("/api/v1/policy/{id}", delete(crate::policy::remove))
        .route("/api/v1/policy/check", post(crate::policy::check))
        .route("/api/v1/policy/log", get(crate::policy::log))
        .route("/api/v1/tokens", post(create_token).get(list_tokens))
        .route("/api/v1/tokens/{id}", delete(revoke_token))
        .route("/api/v1/create-defaults", get(create_defaults))
        .route(
            "/api/v1/workspaces",
            post(create_workspace).get(list_workspaces),
        )
        .route(
            "/api/v1/secrets",
            post(crate::secrets::mint).get(crate::secrets::list),
        )
        .route("/api/v1/secrets/audit", get(crate::secrets::audit))
        .route("/api/v1/secrets/pending", get(crate::secrets::pending))
        .route("/api/v1/secrets/unlock", post(crate::secrets::unlock))
        .route(
            "/api/v1/secrets/{id}",
            get(crate::secrets::get_one).delete(crate::secrets::revoke),
        )
        .route("/api/v1/secrets/{id}/renew", post(crate::secrets::renew))
        .route("/api/v1/probe", get(crate::secrets::probe))
        .route(
            "/api/v1/workspaces/{id}/secret-coverage",
            axum::routing::put(crate::secrets::set_coverage),
        )
        .route("/api/v1/workspaces/{id}/ssh-key", get(workspace_ssh_key))
        .route("/api/v1/workspaces/{id}/logs", get(workspace_logs))
        .route(
            "/api/v1/workspaces/{id}/egress",
            get(crate::egress_api::get_egress),
        )
        .route(
            "/api/v1/workspaces/{id}/egress/policy",
            axum::routing::put(crate::egress_api::set_policy),
        )
        .route(
            "/api/v1/workspaces/{id}/egress/requests",
            get(crate::egress_api::list_requests),
        )
        .route(
            "/api/v1/workspaces/{id}/egress/requests/{rid}",
            post(crate::egress_api::decide).delete(crate::egress_api::revoke),
        )
        .route(
            "/api/v1/workspaces/{id}",
            get(get_workspace)
                .delete(delete_workspace)
                .put(mutate_workspace)
                .patch(mutate_workspace),
        )
        .route("/api/v1/workspaces/{id}/mounts", post(set_mounts))
        .route("/api/v1/workspaces/{id}/start", post(start_workspace))
        .route("/api/v1/workspaces/{id}/stop", post(stop_workspace))
        .route("/api/v1/workspaces/{id}/suspend", post(suspend_workspace))
        .route("/api/v1/workspaces/{id}/clock-synced", get(clock_state).post(clock_synced))
        .route("/api/v1/workspaces/{id}/reset", post(reset_workspace))
        .route("/api/v1/workspaces/{id}/rename", post(rename_workspace))
        .route(
            "/api/v1/workspaces/{id}/home",
            get(crate::volumes::export_home).put(crate::volumes::import_home),
        )
        .route(
            "/api/v1/workspaces/{id}/root",
            get(crate::volumes::export_root).put(crate::volumes::import_root),
        )
        .route(
            "/api/v1/workspaces/{id}/resize",
            post(crate::resize::resize_workspace),
        )
        .route(
            "/api/v1/workspaces/{id}/clone",
            post(crate::clone::clone_workspace),
        )
        .merge(crate::images_api::routes())
        .merge(crate::stats::routes())
        .merge(crate::usage::routes())
        .merge(crate::lifecycle::routes())
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "machine": std::env::consts::ARCH,
        "server": "msksd-rs",
        "image": Value::Null,
    }))
}

// ---- tokens ----

#[derive(Deserialize)]
struct TokenCreate {
    #[serde(default = "api_name")]
    name: String,
}
fn api_name() -> String {
    "api".into()
}

async fn create_token(
    State(st): Shared,
    caller: Caller,
    Json(body): Json<TokenCreate>,
) -> ApiResult<Response> {
    caller.operator_only()?;
    let name = body.name.clone();
    let (id, token) = db(&st, move |s| s.create_token(&name, None)).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({"id": id, "name": body.name, "token": token})),
    )
        .into_response())
}

async fn list_tokens(State(st): Shared, caller: Caller) -> ApiResult<Json<Vec<Value>>> {
    caller.operator_only()?;
    Ok(Json(db(&st, |s| s.list_tokens()).await?))
}

async fn revoke_token(
    State(st): Shared,
    caller: Caller,
    Path(id): Path<i64>,
) -> ApiResult<Json<Value>> {
    caller.operator_only()?;
    if !db(&st, move |s| s.revoke_token(id)).await? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such token"));
    }
    Ok(Json(json!({"revoked": id})))
}

// ---- workspaces ----

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WorkspaceCreate {
    name: Option<String>,
    id: Option<String>,
    image: Option<String>,
    kernel: Option<String>,
    initrd: Option<String>,
    rootfs: Option<String>,
    cmdline: Option<String>,
    cpus: Option<i64>,
    mem_mib: Option<i64>,
    root_mib: Option<i64>,
    home_mib: Option<i64>,
    egress: Option<bool>,
    egress_mode: Option<String>,
    egress_allowlist: Option<Vec<String>>,
    secret_coverage: Option<String>,
    user_data: Option<String>,
    ssh_pubkey: Option<String>,
    user: Option<String>,
    mounts: Option<Value>,
}

pub(crate) const HOME_MIB_FLOOR: i64 = 2048;
const EGRESS_MODES: [&str; 3] = ["allow", "static", "interactive"];
const SECRET_COVERAGES: [&str; 2] = ["all", "scoped"];

pub(crate) fn check_range(
    loc: &str,
    v: Option<i64>,
    lo: i64,
    hi: i64,
    default: i64,
) -> ApiResult<i64> {
    let v = v.unwrap_or(default);
    if v < lo || v > hi {
        return Err(ApiError::validation(
            loc,
            format!("Input should be between {lo} and {hi}"),
        ));
    }
    Ok(v)
}

/// The workspace-id grammar: `^[a-z0-9][a-z0-9-]*$`, 1..=64.
pub fn valid_label(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn login_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// `algo base64 [comment]` -> `(algo, base64)` (original: `normalize_public_key`).
/// Shape only: label charset, base64 body, and the blob's embedded algorithm
/// name must agree with the label.
pub(crate) fn normalize_public_key(raw: &str) -> Result<(String, String), String> {
    let mut it = raw.split_whitespace();
    let (Some(algo), Some(body)) = (it.next(), it.next()) else {
        return Err("public key line needs an algorithm and a key body".into());
    };
    if !algo
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"@.-".contains(&c))
    {
        return Err(format!("public key algorithm {algo:?} is not a valid name"));
    }
    let blob =
        b64_decode_strict(body).ok_or_else(|| "public key body is not valid base64".to_string())?;
    if blob.len() < 4 {
        return Err("public key body is truncated".into());
    }
    let len = u32::from_be_bytes([blob[0], blob[1], blob[2], blob[3]]) as usize;
    if len + 4 > blob.len() {
        return Err("public key body is truncated".into());
    }
    if &blob[4..4 + len] != algo.as_bytes() {
        return Err("public key algorithm does not match its key body".into());
    }
    Ok((algo.to_string(), body.to_string()))
}

fn b64_decode_strict(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let bytes = s.as_bytes();
    let n = bytes.len();
    for (ci, ch) in bytes.chunks(4).enumerate() {
        let last = ci == n / 4 - 1;
        let mut v = [0u32; 4];
        let mut pad = 0;
        for (i, &c) in ch.iter().enumerate() {
            v[i] = match c {
                b'A'..=b'Z' => (c - b'A') as u32,
                b'a'..=b'z' => (c - b'a') as u32 + 26,
                b'0'..=b'9' => (c - b'0') as u32 + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' if last && i >= 2 => {
                    pad += 1;
                    0
                }
                _ => return None,
            };
            if pad > 0 && c != b'=' {
                return None;
            }
        }
        let x = v[0] << 18 | v[1] << 12 | v[2] << 6 | v[3];
        out.push((x >> 16) as u8);
        if pad < 2 {
            out.push((x >> 8) as u8);
        }
        if pad < 1 {
            out.push(x as u8);
        }
    }
    Some(out)
}

fn bad(detail: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, detail)
}

async fn create_defaults(State(st): Shared, _c: Caller) -> Json<Value> {
    Json(json!({"root_mib": st.vmm.root_mib, "home_mib": st.vmm.home_mib}))
}

async fn create_workspace(
    State(st): Shared,
    caller: Caller,
    Json(b): Json<WorkspaceCreate>,
) -> ApiResult<Response> {
    for (loc, v) in [("name", &b.name), ("id", &b.id)] {
        if let Some(v) = v
            && !valid_label(v)
        {
            return Err(ApiError::validation(
                loc,
                "String should match pattern '^[a-z0-9][a-z0-9-]*$'",
            ));
        }
    }
    if let Some(u) = &b.user
        && !login_name_ok(u)
    {
        return Err(ApiError::validation(
            "user",
            "String does not match the login-name pattern",
        ));
    }
    let cpus = check_range("cpus", b.cpus, 1, 64, 4)?;
    let mem_mib = check_range("mem_mib", b.mem_mib, 64, 1 << 15, 8192)?;
    let root_mib = check_range("root_mib", b.root_mib, 256, 65536, st.vmm.root_mib as i64)?;
    let home_mib = check_range(
        "home_mib",
        b.home_mib,
        HOME_MIB_FLOOR,
        65536,
        st.vmm.home_mib as i64,
    )?;
    let name = match (&b.name, &b.id) {
        (Some(n), Some(i)) if n != i => {
            return Err(bad(
                "name and id disagree; send one (id is the pre-#246 spelling of name)",
            ));
        }
        (Some(n), _) => Some(n.clone()),
        (None, i) => i.clone(),
    };
    if let Some(n) = &name {
        let (n, c) = (n.clone(), caller.0);
        if db(&st, move |s| s.create_ref_blocked(&n, c)).await? {
            return Err(ApiError::new(StatusCode::CONFLICT, "workspace exists"));
        }
    }
    let state_dir = st.vmm.state_dir.clone();
    let floor = st.vmm.storage_floor_mib;
    if let Some(msg) =
        msks_images::storage::floor_refusal(&state_dir, floor, "creating workspaces", 0)
    {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, msg));
    }
    let record = {
        let (image, sd) = (b.image.clone(), state_dir.clone());
        tokio::task::spawn_blocking(move || match image {
            Some(r) => match msks_images::resolve(&r, &sd) {
                Ok(Some(rec)) => Ok(Some(rec)),
                Ok(None) => Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    format!("{} {r}", msks_images::NO_SUCH_IMAGE),
                )),
                Err(e) => Err(bad(e.to_string())),
            },
            None => Ok(msks_images::default_image(&sd)),
        })
        .await
        .map_err(ApiError::internal)??
    };
    let (kernel, rootfs) = match (&b.kernel, &b.rootfs, &record) {
        (Some(k), Some(r), _) => (k.clone(), r.clone()),
        (_, _, Some(rec)) => (
            rec.kernel.display().to_string(),
            rec.rootfs.display().to_string(),
        ),
        _ => return Err(bad("kernel/rootfs (or image, or a default image) required")),
    };
    // After the resolution, as the original does: a lone kernel with nothing
    // to resolve from is "required", not "come together".
    if (b.kernel.is_none()) != (b.rootfs.is_none()) {
        return Err(bad("kernel and rootfs come together"));
    }
    let initrd = match (&b.initrd, &b.kernel, &record) {
        (None, None, Some(rec)) => Some(rec.initrd.display().to_string()),
        (i, _, _) => i.clone(),
    };
    let cmdline = match (&b.cmdline, &record) {
        (Some(c), _) => Some(c.clone()),
        (None, Some(rec)) => Some(rec.cmdline.clone()),
        _ => None,
    };
    let image_hash = match (&b.rootfs, &record) {
        (None, Some(rec)) => Some(rec.hash.clone()),
        _ => None,
    };
    // Neither mode nor list asked for: closed, with the balanced preset allowed
    // (`MSKSD_EGRESS_DEFAULT=open` gives the original's open default).
    let closed_by_default = b.egress_mode.is_none()
        && b.egress_allowlist.is_none()
        && st.server.egress_default != "open";
    let mode = match (&b.egress_mode, closed_by_default) {
        (Some(m), _) => m.clone(),
        (None, true) => "static".into(),
        (None, false) => "allow".into(),
    };
    if !EGRESS_MODES.contains(&mode.as_str()) {
        return Err(bad(format!(
            "egress_mode must be one of {EGRESS_MODES:?}, got {mode:?}"
        )));
    }
    let balanced: Vec<String>;
    let requested: &[String] = if closed_by_default {
        balanced = msks_core::egress::preset_hosts("balanced")
            .unwrap_or_default()
            .into_iter()
            .map(String::from)
            .collect();
        &balanced
    } else {
        b.egress_allowlist.as_deref().unwrap_or(&[])
    };
    let allowlist = parse_allowlist(requested).map_err(bad)?;
    let coverage = b.secret_coverage.clone().unwrap_or_else(|| "all".into());
    if !SECRET_COVERAGES.contains(&coverage.as_str()) {
        return Err(bad(format!(
            "secret_coverage must be one of {SECRET_COVERAGES:?}, got {coverage:?}"
        )));
    }
    if let Some(ud) = &b.user_data {
        if ud.chars().count() > 65536 {
            return Err(ApiError::validation(
                "user_data",
                "String should have at most 65536 characters",
            ));
        }
        if ud.trim().is_empty() {
            return Err(bad("user_data is empty"));
        }
    }
    let id = {
        let s = st.store.clone();
        tokio::task::spawn_blocking(move || s.mint_workspace_id())
            .await
            .map_err(ApiError::internal)?
            .map_err(ApiError::from)?
    };
    let ssh_pubkey = match &b.ssh_pubkey {
        Some(raw) => {
            let (algo, body) = normalize_public_key(raw).map_err(bad)?;
            Some(format!(
                "{algo} {body} msks-client:{}",
                name.as_deref().unwrap_or(&id)
            ))
        }
        None => None,
    };
    let checked = match &b.mounts {
        Some(raw) => checked_mounts(&st, raw, caller.0)?,
        None => vec![],
    };
    let mut spec = VmSpec::new(&id, PathBuf::from(&kernel), PathBuf::from(&rootfs));
    spec.mounts = checked.clone();
    spec.cpus = cpus as u32;
    spec.mem_mib = mem_mib as u64;
    spec.root_mib = root_mib as u64;
    spec.home_mib = home_mib as u64;
    if let Some(c) = &cmdline {
        spec.cmdline = c.clone();
    }
    spec.initrd = initrd.as_ref().map(PathBuf::from);
    spec.name = name.clone();
    spec.user_data = b.user_data.clone();
    spec.ssh_pubkey = ssh_pubkey.clone();
    spec.login_user = b.user.clone();
    spec.timezone = host_timezone();
    if let Err(e) = st.driver.prepare(&spec).await {
        return Err(e.into());
    }
    let row = NewWorkspace {
        id: id.clone(),
        owner_uid: caller.0,
        name: name.clone(),
        kernel,
        initrd: initrd.clone(),
        rootfs,
        cmdline: spec.cmdline.clone(),
        cpus: cpus as u32,
        mem_mib: mem_mib as u64,
        image_hash,
        host: Some(st.host_name.clone()),
        root_mib: root_mib as u64,
        home_mib: home_mib as u64,
        egress: b.egress.unwrap_or(true),
        egress_mode: mode,
        secret_coverage: coverage,
        egress_allowlist: allowlist,
        user_data: b.user_data.clone(),
        ssh_pubkey,
        login_user: b.user.clone(),
        timezone: host_timezone(),
        mounts: (!checked.is_empty()).then(|| mounts_value(&checked)),
    };
    let created = db(&st, move |s| s.create_workspace(&row)).await;
    match created {
        Ok(w) => {
            st.hub.publish(
                "workspace.created",
                json!({"id": w.id, "name": w.name}),
                Some(w.owner_uid),
            );
            Ok((StatusCode::CREATED, Json(ws_json(&st, &w))).into_response())
        }
        Err(e) => {
            // The row never landed: do not leave its artifacts behind.
            let _ = st.driver.cleanup(&id).await;
            Err(e)
        }
    }
}

pub(crate) fn ws_json(st: &AppState, w: &Workspace) -> Value {
    let mut v = serde_json::to_value(w).unwrap_or(Value::Null);
    v["mount_issues"] = Value::Array(mount_plan(st, w).issues.iter().map(|i| i.row()).collect());
    // msks-rs extension: present only while there is something to warn about.
    if st.driver.balloon_status(&w.id) == Some(msks_vmm::balloon::BalloonStatus::NoDriver) {
        v["warnings"] = serde_json::json!([msks_vmm::balloon::NO_DRIVER_WARNING]);
    }
    v
}

/// The row's mounts split into attachable and skipped, derived afresh
/// against the live gates (a malformed stored value reads as no mounts).
pub(crate) fn mount_plan(st: &AppState, w: &Workspace) -> msks_core::mounts::MountPlan {
    let mounts = msks_core::mounts::parse_mounts(&w.mounts).unwrap_or_default();
    let resolve = msks_vmm::fsproc::owner_resolver(&st.vmm, w.owner_uid);
    msks_core::mounts::plan_mounts_with(
        &st.vmm.mount_host_roots,
        &mounts,
        w.owner_uid,
        msks_store::daemon_uid(),
        w.owner_uid != msks_store::daemon_uid()
            && msks_vmm::fsproc::resolve_helper(&st.vmm.virtiofsd_as).is_some(),
        &resolve,
        &[st.vmm.state_dir.to_string_lossy().into_owned()],
    )
}

/// A set request's mounts: parsed, row-validated, and through the host
/// gates, so nothing lands on the row to fail at boot.
fn checked_mounts(st: &AppState, raw: &Value, owner: u32) -> ApiResult<Vec<msks_core::mounts::MountSpec>> {
    use msks_core::mounts as m;
    // The wire's absent fields arrive as null; the parser takes absent keys.
    let cleaned = match raw {
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|e| match e {
                    Value::Object(o) => Value::Object(
                        o.iter()
                            .filter(|(_, v)| !v.is_null())
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    ),
                    other => other.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    };
    if cleaned.as_array().is_some_and(|a| a.len() > 64) {
        return Err(ApiError::validation(
            "mounts",
            "List should have at most 64 items after validation, not more",
        ));
    }
    let mounts = m::parse_mounts(&cleaned).map_err(bad)?;
    m::validate_mounts(&mounts).map_err(bad)?;
    let resolve = msks_vmm::fsproc::owner_resolver(&st.vmm, owner);
    for mount in &mounts {
        m::check_host_share_denying(
            &st.vmm.mount_host_roots,
            &[st.vmm.state_dir.to_string_lossy().into_owned()],
            &mount.host,
            &resolve,
        )
        .map_err(bad)?;
    }
    Ok(mounts)
}

fn mounts_value(mounts: &[msks_core::mounts::MountSpec]) -> Value {
    serde_json::to_value(mounts).unwrap_or(Value::Null)
}

#[derive(Deserialize)]
struct MountsSetBody {
    mounts: Value,
}

async fn set_mounts(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
    Json(b): Json<MountsSetBody>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let mounts = checked_mounts(&st, &b.mounts, w.owner_uid)?;
    let (id, v) = (w.id.clone(), mounts_value(&mounts));
    db(&st, move |s| s.set_mounts(&id, &v)).await?;
    let fresh = workspace_or_404(&st, w.id.clone(), scope.0).await?;
    st.hub
        .publish("workspace.mounts", json!({"id": w.id}), Some(w.owner_uid));
    Ok(Json(ws_json(&st, &fresh)))
}

async fn list_workspaces(State(st): Shared, scope: Scoped) -> ApiResult<Json<Vec<Value>>> {
    let rows = db(&st, move |s| s.list_workspaces(scope.0)).await?;
    let sd = st.vmm.state_dir.clone();
    let images = tokio::task::spawn_blocking(move || msks_images::list_images(&sd))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(
        rows.iter()
            .map(|w| {
                let mut v = ws_json(&st, w);
                v["image_ref"] = w
                    .image_hash
                    .as_ref()
                    .and_then(|h| images.iter().find(|i| &i.hash == h))
                    .map(|i| Value::String(i.reference()))
                    .unwrap_or(Value::Null);
                v
            })
            .collect(),
    ))
}

pub(crate) async fn workspace_or_404(
    st: &Arc<AppState>,
    reference: String,
    viewer: Viewer,
) -> ApiResult<Workspace> {
    db(st, move |s| s.resolve(&reference, viewer))
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such workspace"))
}

async fn get_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(ws_json(
        &st,
        &workspace_or_404(&st, id, scope.0).await?,
    )))
}

/// The workspace's ssh identity row: public half only (original: `workspace_ssh_key`).
/// msks-rs extension: what the guest printed on its serial console (the last
/// 256 KiB, kept by the console pump), also after it stopped or crashed.
/// `?tail=N` keeps the last N lines.
async fn workspace_logs(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, id, scope.0).await?;
    let path = msks_vmm::paths::console_log(&st.vmm.state_dir, &w.id);
    let bytes = tokio::fs::read(&path).await.unwrap_or_default();
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(n) = q.get("tail").and_then(|t| t.parse::<usize>().ok()) {
        let lines: Vec<&str> = text.lines().collect();
        text = lines[lines.len().saturating_sub(n)..].join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
    }
    Ok(Json(json!({"id": w.id, "log": text})))
}

async fn workspace_ssh_key(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, id, scope.0).await?;
    let Some(key) = w.ssh_pubkey.clone() else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("workspace {} has no ssh identity", w.id),
        ));
    };
    Ok(Json(json!({
        "id": w.id, "name": w.name, "public_key": key,
        "created_at": w.created_at, "user": w.login_user,
        "disk_epoch": 0, "seed_epoch": w.seed_epoch,
    })))
}

/// `{"stale": true}` from a resume until a client sets the guest clock
/// (kept out of `/ssh-key`, whose shape is the original's).
async fn clock_state(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, id, scope.0).await?;
    let stale = msks_vmm::snapshot::clock_flag(&st.vmm.state_dir, &w.id).exists();
    Ok(Json(json!({"id": w.id, "stale": stale})))
}

/// A client set the guest clock after a resume.
async fn clock_synced(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, id, scope.0).await?;
    let _ = std::fs::remove_file(msks_vmm::snapshot::clock_flag(&st.vmm.state_dir, &w.id));
    Ok(Json(json!({"id": w.id, "clock_stale": false})))
}

async fn mutate_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, id, scope.0).await?;
    Err(ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        format!(
            "workspaces cannot be modified after create (user_data is create-time; the name \
             moves through POST /api/v1/workspaces/{id}/rename and sizes and topology through \
             POST /api/v1/workspaces/{id}/resize); delete the workspace and recreate it to \
             change anything else",
            id = w.id
        ),
    ))
}

#[derive(Deserialize)]
struct RenameBody {
    name: String,
}

async fn rename_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(id): Path<String>,
    Json(b): Json<RenameBody>,
) -> ApiResult<Json<Value>> {
    if !valid_label(&b.name) {
        return Err(ApiError::validation(
            "name",
            "String should match pattern '^[a-z0-9][a-z0-9-]*$'",
        ));
    }
    let w = workspace_or_404(&st, id, scope.0).await?;
    if w.name.as_deref() != Some(b.name.as_str()) {
        let _g = st.catalog_lock.lock().await;
        let (name, wid, owner) = (b.name.clone(), w.id.clone(), w.owner_uid);
        let taken = db(&st, move |s| s.create_ref_blocked(&name, owner)).await?;
        if taken {
            return Err(ApiError::new(StatusCode::CONFLICT, "workspace exists"));
        }
        let name = b.name.clone();
        let moved = db(&st, move |s| s.rename_workspace(&wid, &name)).await?;
        if !moved {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "no such workspace"));
        }
    }
    let fresh = workspace_or_404(&st, w.id.clone(), scope.0).await?;
    st.hub.publish(
        "workspace.renamed",
        json!({"id": w.id, "name": b.name}),
        Some(w.owner_uid),
    );
    Ok(Json(ws_json(&st, &fresh)))
}

pub(crate) fn host_mismatch(st: &AppState, w: &Workspace) -> ApiResult<()> {
    match &w.host {
        Some(h) if *h != st.host_name => Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "workspace {} belongs to host {h}, not {}",
                w.id, st.host_name
            ),
        )),
        _ => Ok(()),
    }
}

fn spec_for(st: &AppState, w: &Workspace) -> VmSpec {
    let mut spec = VmSpec::new(&w.id, PathBuf::from(&w.kernel), PathBuf::from(&w.rootfs));
    spec.cmdline = w.cmdline.clone();
    spec.cpus = w.cpus;
    spec.mem_mib = w.mem_mib;
    spec.root_mib = w.root_mib;
    spec.home_mib = w.home_mib;
    spec.initrd = w.initrd.as_ref().map(PathBuf::from);
    spec.egress = w.egress;
    spec.name = w.name.clone();
    spec.user_data = w.user_data.clone();
    spec.ssh_pubkey = w.ssh_pubkey.clone();
    spec.login_user = w.login_user.clone();
    spec.timezone = w.timezone.clone();
    spec.mounts = mount_plan(st, w).attach;
    spec.seed_epoch = w.seed_epoch;
    spec.owner_uid = Some(w.owner_uid);
    spec
}

async fn announce(st: &Arc<AppState>, w: &Workspace, status: &str) -> ApiResult<()> {
    {
        let mut busy = st.in_flight.lock().unwrap();
        if matches!(status, "starting" | "stopping") {
            busy.insert(w.id.clone());
        } else {
            busy.remove(&w.id);
        }
    }
    let (id, s2) = (w.id.clone(), status.to_string());
    db(st, move |s| s.set_status(&id, &s2)).await?;
    st.hub.publish(
        "workspace.status",
        json!({"id": w.id, "status": status}),
        Some(w.owner_uid),
    );
    Ok(())
}

#[derive(Deserialize, Default)]
struct StartQuery {
    /// `?cold=1`: ignore and drop any snapshot, boot from scratch.
    #[serde(default)]
    cold: Option<String>,
}

async fn start_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
    axum::extract::Query(q): axum::extract::Query<StartQuery>,
) -> ApiResult<Json<Value>> {
    let cold = matches!(q.cold.as_deref(), Some("1" | "true" | "yes"));
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    announce(&st, &w, "starting").await?;
    let plan = mount_plan(&st, &w);
    for issue in &plan.issues {
        tracing::warn!(
            "workspace {}: {}: {} -> {}: {}",
            w.id,
            issue.event(),
            issue.mount.host,
            issue.mount.guest,
            issue.detail
        );
    }
    let spec = spec_for(&st, &w);
    // The bump goes ahead of the bake: a bump the bake never reaches
    // over-counts harmlessly; a bake the row never recorded does not.
    if msks_vmm::seed::seed_bake_pending(&spec, &st.vmm) {
        let id = w.id.clone();
        db(&st, move |s| s.bump_seed_epoch(&id)).await?;
    }
    let resumed = match st.driver.launch_opts(&spec, cold).await {
        Ok(r) => r,
        Err(e) => {
            announce(&st, &w, &w.status).await?;
            return Err(e.into());
        }
    };
    let (id, attached) = (w.id.clone(), mounts_value(&spec.mounts));
    db(&st, move |s| s.set_attached_mounts(&id, &attached)).await?;
    let (id, cpus, mem, root) = (w.id.clone(), w.cpus, w.mem_mib, w.root_mib);
    db(&st, move |s| s.set_booted_sizes(&id, cpus, mem, root)).await?;
    announce(&st, &w, "running").await?;
    crate::proxies::start_workspace(&st, &w.id).await;
    Ok(Json(
        json!({"id": w.id, "status": "running", "resumed": resumed}),
    ))
}

/// Pause the VM, snapshot memory and device state, stop the VMM. The row
/// reads `stopped`; the next start resumes while nothing changed.
async fn suspend_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    if w.status != "running" {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("workspace {} is {}, not running", w.id, w.status),
        ));
    }
    suspend_workspace_inner(&st, &w).await.map(Json)
}

async fn suspend_workspace_inner(st: &Arc<AppState>, w: &Workspace) -> ApiResult<Value> {
    let spec = spec_for(st, w);
    announce(st, w, "stopping").await?;
    let bytes = match st.driver.suspend(&spec).await {
        Ok(b) => b,
        Err(e) => {
            announce(st, w, &w.status).await?;
            return Err(e.into());
        }
    };
    crate::proxies::stop_workspace(st, w).await;
    st.consent.on_workspace_stop(&w.id);
    announce(st, w, "stopped").await?;
    Ok(json!({
        "id": w.id,
        "status": "stopped",
        "suspended": true,
        "snapshot_mib": bytes.div_ceil(1024 * 1024),
    }))
}

#[derive(Deserialize, Default)]
struct StopQuery {
    /// `?suspend=1` (or `MSKSD_SUSPEND_ON_STOP`): snapshot instead of a
    /// clean shutdown when possible.
    #[serde(default)]
    suspend: Option<String>,
}

async fn stop_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
    axum::extract::Query(q): axum::extract::Query<StopQuery>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    let asked = matches!(q.suspend.as_deref(), Some("1" | "true" | "yes"));
    if (asked || st.vmm.suspend_on_stop) && w.status == "running" {
        let can = mount_plan(&st, &w).attach.is_empty();
        if can {
            match suspend_workspace_inner(&st, &w).await {
                Ok(v) => return Ok(Json(v)),
                // Asked for explicitly: say why. By policy: fall back to a clean stop.
                Err(e) if asked => return Err(e),
                Err(e) => tracing::warn!("suspend-on-stop of {} failed ({}); stopping", w.id, e.detail),
            }
        } else if asked {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "a workspace with host mounts cannot be suspended; stop it instead",
            ));
        }
    }
    stop_clean(&st, &w).await?;
    Ok(Json(json!({"id": w.id, "status": "stopped"})))
}

/// A clean shutdown (also what a TTL expiry does).
pub(crate) async fn stop_clean(st: &Arc<AppState>, w: &Workspace) -> ApiResult<()> {
    announce(st, w, "stopping").await?;
    if let Err(e) = st.driver.shutdown(&w.id, None).await {
        announce(st, w, &w.status).await?;
        return Err(e.into());
    }
    crate::proxies::stop_workspace(st, w).await;
    st.consent.on_workspace_stop(&w.id);
    announce(st, w, "stopped").await?;
    Ok(())
}

async fn reset_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    if st.driver.shutdown(&w.id, None).await.is_err() {
        st.driver.kill(&w.id).await?;
    }
    crate::proxies::stop_workspace(&st, &w).await;
    st.consent.on_workspace_stop(&w.id);
    st.driver.reset(&w.id).await?;
    announce(&st, &w, "created").await?;
    Ok(Json(json!({"id": w.id, "status": "created"})))
}

async fn delete_workspace(
    State(st): Shared,
    scope: Scoped,
    Path(r): Path<String>,
) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &w)?;
    remove_workspace(&st, &w).await?;
    Ok(Json(json!({"deleted": w.id})))
}

/// Shut down (or kill), clean up and drop a workspace's row (also a TTL expiry's `rm`).
pub(crate) async fn remove_workspace(st: &Arc<AppState>, w: &Workspace) -> ApiResult<()> {
    if st.driver.shutdown(&w.id, None).await.is_err() {
        st.driver.kill(&w.id).await?;
    }
    crate::proxies::stop_workspace(st, w).await;
    st.consent.on_workspace_stop(&w.id);
    st.driver.cleanup(&w.id).await?;
    let id = w.id.clone();
    db(st, move |s| s.delete_workspace(&id)).await?;
    st.hub.publish(
        "workspace.removed",
        json!({"id": w.id, "name": w.name}),
        Some(w.owner_uid),
    );
    Ok(())
}

/// The host's timezone as a zone name, `None` for UTC or unreadable
/// (original: `boot.host_timezone`).
fn host_timezone() -> Option<String> {
    const UTC: [&str; 15] = [
        "UTC",
        "UCT",
        "Etc/UTC",
        "Etc/UCT",
        "Universal",
        "Zulu",
        "Etc/Universal",
        "Etc/Zulu",
        "GMT",
        "GMT0",
        "Greenwich",
        "Etc/GMT",
        "Etc/GMT+0",
        "Etc/GMT-0",
        "Etc/GMT0",
    ];
    fn ok(c: &str) -> Option<String> {
        let valid = !c.is_empty()
            && c.split('/').all(|seg| {
                !seg.is_empty()
                    && seg
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "_+-".contains(ch))
            });
        (valid && !UTC.contains(&c)).then(|| c.to_string())
    }
    if let Ok(real) = std::fs::canonicalize("/etc/localtime") {
        for root in ["/usr/share/zoneinfo", "/etc/zoneinfo"] {
            let base = std::fs::canonicalize(root).unwrap_or_else(|_| PathBuf::from(root));
            if let Ok(rel) = real.strip_prefix(&base) {
                return ok(&rel.to_string_lossy());
            }
        }
    }
    let t = std::fs::read_to_string("/etc/timezone").ok()?;
    ok(t.lines().next()?.trim())
}
