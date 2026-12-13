//! The clone route (original: `server/api/clone.py`): a stopped workspace
//! copied into a new one. Both disks copy (reflink where the filesystem
//! allows, sparse copy otherwise); the create-time config rides the new row;
//! the id and the egress slice are minted fresh.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use msks_core::spec::VmStatus;
use msks_store::NewWorkspace;
use msks_vmm::paths::{home_volume_path, overlay_path};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path as FsPath;

use crate::api::{ApiError, ApiResult, Shared, db, host_mismatch, workspace_or_404, ws_json};
use crate::auth::{Caller, Scoped};

#[derive(Deserialize)]
pub struct CloneBody {
    name: String,
    #[serde(default)]
    copy_allowlist: bool,
}

/// One artifact's full-fork copy: reflink when possible, sparse otherwise,
/// built under a scratch name and landed with one atomic rename. A target
/// that exists is debris, never data to adopt; a missing source is named.
pub fn clone_file(src: &FsPath, dst: &FsPath) -> Result<(), String> {
    if dst.exists() {
        return Err(format!(
            "artifact for the clone already exists: {}; remove it (or restore the workspace row) first",
            dst.display()
        ));
    }
    if !src.is_file() {
        return Err(format!(
            "cannot clone {}: the file is missing; a start of the source would rebuild it blank",
            src.display()
        ));
    }
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let mut scratch = dst.as_os_str().to_owned();
    scratch.push(".clone-tmp");
    let scratch = std::path::PathBuf::from(scratch);
    if let Err(e) = copy_sparse(src, &scratch) {
        let _ = std::fs::remove_file(&scratch);
        return Err(format!("{}: {e}", src.display()));
    }
    std::fs::rename(&scratch, dst).map_err(|e| {
        let _ = std::fs::remove_file(&scratch);
        e.to_string()
    })
}

/// Copy a file keeping its holes: a reflink where the filesystem has them,
/// else only the data extents are read and written.
fn copy_sparse(src: &FsPath, dst: &FsPath) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    let mut from = std::fs::File::open(src)?;
    let mut to = std::fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: FICLONE takes the source descriptor as its argument.
    if unsafe { libc::ioctl(to.as_raw_fd(), FICLONE as _, from.as_raw_fd()) } == 0 {
        return Ok(());
    }
    let len = from.metadata()?.len();
    to.set_len(len)?;
    let mut pos: i64 = 0;
    loop {
        // SAFETY: lseek on a descriptor we own.
        let data = unsafe { libc::lseek(from.as_raw_fd(), pos, libc::SEEK_DATA) };
        if data < 0 {
            break; // ENXIO: no more data
        }
        let hole = unsafe { libc::lseek(from.as_raw_fd(), data, libc::SEEK_HOLE) };
        let end = if hole < 0 { len as i64 } else { hole };
        from.seek(SeekFrom::Start(data as u64))?;
        to.seek(SeekFrom::Start(data as u64))?;
        std::io::copy(&mut (&mut from).take((end - data) as u64), &mut to)?;
        pos = end;
        if pos as u64 >= len {
            break;
        }
    }
    to.sync_all()
}

/// The source's public key with its `msks-client:` comment rewritten.
fn reannotated(line: &Option<String>, name: &str) -> Option<String> {
    let line = line.as_ref()?;
    match crate::api::normalize_public_key(line) {
        Ok((algo, body)) => Some(format!("{algo} {body} msks-client:{name}")),
        Err(_) => Some(line.clone()),
    }
}

pub async fn clone_workspace(
    State(st): Shared,
    caller: Caller,
    scope: Scoped,
    Path(r): Path<String>,
    Json(b): Json<CloneBody>,
) -> ApiResult<Response> {
    if !crate::api::valid_label(&b.name) {
        return Err(ApiError::validation(
            "name",
            "String should match pattern '^[a-z0-9][a-z0-9-]*$'",
        ));
    }
    let src = workspace_or_404(&st, r, scope.0).await?;
    host_mismatch(&st, &src)?;
    if !["created", "stopped", "absent"].contains(&src.status.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "workspace {} is {}; stop it before cloning it",
                src.id, src.status
            ),
        ));
    }
    let _g = st.catalog_lock.lock().await;
    let (name, owner) = (b.name.clone(), caller.0);
    if db(&st, move |s| s.create_ref_blocked(&name, owner)).await? {
        return Err(ApiError::new(StatusCode::CONFLICT, "workspace exists"));
    }
    let info = st.driver.info(&src.id).await?;
    if !matches!(info.status, VmStatus::Absent | VmStatus::Stopped) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "workspace {}'s VMM reports {}; stop it before cloning it",
                src.id,
                format!("{:?}", info.status).to_lowercase()
            ),
        ));
    }
    let sd = st.vmm.state_dir.clone();
    let id = {
        let s = st.store.clone();
        tokio::task::spawn_blocking(move || s.mint_workspace_id())
            .await
            .map_err(ApiError::internal)??
    };
    let pairs = [
        (overlay_path(&sd, &src.id), overlay_path(&sd, &id)),
        (home_volume_path(&sd, &src.id), home_volume_path(&sd, &id)),
    ];
    let cost: u64 = pairs
        .iter()
        .map(|(s, _)| msks_images::storage::file_cost(s))
        .sum();
    if let Some(msg) = msks_images::storage::floor_refusal(
        &sd,
        st.vmm.storage_floor_mib,
        "cloning a workspace",
        cost,
    ) {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, msg));
    }
    let copied = {
        let pairs = pairs.clone();
        tokio::task::spawn_blocking(move || {
            let mut done = Vec::new();
            for (s, d) in &pairs {
                if let Err(e) = clone_file(s, d) {
                    for d in &done {
                        let _ = std::fs::remove_file(d);
                    }
                    return Err(e);
                }
                done.push(d.clone());
            }
            Ok(())
        })
        .await
        .map_err(ApiError::internal)?
    };
    if let Err(e) = copied {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the clone's disk copy failed: {e}"),
        ));
    }
    let row = NewWorkspace {
        id: id.clone(),
        owner_uid: caller.0,
        name: Some(b.name.clone()),
        kernel: src.kernel.clone(),
        initrd: src.initrd.clone(),
        rootfs: src.rootfs.clone(),
        cmdline: src.cmdline.clone(),
        cpus: src.cpus,
        mem_mib: src.mem_mib,
        image_hash: src.image_hash.clone(),
        host: Some(st.host_name.clone()),
        root_mib: src.root_mib,
        home_mib: src.home_mib,
        egress: src.egress,
        egress_mode: src.egress_mode.clone(),
        secret_coverage: src.secret_coverage.clone(),
        egress_allowlist: if b.copy_allowlist {
            src.egress_allowlist.clone()
        } else {
            Vec::new()
        },
        user_data: src.user_data.clone(),
        ssh_pubkey: reannotated(&src.ssh_pubkey, &b.name),
        login_user: src.login_user.clone(),
        timezone: src.timezone.clone(),
        mounts: match &src.mounts {
            Value::Null => None,
            m => Some(m.clone()),
        },
    };
    match db(&st, move |s| s.create_workspace(&row)).await {
        Ok(w) => {
            st.hub.publish(
                "workspace.created",
                json!({"id": w.id, "name": w.name}),
                Some(w.owner_uid),
            );
            Ok((StatusCode::CREATED, Json(ws_json(&st, &w))).into_response())
        }
        Err(e) => {
            for (_, d) in &pairs {
                let _ = std::fs::remove_file(d);
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn copy_sparse_keeps_content_and_holes() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        let mut f = std::fs::File::create(&a).unwrap();
        f.write_all(b"head").unwrap();
        f.seek(SeekFrom::Start(8 << 20)).unwrap();
        f.write_all(b"tail").unwrap();
        drop(f);
        super::copy_sparse(&a, &b).unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
        // 8 MiB of hole stays a hole (a reflink shares blocks: also small).
        assert!(std::fs::metadata(&b).unwrap().blocks() * 512 < 1 << 20);
    }
}
