//! What a workspace spends: its processes and its disk, read over the guest
//! agent (`GET /api/v1/workspaces/{id}/usage/procs|disk`). Not part of the
//! original API. The scripts use only `sh`, `awk`, `du`, `df` and `sort`
//! (busybox is enough).

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use msks_vmm::paths;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use crate::api::{ApiError, ApiResult, AppState, Shared, host_mismatch, workspace_or_404};
use crate::auth::Scoped;
use crate::lifecycle::guest_exec_keep;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/workspaces/{id}/usage/procs", get(procs))
        .route("/api/v1/workspaces/{id}/usage/disk", get(disk))
}

const KEEP: usize = 400_000;

/// Two samples of /proc a second apart: one `P pid cpu% rss_kb name` line each.
const PROCS_SCRIPT: &str = r#"
snap() { awk '{ s=$0; o=index(s,"("); c=0; for(k=length(s);k>0;k--) if (substr(s,k,1)==")") {c=k;break}
  n=substr(s,o+1,c-o-1); m=split(substr(s,c+2),f," "); print $1, f[12]+f[13], f[22], n }' /proc/[0-9]*/stat 2>/dev/null; }
A=$(snap); sleep 1; B=$(snap)
hz=$(getconf CLK_TCK 2>/dev/null || echo 100); pg=$(getconf PAGESIZE 2>/dev/null || echo 4096)
printf '%s\n---\n%s\n' "$A" "$B" | awk -v hz="$hz" -v pg="$pg" '
  /^---$/ {second=1; next}
  !second {t0[$1]=$2; next}
  { d=($1 in t0) ? $2-t0[$1] : 0; name=$4; for(i=5;i<=NF;i++) name=name " " $i
    printf "P %s %.1f %d %s\n", $1, d*100/hz, $3*pg/1024, name }'
"#;

/// Filesystem use and the biggest directories (two levels), staying on one
/// filesystem at a time.
const DISK_SCRIPT: &str = r#"
for m in / /home; do
  [ "$m" = / ] || grep -q " $m " /proc/mounts 2>/dev/null || continue
  df -k "$m" 2>/dev/null | awk 'NR>1{print "F", $6, $2, $3}'
done
{ du -x -k -d 2 / 2>/dev/null
  grep -q ' /home ' /proc/mounts 2>/dev/null && du -x -k -d 2 /home 2>/dev/null
} | sort -rn | head -60 | sed 's/^\([0-9]*\)[[:space:]]*/D \1 /'
"#;

pub fn parse_procs(text: &str) -> Vec<Value> {
    let mut v: Vec<(f64, u64, Value)> = text
        .lines()
        .filter_map(|l| {
            let mut it = l.strip_prefix("P ")?.splitn(4, ' ');
            let pid: u32 = it.next()?.parse().ok()?;
            let cpu: f64 = it.next()?.parse().ok()?;
            let kb: u64 = it.next()?.parse().ok()?;
            let name = it.next()?.to_string();
            Some((cpu, kb, json!({"pid": pid, "cpu_pct": cpu, "rss_bytes": kb * 1024, "name": name})))
        })
        .collect();
    v.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    v.into_iter().map(|x| x.2).collect()
}

/// (filesystems, directories) from the disk script's output.
pub fn parse_disk(text: &str) -> (Vec<Value>, Vec<Value>) {
    let (mut fs, mut dirs) = (Vec::new(), Vec::new());
    for l in text.lines() {
        if let Some(r) = l.strip_prefix("F ") {
            let f: Vec<&str> = r.split_whitespace().collect();
            if let [mount, total, used] = f[..]
                && let (Ok(t), Ok(u)) = (total.parse::<u64>(), used.parse::<u64>())
            {
                fs.push(json!({"mount": mount, "total_bytes": t * 1024, "used_bytes": u * 1024}));
            }
        } else if let Some(r) = l.strip_prefix("D ")
            && let Some((kb, path)) = r.split_once(' ')
            && let Ok(kb) = kb.parse::<u64>()
            && path != "/"
            && path != "/home"
        {
            dirs.push(json!({"path": path, "bytes": kb * 1024}));
        }
    }
    (fs, dirs)
}

async fn running_guest(st: &Arc<AppState>, w: &msks_store::Workspace, script: &str, limit: u64) -> ApiResult<String> {
    host_mismatch(st, w)?;
    if w.status != "running" {
        return Err(ApiError::new(axum::http::StatusCode::CONFLICT, "workspace is not running"));
    }
    let run = guest_exec_keep(st, &w.id, "root", script, KEEP);
    match tokio::time::timeout(Duration::from_secs(limit), run).await {
        Ok(Ok((_, out))) => Ok(out),
        Ok(Err(e)) => Err(ApiError::new(axum::http::StatusCode::SERVICE_UNAVAILABLE, e)),
        Err(_) => Err(ApiError::new(axum::http::StatusCode::GATEWAY_TIMEOUT, "the guest took too long")),
    }
}

async fn procs(State(st): Shared, scope: Scoped, Path(r): Path<String>) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let out = running_guest(&st, &w, PROCS_SCRIPT, 20).await?;
    let mut p = parse_procs(&out);
    p.truncate(60);
    Ok(Json(json!({"processes": p})))
}

fn allocated(p: &std::path::Path) -> u64 {
    std::fs::metadata(p).map(|m| m.blocks() * 512).unwrap_or(0)
}

fn apparent(p: &std::path::Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

async fn disk(State(st): Shared, scope: Scoped, Path(r): Path<String>) -> ApiResult<Json<Value>> {
    let w = workspace_or_404(&st, r, scope.0).await?;
    let sd = &st.vmm.state_dir;
    let (root, home) = (paths::overlay_path(sd, &w.id), paths::home_volume_path(sd, &w.id));
    let snap: u64 = std::fs::read_dir(paths::vm_dir(sd, &w.id).join("snapshot"))
        .map(|d| d.flatten().map(|e| allocated(&e.path())).sum())
        .unwrap_or(0);
    let host = json!({
        "root": {"used_bytes": allocated(&root), "max_bytes": w.root_mib << 20},
        "home": {"used_bytes": allocated(&home), "max_bytes": w.home_mib << 20},
        // the base image is shared by every workspace of the image
        "image": {"used_bytes": allocated(std::path::Path::new(&w.rootfs)), "max_bytes": apparent(std::path::Path::new(&w.rootfs)), "shared": true},
        "snapshot": {"used_bytes": snap},
    });
    let mut v = json!({"host": host, "guest": Value::Null});
    match running_guest(&st, &w, DISK_SCRIPT, 40).await {
        Ok(out) => {
            let (fs, dirs) = parse_disk(&out);
            v["guest"] = json!({"filesystems": fs, "dirs": dirs});
        }
        Err(e) => v["guest_error"] = json!(e.detail()),
    }
    Ok(Json(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn procs_sorted_by_cpu_then_memory() {
        let t = "P 1 0.0 100 init\nP 7 12.5 2048 node server.js\nP 9 0.0 900 sshd\nnoise\n";
        let p = parse_procs(t);
        let pids: Vec<u64> = p.iter().map(|x| x["pid"].as_u64().unwrap()).collect();
        assert_eq!(pids, [7, 9, 1]);
        assert_eq!(p[0]["name"], "node server.js");
        assert_eq!(p[0]["rss_bytes"], 2048 * 1024);
    }

    #[test]
    fn disk_lines_parse_and_skip_the_roots() {
        let t = "F / 1000 400\nF /home 500 10\nD 400 /\nD 300 /usr\nD 50 /var/lib/my dir\nD 9 /home\n";
        let (fs, dirs) = parse_disk(t);
        assert_eq!(fs.len(), 2);
        assert_eq!(fs[0]["used_bytes"], 400 * 1024);
        assert_eq!(dirs.len(), 2);
        assert_eq!(dirs[1]["path"], "/var/lib/my dir");
    }

    #[test]
    fn procs_script_works_here() {
        // Same script a guest runs; the sandbox has /proc, sh and awk.
        let out = std::process::Command::new("sh").arg("-c").arg(PROCS_SCRIPT).output().unwrap();
        let p = parse_procs(&String::from_utf8_lossy(&out.stdout));
        assert!(p.iter().any(|x| x["pid"] == std::process::id()), "{p:?}");
    }
}
