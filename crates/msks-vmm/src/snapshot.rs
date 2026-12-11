//! Snapshot bookkeeping for suspend/resume (see `docs/snapshot-design.md`).
//!
//! A snapshot is only valid if the VM it would be restored into is
//! byte-for-byte the machine it was taken from: the same cloud-hypervisor
//! config (kernel, cmdline, cpus, memory, NIC, devices) and the same disk
//! files (size and mtime). Anything else and the snapshot is dropped and the
//! workspace cold-boots.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use crate::paths;

const VERSION: u32 = 1;
const META: &str = "msks-meta.json";

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiskStamp {
    pub path: String,
    pub size: u64,
    pub mtime_ns: i128,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Meta {
    pub version: u32,
    pub config_sha256: String,
    pub disks: Vec<DiskStamp>,
}

pub fn dir(state_dir: &Path, id: &str) -> PathBuf {
    paths::vm_dir(state_dir, id).join("snapshot")
}

/// Present from a resume until a client has set the guest's clock.
pub fn clock_flag(state_dir: &Path, id: &str) -> PathBuf {
    paths::vm_dir(state_dir, id).join("clock-stale")
}

fn config_sha(cfg: &Value) -> String {
    // serde_json maps are ordered (no preserve_order), so this is stable.
    format!("{:x}", Sha256::digest(cfg.to_string().as_bytes()))
}

fn stamp(path: &str) -> Option<DiskStamp> {
    let m = std::fs::metadata(path).ok()?;
    let mtime = m.modified().ok()?;
    let ns = match mtime.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Some(DiskStamp {
        path: path.to_string(),
        size: m.len(),
        mtime_ns: ns,
    })
}

/// Every disk path named in a cloud-hypervisor config.
fn disk_paths(cfg: &Value) -> Vec<String> {
    cfg["disks"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d["path"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Record the fingerprint next to the snapshot files.
pub fn save_meta(snap: &Path, cfg: &Value) -> std::io::Result<()> {
    let disks = disk_paths(cfg).iter().filter_map(|p| stamp(p)).collect();
    let meta = Meta {
        version: VERSION,
        config_sha256: config_sha(cfg),
        disks,
    };
    std::fs::write(snap.join(META), serde_json::to_vec(&meta)?)
}

/// `Ok(())` when the snapshot in `snap` can be restored into the machine
/// `cfg` describes; `Err(reason)` otherwise (also when there is none).
pub fn check(snap: &Path, cfg: &Value) -> Result<(), String> {
    let raw = std::fs::read(snap.join(META)).map_err(|_| "no snapshot".to_string())?;
    let meta: Meta = serde_json::from_slice(&raw).map_err(|e| format!("unreadable meta: {e}"))?;
    if meta.version != VERSION {
        return Err("snapshot format changed".into());
    }
    if meta.config_sha256 != config_sha(cfg) {
        return Err("the VM configuration changed".into());
    }
    let now: Vec<DiskStamp> = disk_paths(cfg).iter().filter_map(|p| stamp(p)).collect();
    if now != meta.disks {
        return Err("a disk changed since the snapshot".into());
    }
    for f in ["config.json", "state.json"] {
        if !snap.join(f).is_file() {
            return Err(format!("snapshot file {f} is missing"));
        }
    }
    Ok(())
}

pub fn discard(snap: &Path) {
    let _ = std::fs::remove_dir_all(snap);
}

/// Total bytes the snapshot occupies on disk (allocated, not apparent).
pub fn disk_usage(snap: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::read_dir(snap)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.metadata().ok())
                .map(|m| m.blocks() * 512)
                .sum()
        })
        .unwrap_or(0)
}

/// Punch holes over the all-zero 64 KiB chunks of `path`, so a guest that
/// touched little of its RAM leaves a small file. Returns bytes freed.
pub fn sparsify(path: &Path) -> std::io::Result<u64> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;
    const CHUNK: usize = 64 * 1024;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = f.metadata()?.len();
    let mut buf = vec![0u8; CHUNK];
    let (mut off, mut freed) = (0u64, 0u64);
    let mut hole: Option<u64> = None; // start of the current zero run
    let punch = |f: &std::fs::File, from: u64, to: u64| -> std::io::Result<()> {
        // SAFETY: plain fallocate on an fd we own, offsets within the file.
        let r = unsafe {
            libc::fallocate(
                f.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                from as libc::off_t,
                (to - from) as libc::off_t,
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    while off < len {
        let n = ((len - off) as usize).min(CHUNK);
        let mut g = &f;
        g.read_exact(&mut buf[..n])?;
        let zero = buf[..n].iter().all(|b| *b == 0);
        match (zero, hole) {
            (true, None) => hole = Some(off),
            (false, Some(s)) => {
                punch(&f, s, off)?;
                freed += off - s;
                hole = None;
            }
            _ => {}
        }
        off += n as u64;
    }
    if let Some(s) = hole {
        punch(&f, s, len)?;
        freed += len - s;
    }
    let _ = &mut f;
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_until_config_or_disk_changes() {
        let d = tempfile::tempdir().unwrap();
        let disk = d.path().join("a.img");
        std::fs::write(&disk, vec![1u8; 4096]).unwrap();
        let snap = d.path().join("snap");
        std::fs::create_dir(&snap).unwrap();
        for f in ["config.json", "state.json"] {
            std::fs::write(snap.join(f), "{}").unwrap();
        }
        let cfg = json!({"cpus": 1, "disks": [{"path": disk}]});
        save_meta(&snap, &cfg).unwrap();
        assert!(check(&snap, &cfg).is_ok());
        let other = json!({"cpus": 2, "disks": [{"path": disk}]});
        assert!(check(&snap, &other).unwrap_err().contains("configuration"));
        std::fs::write(&disk, vec![1u8; 8192]).unwrap();
        assert!(check(&snap, &cfg).unwrap_err().contains("disk"));
        discard(&snap);
        assert!(check(&snap, &cfg).is_err());
    }

    #[test]
    fn sparsify_frees_zero_chunks_and_keeps_data() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("mem");
        let mut v = vec![0u8; 8 * 1024 * 1024];
        v[100] = 7;
        let l = v.len();
        v[l - 5] = 9;
        std::fs::write(&p, &v).unwrap();
        let freed = sparsify(&p).unwrap();
        assert!(freed >= 7 * 1024 * 1024, "{freed}");
        assert_eq!(std::fs::read(&p).unwrap(), v);
        std::fs::remove_file(&p).unwrap();
    }
}
