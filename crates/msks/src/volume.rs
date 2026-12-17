//! `msks volume`: named volumes (sbx `volume create/inspect/ls/rm`).
//!
//! A volume is a directory under the user's state dir
//! (`msks settings set volumes.dir /path` or `MSKSC_VOLUMES_DIR`, else `$XDG_STATE_HOME/msks/volumes`, i.e.
//! `~/.local/state/msks/volumes/<name>`), shared into workspaces over virtiofs
//! like any host share: `msks create|run --volume NAME:/guest/path[:ro]`. It
//! lives outside every workspace, so it survives `msks rm` and can be mounted
//! by several workspaces at once. No quota (it is a host directory).

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hyper::Method;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::client::Client;

#[derive(Subcommand)]
pub enum VolumeCmd {
    /// Create a named volume (an empty directory on the host).
    Create { name: String },
    /// List the volumes.
    #[command(alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
    },
    /// Show a volume: path, size and the workspaces that mount it.
    Inspect { name: String },
    /// Remove volumes and their data.
    #[command(alias = "remove", alias = "delete")]
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
        /// Remove even if a workspace still mounts it.
        #[arg(short, long)]
        force: bool,
    },
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 63
        && !n.starts_with(['.', '-'])
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn volumes_dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("MSKSC_VOLUMES_DIR")
        && !d.is_empty()
    {
        return Ok(d.into());
    }
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(std::env::var("HOME").context("HOME is not set")?).join(".local/state"),
    };
    Ok(base.join("msks/volumes"))
}

fn dir_of(root: &Path, name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        bail!("{name:?} is not a volume name (letters, digits, . _ -; at most 63)");
    }
    Ok(root.join(name))
}

/// Create the volume if it is not there; returns its directory.
pub fn ensure(root: &Path, name: &str) -> Result<PathBuf> {
    let d = dir_of(root, name)?;
    std::fs::create_dir_all(&d).with_context(|| format!("cannot create {}", d.display()))?;
    Ok(d)
}

pub(crate) fn names(root: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    v.sort();
    v
}

/// Bytes used by the regular files below `d` (links are not followed).
pub fn size_of(d: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![d.to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                total += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn human(b: u64) -> String {
    const U: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let (mut v, mut i) = (b as f64, 0);
    while v >= 1024.0 && i < 3 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// `NAME:GUEST[:ro|rw]` as the `HOST:GUEST[:mode]` share text (creating the
/// volume on first use).
pub fn share_text(spec: &str) -> Result<String> {
    let (name, rest) = spec
        .split_once(':')
        .with_context(|| format!("a volume mount is NAME:GUEST_PATH[:ro|rw], got {spec:?}"))?;
    if rest.is_empty() || !rest.starts_with('/') {
        bail!(
            "a volume mount is NAME:GUEST_PATH[:ro|rw] with an absolute guest path, got {spec:?}"
        );
    }
    let d = ensure(&volumes_dir()?, name)?;
    Ok(format!("{}:{rest}", d.display()))
}

/// Workspaces (name) whose mounts include the host directory `dir`.
async fn users_of(c: Option<&Client>, dir: &Path) -> Vec<String> {
    let Some(c) = c else { return vec![] };
    let Ok((s, v)) = c.request(Method::GET, "/api/v1/workspaces", None).await else {
        return vec![];
    };
    if s >= 400 {
        return vec![];
    }
    let want = dir.to_string_lossy();
    v.as_array()
        .into_iter()
        .flatten()
        .filter(|w| {
            w["mounts"].as_array().into_iter().flatten().any(|m| {
                m["host"]
                    .as_str()
                    .is_some_and(|h| h.trim_end_matches('/') == want)
            })
        })
        .filter_map(|w| w["name"].as_str().map(String::from))
        .collect()
}

pub async fn run(cmd: VolumeCmd, json_out: bool) -> Result<()> {
    let root = volumes_dir()?;
    let client = Client::from_env().ok();
    match cmd {
        VolumeCmd::Create { name } => {
            let d = dir_of(&root, &name)?;
            if d.exists() {
                bail!("volume {name} already exists");
            }
            ensure(&root, &name)?;
            if json_out {
                println!("{}", json!({"name": name, "path": d}));
            } else {
                println!("Created volume {name}");
            }
        }
        VolumeCmd::Ls { quiet } => {
            let mut rows = vec![];
            for n in names(&root) {
                let d = root.join(&n);
                let used = users_of(client.as_ref(), &d).await;
                rows.push(json!({"name": n, "path": d, "size": size_of(&d), "used_by": used}));
            }
            if json_out {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if quiet {
                rows.iter()
                    .for_each(|r| println!("{}", r["name"].as_str().unwrap_or("")));
            } else if rows.is_empty() {
                println!("No volumes found in {}", root.display());
            } else {
                let w = rows
                    .iter()
                    .map(|r| r["name"].as_str().unwrap_or("").len())
                    .max()
                    .unwrap_or(4)
                    .max(4);
                println!("{:w$}  {:>10}  USED BY", "NAME", "SIZE");
                for r in &rows {
                    let used: Vec<&str> = r["used_by"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .collect();
                    println!(
                        "{:w$}  {:>10}  {}",
                        r["name"].as_str().unwrap_or(""),
                        human(r["size"].as_u64().unwrap_or(0)),
                        if used.is_empty() {
                            "-".to_string()
                        } else {
                            used.join(", ")
                        }
                    );
                }
            }
        }
        VolumeCmd::Inspect { name } => {
            let d = dir_of(&root, &name)?;
            if !d.is_dir() {
                bail!("no volume {name}");
            }
            let used = users_of(client.as_ref(), &d).await;
            let v = json!({"name": name, "path": d, "size": size_of(&d), "used_by": used});
            if json_out {
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                println!(
                    "Name:    {name}\nPath:    {}\nSize:    {}\nUsed by: {}",
                    d.display(),
                    human(size_of(&d)),
                    if used.is_empty() {
                        "-".to_string()
                    } else {
                        used.join(", ")
                    }
                );
            }
        }
        VolumeCmd::Rm { names, force } => {
            for n in &names {
                let d = dir_of(&root, n)?;
                if !d.is_dir() {
                    bail!("no volume {n}");
                }
                let used = users_of(client.as_ref(), &d).await;
                if !used.is_empty() && !force {
                    bail!(
                        "volume {n} is mounted by {}; remove those workspaces or pass --force",
                        used.join(", ")
                    );
                }
            }
            for n in &names {
                std::fs::remove_dir_all(root.join(n))?;
                println!("Removed volume {n}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_checked() {
        assert!(valid_name("data-1.x_y"));
        for bad in ["", ".hidden", "-x", "a/b", "a b", &"x".repeat(64)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn create_list_size_remove_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let d = ensure(r, "a").unwrap();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/f"), vec![0u8; 3000]).unwrap();
        ensure(r, "b").unwrap();
        assert_eq!(names(r), ["a", "b"]);
        assert_eq!(size_of(&d), 3000);
        assert!(dir_of(r, "../x").is_err());
        assert_eq!(human(3000), "2.9 KiB");
    }

    #[test]
    fn share_text_uses_the_state_dir() {
        let t = tempfile::tempdir().unwrap();
        // SAFETY: only this test sets the variable in this module.
        unsafe { std::env::set_var("MSKSC_VOLUMES_DIR", t.path()) };
        let s = share_text("data:/mnt/data:ro").unwrap();
        assert_eq!(s, format!("{}/data:/mnt/data:ro", t.path().display()));
        assert!(t.path().join("data").is_dir());
        assert!(share_text("nocolon").is_err());
        assert!(share_text("x:rel").is_err());
    }
}
