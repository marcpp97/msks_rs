//! Image catalog and storage routes (original: `server/api/images.py`).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use msks_images::{ImageError, ImageRecord, NO_SUCH_IMAGE};
use msks_store::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::api::{ApiError, AppState};
use crate::auth::Caller;

type Shared = State<Arc<AppState>>;
type ApiResult<T> = Result<T, ApiError>;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/storage", get(get_storage))
        .route("/api/v1/images", get(list_images).post(import_image))
        .route("/api/v1/images/upload", post(upload_image))
        .route("/api/v1/images/catalog", get(list_catalog))
        .route("/api/v1/images/pull", post(pull_image))
        .route("/api/v1/images/save", post(save_template))
        .route(
            "/api/v1/images/default",
            post(set_default).delete(unset_default),
        )
        .route("/api/v1/images/{digest}/agent", get(image_agent))
        .route(
            "/api/v1/images/{digest}",
            patch(rename_image).delete(delete_image),
        )
}

/// Where an image can carry `msks-guestd`: a binary, or the unit that starts it.
const AGENT_PATHS: [&str; 4] = [
    "/usr/sbin/msks-guestd",
    "/usr/bin/msks-guestd",
    "/etc/systemd/system/msks-guestd.service",
    "/usr/lib/systemd/system/msks-guestd.service",
];

/// `Some(true/false)` from `debugfs` (e2fsprogs) on the raw rootfs; `None` when it cannot tell.
fn rootfs_has_agent(rootfs: &std::path::Path) -> Option<bool> {
    let mut known = false;
    for p in AGENT_PATHS {
        let out = std::process::Command::new("debugfs")
            .args(["-R", &format!("stat {p}"), &rootfs.display().to_string()])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        if text.contains("Inode:") {
            return Some(true);
        }
        if text.contains("File not found") {
            known = true;
        }
    }
    known.then_some(false)
}

/// `GET /images/{hash}/agent`: does the image carry the guest agent? (`null`: cannot tell.)
async fn image_agent(
    State(st): Shared,
    _c: Caller,
    Path(digest): Path<String>,
) -> ApiResult<Json<Value>> {
    let sd = st.vmm.state_dir.clone();
    let rec = tokio::task::spawn_blocking(move || {
        let all = msks_images::list_images(&sd);
        if let Some(i) = all.iter().find(|i| i.hash == digest) {
            return Some(i.clone());
        }
        let mut m = all.into_iter().filter(|i| digest.len() >= 6 && i.hash.starts_with(&digest));
        match (m.next(), m.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    })
    .await
    .map_err(blocking_err)?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, NO_SUCH_IMAGE))?;
    let root = rec.rootfs.clone();
    let agent = tokio::task::spawn_blocking(move || rootfs_has_agent(&root))
        .await
        .map_err(blocking_err)?;
    Ok(Json(json!({"hash": rec.hash, "agent": agent})))
}

fn blocking_err(e: tokio::task::JoinError) -> ApiError {
    ApiError::internal(e)
}

fn short(r: &ImageRecord) -> Value {
    json!({"hash": r.hash, "name": r.name, "version": r.version, "ref": r.reference()})
}

fn image_err(e: ImageError) -> ApiError {
    match e {
        ImageError::Collision(m) => ApiError::new(StatusCode::CONFLICT, m),
        ImageError::Invalid(m) => ApiError::new(StatusCode::BAD_REQUEST, m),
    }
}

async fn get_storage(State(st): Shared, caller: Caller) -> ApiResult<Json<Value>> {
    let rows: Vec<Workspace> = {
        let s = st.store.clone();
        tokio::task::spawn_blocking(move || s.list_workspaces(caller.viewer()))
            .await
            .map_err(blocking_err)?
            .map_err(ApiError::internal)?
    };
    let sd = st.vmm.state_dir.clone();
    let (warn, floor) = (st.vmm.storage_warn_pct, st.vmm.storage_floor_mib);
    let report = tokio::task::spawn_blocking(move || {
        let images = msks_images::list_images(&sd);
        let ws: Vec<_> = rows
            .iter()
            .map(|w| msks_images::storage::WsRow {
                id: w.id.clone(),
                name: w.name.clone().unwrap_or_default(),
                root_mib: w.root_mib as i64,
                home_mib: w.home_mib as i64,
            })
            .collect();
        msks_images::storage::storage_report(&sd, warn, floor, &ws, &images)
    })
    .await
    .map_err(blocking_err)?;
    Ok(Json(report))
}

async fn list_images(State(st): Shared, _c: Caller) -> ApiResult<Json<Vec<Value>>> {
    let sd = st.vmm.state_dir.clone();
    let out = tokio::task::spawn_blocking(move || {
        let default = msks_images::default_image(&sd).map(|d| d.hash);
        msks_images::list_images(&sd)
            .into_iter()
            .map(|i| {
                json!({
                    "hash": i.hash, "name": i.name, "version": i.version,
                    "origin_name": i.origin_name, "origin_version": i.origin_version,
                    "cmdline": i.cmdline, "kernel_version": i.kernel_version,
                    "kernel_format": i.kernel_format, "provisioner": i.provisioner,
                    "arch": i.arch, "description": i.description,
                    "default": default.as_deref() == Some(i.hash.as_str()),
                    "imported": msks_images::iso_imported(&i),
                })
            })
            .collect()
    })
    .await
    .map_err(blocking_err)?;
    Ok(Json(out))
}

#[derive(Deserialize)]
struct ImageImport {
    source: String,
    name: Option<String>,
    version: Option<String>,
    /// With a URL source: the archive's expected sha256 (hex).
    sha256: Option<String>,
}

/// Cap for one downloaded archive.
const MAX_DOWNLOAD: u64 = 64 << 30;

async fn import_image(
    State(st): Shared,
    _c: Caller,
    Json(b): Json<ImageImport>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let url = b.source.starts_with("http://") || b.source.starts_with("https://");
    let mut downloaded: Option<std::path::PathBuf> = None;
    if url {
        if let Some(msg) = msks_images::storage::floor_refusal(
            &st.vmm.state_dir,
            st.vmm.storage_floor_mib,
            "downloading an image",
            0,
        ) {
            return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, msg));
        }
        let dir = msks_images::images_dir(&st.vmm.state_dir).join("incoming");
        downloaded = Some(
            crate::fetch::download(&b.source, &dir, MAX_DOWNLOAD, b.sha256.as_deref())
                .await
                .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, e))?,
        );
    }
    let path = downloaded
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(&b.source));
    let res = import_path(&st, path, b.name, b.version).await;
    if let Some(p) = downloaded {
        let _ = std::fs::remove_file(p);
    }
    res
}

#[derive(Deserialize, Default)]
struct CatalogQuery {
    catalog: Option<String>,
}

fn catalog_url(over: Option<String>) -> String {
    over.filter(|s| !s.is_empty())
        .or_else(|| std::env::var("MSKSD_IMAGE_CATALOG").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| crate::catalog::DEFAULT_CATALOG.to_string())
}

/// Download and parse the catalog. A 404 means nothing is published there.
async fn fetch_catalog(
    st: &AppState,
    url: &str,
) -> ApiResult<Vec<crate::catalog::Entry>> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("image catalog {url:?} must be an http(s) URL"),
        ));
    }
    let dir = msks_images::images_dir(&st.vmm.state_dir).join("incoming");
    let file = crate::fetch::download(url, &dir, 4 << 20, None)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                format!(
                    "cannot fetch the image catalog {url}: {e}. Nothing may be published there yet: \
                     build an image with scripts/build-image.sh and `msks image import` it"
                ),
            )
        })?;
    let text = std::fs::read_to_string(&file);
    let _ = std::fs::remove_file(&file);
    let text = text.map_err(ApiError::internal)?;
    crate::catalog::parse(&text).map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, e))
}

/// `GET /api/v1/images/catalog[?catalog=URL]`: what `pull` can fetch.
async fn list_catalog(
    State(st): Shared,
    _c: Caller,
    axum::extract::Query(q): axum::extract::Query<CatalogQuery>,
) -> ApiResult<Json<Value>> {
    let url = catalog_url(q.catalog);
    let entries = fetch_catalog(&st, &url).await?;
    Ok(Json(json!({"catalog": url, "images": entries})))
}

#[derive(Deserialize)]
struct PullReq {
    name: Option<String>,
    catalog: Option<String>,
}

/// `POST /api/v1/images/pull {name?, catalog?}`: fetch a published image,
/// check it against the catalog's sha256 and import it.
async fn pull_image(
    State(st): Shared,
    c: Caller,
    Json(b): Json<PullReq>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let url = catalog_url(b.catalog);
    let wanted = b
        .name
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| crate::catalog::DEFAULT_IMAGE.to_string());
    let entries = fetch_catalog(&st, &url).await?;
    let e = crate::catalog::find(&entries, &wanted).ok_or_else(|| {
        let have: Vec<String> = entries.iter().map(|e| format!("{}:{}", e.name, e.version)).collect();
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("{wanted:?} is not in the catalog {url} (it has: {})", have.join(", ")),
        )
    })?;
    import_image(
        State(st),
        c,
        Json(ImageImport {
            source: crate::catalog::archive_url(&url, &e.url),
            name: Some(e.name.clone()),
            version: Some(e.version.clone()),
            sha256: Some(e.sha256.clone()),
        }),
    )
    .await
}

#[derive(Deserialize, Default)]
struct UploadQuery {
    name: Option<String>,
    version: Option<String>,
}

/// `POST /api/v1/images/upload?name=&version=`: the archive is the request
/// body. Lets a client import a file the daemon's own account cannot reach
/// (a 0700 home directory): the client opens it, the daemon never sees a path.
async fn upload_image(
    State(st): Shared,
    _c: Caller,
    axum::extract::Query(q): axum::extract::Query<UploadQuery>,
    req: axum::extract::Request,
) -> ApiResult<(StatusCode, Json<Value>)> {
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;
    let incoming: u64 = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if let Some(msg) = msks_images::storage::floor_refusal(
        &st.vmm.state_dir,
        st.vmm.storage_floor_mib,
        "importing images",
        incoming * 2,
    ) {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, msg));
    }
    let dir = msks_images::images_dir(&st.vmm.state_dir).join("incoming");
    std::fs::create_dir_all(&dir).map_err(ApiError::internal)?;
    let scratch = dir.join(format!("upload-{}-{:x}.tar", std::process::id(), {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }));
    let written = async {
        let mut f = tokio::fs::File::create(&scratch)
            .await
            .map_err(ApiError::internal)?;
        let mut body = req.into_body();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?;
            if let Ok(d) = frame.into_data() {
                f.write_all(&d).await.map_err(ApiError::internal)?;
            }
        }
        f.flush().await.map_err(ApiError::internal)
    }
    .await;
    let res = match written {
        Ok(()) => import_path(&st, scratch.clone(), q.name, q.version).await,
        Err(e) => Err(e),
    };
    let _ = std::fs::remove_file(&scratch);
    res
}

async fn import_path(
    st: &AppState,
    path: std::path::PathBuf,
    name: Option<String>,
    version: Option<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let _guard = st.catalog_lock.lock().await;
    let sd = st.vmm.state_dir.clone();
    let incoming = std::fs::metadata(&path).map(|m| m.len() * 2).unwrap_or(0);
    if let Some(msg) = msks_images::storage::floor_refusal(
        &sd,
        st.vmm.storage_floor_mib,
        "importing images",
        incoming,
    ) {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, msg));
    }
    let rec = tokio::task::spawn_blocking(move || {
        msks_images::import_archive(&path, &sd, name.as_deref(), version.as_deref())
    })
    .await
    .map_err(blocking_err)?
    .map_err(image_err)?;
    supersede(st, &rec).await;
    Ok((StatusCode::CREATED, Json(short(&rec))))
}

/// An import replaces older images with the same `name:version` (same
/// reference, new content), unless a workspace still boots from them.
async fn supersede(st: &AppState, rec: &ImageRecord) {
    let sd = st.vmm.state_dir.clone();
    let s = st.store.clone();
    let rec = rec.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let rows = s.list_workspaces(msks_store::Viewer::Daemon).unwrap_or_default();
        for old in msks_images::list_images(&sd) {
            if old.hash == rec.hash || (&old.name, &old.version) != (&rec.name, &rec.version) {
                continue;
            }
            let prefix = format!(
                "{}/",
                old.kernel.parent().map(|p| p.display().to_string()).unwrap_or_default()
            );
            let used = rows
                .iter()
                .any(|w| w.image_hash.as_deref() == Some(&old.hash) || w.kernel.starts_with(&prefix));
            if !used {
                msks_images::remove(&old.hash, &sd);
            }
        }
    })
    .await;
}

#[derive(Deserialize)]
struct RefBody {
    r#ref: String,
}

async fn set_default(
    State(st): Shared,
    _c: Caller,
    Json(b): Json<RefBody>,
) -> ApiResult<Json<Value>> {
    let sd = st.vmm.state_dir.clone();
    let rec = tokio::task::spawn_blocking(move || {
        let rec = msks_images::resolve(&b.r#ref, &sd).map_err(image_err)?;
        let rec = rec.ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!("{NO_SUCH_IMAGE} {}", b.r#ref),
            )
        })?;
        msks_images::set_default(&rec.hash, &sd).map_err(ApiError::internal)?;
        Ok::<_, ApiError>(rec)
    })
    .await
    .map_err(blocking_err)??;
    Ok(Json(short(&rec)))
}

async fn unset_default(State(st): Shared, _c: Caller) -> ApiResult<Json<Value>> {
    let sd = st.vmm.state_dir.clone();
    let fallback = tokio::task::spawn_blocking(move || {
        msks_images::unset_default(&sd);
        msks_images::default_image(&sd)
    })
    .await
    .map_err(blocking_err)?;
    Ok(Json(json!({"fallback": fallback.as_ref().map(short)})))
}

#[derive(Deserialize)]
struct ImageRename {
    name: Option<String>,
    version: Option<String>,
}

#[derive(Deserialize)]
struct SaveBody {
    workspace: String,
    name: String,
    version: Option<String>,
}

/// sbx template save: a stopped workspace's root disk becomes an image.
async fn save_template(
    State(st): Shared,
    caller: Caller,
    scope: crate::auth::Scoped,
    Json(b): Json<SaveBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let ws = crate::api::workspace_or_404(&st, b.workspace.clone(), scope.0).await?;
    let _ = caller;
    if !["created", "stopped", "absent"].contains(&ws.status.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("workspace {} is {}; stop it before saving a template", ws.id, ws.status),
        ));
    }
    let _guard = st.catalog_lock.lock().await;
    let sd = st.vmm.state_dir.clone();
    let hash = ws.image_hash.clone().unwrap_or_default();
    let overlay = msks_vmm::paths::overlay_path(&sd, &ws.id);
    let version = b.version.unwrap_or_else(|| "1".into());
    let name = b.name;
    let rec = tokio::task::spawn_blocking(move || {
        let base = msks_images::list_images(&sd)
            .into_iter()
            .find(|i| i.hash == hash)
            .ok_or_else(|| ImageError::Invalid("the workspace was not made from an image; a template needs one".into()))?;
        msks_images::save_template(&sd, &base, &overlay, &name, &version)
    })
    .await
    .map_err(blocking_err)?
    .map_err(image_err)?;
    Ok((StatusCode::CREATED, Json(short(&rec))))
}

async fn rename_image(
    State(st): Shared,
    _c: Caller,
    Path(digest): Path<String>,
    Json(b): Json<ImageRename>,
) -> ApiResult<Json<Value>> {
    let _guard = st.catalog_lock.lock().await;
    let sd = st.vmm.state_dir.clone();
    let d = digest.clone();
    let rec = tokio::task::spawn_blocking(move || {
        msks_images::rename_image(&d, &sd, b.name.as_deref(), b.version.as_deref())
    })
    .await
    .map_err(blocking_err)?
    .map_err(image_err)?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("{NO_SUCH_IMAGE} {digest}")))?;
    let mut v = short(&rec);
    v["origin"] = json!(rec.origin_ref());
    Ok(Json(v))
}

async fn delete_image(
    State(st): Shared,
    _c: Caller,
    Path(digest): Path<String>,
) -> ApiResult<Json<Value>> {
    let sd = st.vmm.state_dir.clone();
    let d = digest.clone();
    let rec = tokio::task::spawn_blocking(move || {
        let all = msks_images::list_images(&sd);
        // The full hash, or a unique prefix of at least 6 characters.
        if let Some(i) = all.iter().find(|i| i.hash == d) {
            return Some(i.clone());
        }
        let mut m = all.into_iter().filter(|i| d.len() >= 6 && i.hash.starts_with(&d));
        match (m.next(), m.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    })
    .await
    .map_err(blocking_err)?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, NO_SUCH_IMAGE))?;
    let digest = rec.hash.clone();
    let prefix = format!(
        "{}/",
        rec.kernel
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );
    let s = st.store.clone();
    let rows = tokio::task::spawn_blocking(move || s.list_workspaces(msks_store::Viewer::Daemon))
        .await
        .map_err(blocking_err)?
        .map_err(ApiError::internal)?;
    if let Some(w) = rows
        .iter()
        .find(|w| w.image_hash.as_deref() == Some(&digest) || w.kernel.starts_with(&prefix))
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("workspace {} boots this image", w.id),
        ));
    }
    let sd = st.vmm.state_dir.clone();
    let d = digest.clone();
    tokio::task::spawn_blocking(move || msks_images::remove(&d, &sd))
        .await
        .map_err(blocking_err)?;
    Ok(Json(json!({"removed": digest})))
}

#[cfg(test)]
mod tests {
    use super::rootfs_has_agent;

    fn ext4(dir: &std::path::Path, with_agent: bool) -> Option<std::path::PathBuf> {
        let tree = dir.join(if with_agent { "a" } else { "b" });
        std::fs::create_dir_all(tree.join("usr/sbin")).ok()?;
        std::fs::write(tree.join("usr/sbin/other"), "x").ok()?;
        if with_agent {
            std::fs::write(tree.join("usr/sbin/msks-guestd"), "x").ok()?;
        }
        let img = dir.join(format!("{with_agent}.ext4"));
        let ok = std::process::Command::new("mke2fs")
            .args(["-q", "-t", "ext4", "-d"])
            .arg(&tree)
            .arg(&img)
            .arg("4M")
            .output()
            .ok()?
            .status
            .success();
        ok.then_some(img)
    }

    #[test]
    fn the_agent_is_found_by_debugfs() {
        let d = tempfile::tempdir().unwrap();
        // Without mke2fs or debugfs there is nothing to check here.
        let (Some(with), Some(without)) = (ext4(d.path(), true), ext4(d.path(), false)) else { return };
        if std::process::Command::new("debugfs").arg("-V").output().is_err() {
            return;
        }
        assert_eq!(rootfs_has_agent(&with), Some(true));
        assert_eq!(rootfs_has_agent(&without), Some(false));
        assert_eq!(rootfs_has_agent(&d.path().join("missing")), None);
    }
}
