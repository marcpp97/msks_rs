//! `msks workspace export/import`: one uncompressed tar with
//! `manifest.json`, `root.qcow2` and `home.ext4` (the original's bundle v1).
//! Members carry no owner and no timestamps, so equal state gives equal bytes.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const FIELDS: &[&str] = &[
    "name",
    "image_hash",
    "kernel",
    "initrd",
    "rootfs",
    "cmdline",
    "cpus",
    "mem_mib",
    "root_mib",
    "home_mib",
    "egress",
    "egress_mode",
    "secret_coverage",
    "egress_allowlist",
    "mounts",
    "user_data",
    "ssh_pubkey",
    "login_user",
    "timezone",
];
const REQUIRED: &[&str] = &[
    "cpus",
    "mem_mib",
    "root_mib",
    "home_mib",
    "egress",
    "egress_mode",
    "secret_coverage",
];

pub fn manifest_from_row(row: &Value, root_sha: &str, home_sha: &str) -> Value {
    let mut m = Map::new();
    m.insert("bundle".into(), json!(1));
    for f in FIELDS {
        m.insert((*f).into(), row.get(*f).cloned().unwrap_or(Value::Null));
    }
    m.insert("root_sha256".into(), json!(root_sha));
    m.insert("home_sha256".into(), json!(home_sha));
    Value::Object(m)
}

pub fn checked_manifest(doc: &Value) -> Result<()> {
    if doc.get("bundle") != Some(&json!(1)) {
        bail!("the bundle's manifest is not a workspace bundle manifest this client reads");
    }
    for d in ["root_sha256", "home_sha256"] {
        if !doc.get(d).is_some_and(Value::is_string) {
            bail!("the bundle's manifest records no {d}");
        }
    }
    for f in REQUIRED {
        if doc.get(*f).is_none_or(Value::is_null) {
            bail!("the bundle's manifest carries no {f}");
        }
    }
    Ok(())
}

/// The create body from a manifest (the original's `create_body_from_manifest`).
pub fn create_body(doc: &Value, name: Option<&str>, copy_allowlist: bool) -> Result<Value> {
    let mut b = Map::new();
    b.insert(
        "name".into(),
        name.map(Value::from)
            .unwrap_or_else(|| doc.get("name").cloned().unwrap_or(Value::Null)),
    );
    for f in REQUIRED {
        b.insert((*f).into(), doc[*f].clone());
    }
    if let Some(h) = doc.get("image_hash").filter(|v| !v.is_null()) {
        b.insert("image".into(), h.clone());
    } else {
        let (k, r) = (doc.get("kernel"), doc.get("rootfs"));
        if k.is_none_or(Value::is_null) || r.is_none_or(Value::is_null) {
            bail!("the bundle's manifest carries neither an image hash nor a kernel and rootfs");
        }
        b.insert("kernel".into(), k.cloned().unwrap_or_default());
        b.insert("rootfs".into(), r.cloned().unwrap_or_default());
        for f in ["initrd", "cmdline"] {
            if let Some(v) = doc.get(f).filter(|v| !v.is_null()) {
                b.insert(f.into(), v.clone());
            }
        }
    }
    for (f, wire) in [
        ("user_data", "user_data"),
        ("login_user", "user"),
        ("ssh_pubkey", "ssh_pubkey"),
        ("mounts", "mounts"),
    ] {
        if let Some(v) = doc.get(f).filter(|v| !v.is_null()) {
            b.insert(wire.into(), v.clone());
        }
    }
    if copy_allowlist && let Some(l) = doc.get("egress_allowlist").filter(|v| !v.is_null()) {
        b.insert("egress_allowlist".into(), l.clone());
    }
    Ok(Value::Object(b))
}

pub fn sha256_file(p: &Path) -> Result<(String, u64)> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        n += k as u64;
    }
    Ok((hex(&h.finalize()), n))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn header(name: &str, size: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..107].copy_from_slice(b"0000600");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[148..156].copy_from_slice(b"        ");
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    let sum: u32 = h.iter().map(|&b| b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

fn pad(w: &mut impl Write, size: u64) -> Result<()> {
    let r = (512 - size % 512) % 512;
    w.write_all(&vec![0u8; r as usize])?;
    Ok(())
}

/// Write the bundle: manifest first, then both disks.
pub fn write_bundle(out: &Path, manifest: &Value, root: &Path, home: &Path) -> Result<()> {
    let mut w = std::io::BufWriter::new(std::fs::File::create(out)?);
    let payload = serde_json::to_vec_pretty(manifest)?;
    w.write_all(&header("manifest.json", payload.len() as u64))?;
    w.write_all(&payload)?;
    pad(&mut w, payload.len() as u64)?;
    for (name, p) in [("root.qcow2", root), ("home.ext4", home)] {
        let len = std::fs::metadata(p)?.len();
        w.write_all(&header(name, len))?;
        std::io::copy(&mut std::fs::File::open(p)?, &mut w)?;
        pad(&mut w, len)?;
    }
    w.write_all(&[0u8; 1024])?;
    w.flush()?;
    Ok(())
}

/// Read the bundle: the manifest, and the two disks extracted into `dir`.
pub fn read_bundle(bundle: &Path, dir: &Path) -> Result<(Value, PathBuf, PathBuf)> {
    let mut f = std::io::BufReader::new(std::fs::File::open(bundle)?);
    let (mut manifest, mut root, mut home) = (None, None, None);
    loop {
        let mut h = [0u8; 512];
        if f.read_exact(&mut h).is_err() || h.iter().all(|&b| b == 0) {
            break;
        }
        if &h[257..262] != b"ustar" {
            bail!("{} is not a tar bundle", bundle.display());
        }
        let name = String::from_utf8_lossy(&h[..100])
            .trim_end_matches('\0')
            .to_string();
        let size = u64::from_str_radix(
            String::from_utf8_lossy(&h[124..135])
                .trim_matches(|c| c == '\0' || c == ' ')
                .trim(),
            8,
        )
        .context("bad tar size")?;
        let padded = size.div_ceil(512) * 512;
        match name.as_str() {
            "manifest.json" => {
                if size > 1 << 22 {
                    bail!("the bundle's manifest is too large");
                }
                let mut buf = vec![0u8; size as usize];
                f.read_exact(&mut buf)?;
                manifest = Some(serde_json::from_slice::<Value>(&buf).context("manifest")?);
                std::io::copy(&mut (&mut f).take(padded - size), &mut std::io::sink())?;
            }
            "root.qcow2" | "home.ext4" => {
                let p = dir.join(format!(".msks-bundle-{}-{name}", std::process::id()));
                let mut o = std::fs::File::create(&p)?;
                std::io::copy(&mut (&mut f).take(size), &mut o)?;
                std::io::copy(&mut (&mut f).take(padded - size), &mut std::io::sink())?;
                if name == "root.qcow2" {
                    root = Some(p)
                } else {
                    home = Some(p)
                }
            }
            _ => {
                std::io::copy(&mut (&mut f).take(padded), &mut std::io::sink())?;
            }
        }
    }
    let (Some(m), Some(r), Some(h)) = (manifest, root, home) else {
        bail!("the bundle misses manifest.json, root.qcow2 or home.ext4");
    };
    Ok((m, r, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_digest() {
        let d = tempfile::tempdir().unwrap();
        let (r, h) = (d.path().join("r"), d.path().join("h"));
        std::fs::write(&r, vec![7u8; 1000]).unwrap();
        std::fs::write(&h, b"home").unwrap();
        let row = json!({"name":"w","cpus":1,"mem_mib":256,"root_mib":64,"home_mib":64,
            "egress":true,"egress_mode":"static","secret_coverage":"all","image_hash":"abc"});
        let (rs, _) = sha256_file(&r).unwrap();
        let (hs, _) = sha256_file(&h).unwrap();
        let m = manifest_from_row(&row, &rs, &hs);
        let out = d.path().join("b.tar");
        write_bundle(&out, &m, &r, &h).unwrap();
        let x = tempfile::tempdir().unwrap();
        let (m2, r2, h2) = read_bundle(&out, x.path()).unwrap();
        assert_eq!(m, m2);
        checked_manifest(&m2).unwrap();
        assert_eq!(sha256_file(&r2).unwrap().0, rs);
        assert_eq!(std::fs::read(&h2).unwrap(), b"home");
        let b = create_body(&m2, Some("fork"), false).unwrap();
        assert_eq!(b["name"], "fork");
        assert_eq!(b["image"], "abc");
        // GNU tar can read what we wrote.
        if let Ok(o) = std::process::Command::new("tar")
            .arg("tf")
            .arg(&out)
            .output()
            && o.status.success()
        {
            assert_eq!(
                String::from_utf8_lossy(&o.stdout).trim(),
                "manifest.json\nroot.qcow2\nhome.ext4"
            );
        }
    }

    #[test]
    fn refuses_foreign_manifest() {
        assert!(checked_manifest(&json!({"bundle": 2})).is_err());
        assert!(create_body(&json!({"cpus":1}), None, false).is_err());
    }
}
