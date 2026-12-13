//! Which ssh identity the client uses when nothing is configured.
//!
//! Order: `MSKSC_IDENTITY_FILE` (also set from `identity_file` in the client
//! config); else the user's own `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`
//! (each needs its `.pub`); else msks' dedicated key
//! `~/.config/msks/id_ed25519`, which `create` generates (no passphrase,
//! 0600) the first time there is nothing else. This lets `msks run` work with
//! no setup, like `sbx`.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

const USER_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

fn home() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Directory of msks' own client files (`MSKSC_CONFIG_DIR`, XDG, `~/.config/msks`).
pub fn config_dir() -> Option<PathBuf> {
    if let Ok(d) = std::env::var("MSKSC_CONFIG_DIR")
        && !d.is_empty()
    {
        return Some(PathBuf::from(d));
    }
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        return Some(PathBuf::from(x).join("msks"));
    }
    Some(home()?.join(".config/msks"))
}

pub fn dedicated_key() -> Option<PathBuf> {
    Some(config_dir()?.join("id_ed25519"))
}

/// The explicit identity, else the first default that exists (with its `.pub`).
pub fn identity_file() -> Option<String> {
    if let Ok(f) = std::env::var("MSKSC_IDENTITY_FILE")
        && !f.is_empty()
    {
        return Some(f);
    }
    let mut cands: Vec<PathBuf> = vec![];
    if let Some(h) = home() {
        cands.extend(USER_KEYS.iter().map(|k| h.join(".ssh").join(k)));
    }
    cands.extend(dedicated_key());
    cands
        .into_iter()
        .find(|p| p.is_file() && pub_of(p).is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

fn pub_of(key: &Path) -> PathBuf {
    let mut s = key.as_os_str().to_owned();
    s.push(".pub");
    PathBuf::from(s)
}

/// Whether the private key is passphrase-protected (ssh-keygen cannot read
/// it with an empty passphrase). `false` when that cannot be told.
pub fn has_passphrase(key: &str) -> bool {
    std::process::Command::new("ssh-keygen")
        .args(["-y", "-P", "", "-f", key])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| !s.success())
}

/// Generate the dedicated key (ed25519, no passphrase, 0600) and return its
/// path. Refuses to overwrite.
pub fn generate_dedicated() -> Result<String> {
    let key = dedicated_key().context("no HOME: cannot place the msks key")?;
    if key.exists() {
        bail!("{} exists but has no .pub; remove it or restore the .pub", key.display());
    }
    let dir = key.parent().context("key path has no parent")?;
    std::fs::create_dir_all(dir)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let out = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "msks"])
        .arg("-f")
        .arg(&key)
        .output()
        .context("cannot run ssh-keygen (install openssh-clients)")?;
    if !out.status.success() {
        bail!(
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(key.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: it edits the process environment.
    #[test]
    fn default_order_and_generation() {
        let d = tempfile::tempdir().unwrap();
        // SAFETY: single-threaded use inside this one test of this module.
        unsafe {
            std::env::set_var("HOME", d.path());
            std::env::remove_var("MSKSC_IDENTITY_FILE");
            std::env::remove_var("MSKSC_CONFIG_DIR");
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        assert_eq!(identity_file(), None);
        let k = generate_dedicated().unwrap();
        assert!(k.ends_with(".config/msks/id_ed25519"), "{k}");
        assert_eq!(identity_file().as_deref(), Some(k.as_str()));
        assert!(!has_passphrase(&k));
        // The user's own key wins over the dedicated one.
        let ssh = d.path().join(".ssh");
        std::fs::create_dir(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "x").unwrap();
        assert_eq!(identity_file().as_deref(), Some(k.as_str()), "needs a .pub");
        std::fs::write(ssh.join("id_rsa.pub"), "ssh-rsa AAAA x").unwrap();
        assert!(identity_file().unwrap().ends_with(".ssh/id_rsa"));
        std::fs::write(ssh.join("id_ed25519"), "x").unwrap();
        std::fs::write(ssh.join("id_ed25519.pub"), "ssh-ed25519 AAAA x").unwrap();
        assert!(identity_file().unwrap().ends_with(".ssh/id_ed25519"));
        assert!(generate_dedicated().is_err(), "never overwrites");
    }
}
