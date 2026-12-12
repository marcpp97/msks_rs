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

/// `algo base64` of a public key line (comment dropped), for comparing keys.
fn key_body(line: &str) -> Option<String> {
    let mut t = line.split_whitespace();
    Some(format!("{} {}", t.next()?, t.next()?))
}

/// Private keys with a `.pub` next to them under `~/.ssh` and the msks config dir.
fn all_candidates() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = vec![];
    if let Some(h) = home() {
        dirs.push(h.join(".ssh"));
    }
    dirs.extend(config_dir());
    let mut out = vec![];
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let mut v: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "pub"))
            .map(|p| p.with_extension(""))
            .filter(|p| p.is_file())
            .collect();
        v.sort();
        out.extend(v);
    }
    out
}

/// SHA256 fingerprint of a public key line (`ssh-keygen -l`), if it can be told.
fn fingerprint(line: &str) -> Option<String> {
    use std::io::Write;
    let mut c = std::process::Command::new("ssh-keygen")
        .args(["-l", "-f", "/dev/stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    c.stdin.take()?.write_all(format!("{line}\n").as_bytes()).ok()?;
    let o = c.wait_with_output().ok()?;
    let t = String::from_utf8_lossy(&o.stdout);
    t.split_whitespace().nth(1).map(str::to_string)
}

/// The identity whose public half is the key stored in the workspace:
/// the explicit `MSKSC_IDENTITY_FILE` first, then every key under `~/.ssh`
/// and the msks config dir. `Ok(None)` when the workspace stored no key; an
/// error naming the expected fingerprint when none matches.
pub fn identity_for(stored: Option<&str>) -> Result<Option<String>> {
    let Some(stored) = stored.filter(|s| !s.trim().is_empty()) else {
        return Ok(identity_file());
    };
    let want = key_body(stored).context("the workspace's stored public key is malformed")?;
    let explicit = std::env::var("MSKSC_IDENTITY_FILE")
        .ok()
        .filter(|f| !f.is_empty());
    let matches = |p: &Path| {
        std::fs::read_to_string(pub_of(p))
            .ok()
            .and_then(|l| key_body(&l))
            .is_some_and(|b| b == want)
    };
    if let Some(f) = &explicit {
        // A named key without a .pub cannot be compared: trust the operator.
        if !pub_of(Path::new(f)).is_file() || matches(Path::new(f)) {
            return Ok(Some(f.clone()));
        }
    }
    let cands = all_candidates();
    if let Some(p) = cands.iter().find(|p| matches(p)) {
        return Ok(Some(p.to_string_lossy().into_owned()));
    }
    // The key may live only in ssh-agent: let ssh find it.
    let in_agent = std::env::var_os("SSH_AUTH_SOCK").is_some()
        && std::process::Command::new("ssh-add")
            .arg("-L")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .any(|l| key_body(l).is_some_and(|b| b == want))
            });
    // No key files at all: nothing to choose between, ssh's own defaults apply.
    if in_agent || (cands.is_empty() && explicit.is_none()) {
        return Ok(None);
    }
    bail!(
        "no ssh key here matches this workspace (it expects {}); looked in ~/.ssh, {} and MSKSC_IDENTITY_FILE. \
         Copy that key's private half to this machine, or recreate the workspace with your key",
        fingerprint(stored).unwrap_or_else(|| want.clone()),
        config_dir().map(|d| d.display().to_string()).unwrap_or_default()
    )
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
        // Matching by the stored public key.
        std::fs::create_dir_all(d.path().join(".ssh")).unwrap();
        let mk = |n: &str| {
            let k = d.path().join(".ssh").join(n);
            assert!(
                std::process::Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-C", n, "-f"])
                    .arg(&k)
                    .status()
                    .unwrap()
                    .success()
            );
            let pubk = std::fs::read_to_string(pub_of(&k)).unwrap();
            (k, pubk)
        };
        let (ka, _pa) = mk("id_ed25519");
        let (kb, pb) = mk("work_key");
        assert_eq!(
            identity_for(Some(&pb)).unwrap().as_deref(),
            Some(kb.to_str().unwrap())
        );
        let e = identity_for(Some("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtherOtherOtherOtherOtherOtherOtherOtherOtherOth x"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no ssh key here matches"), "{e}");
        assert_eq!(
            identity_for(None).unwrap().as_deref(),
            Some(ka.to_str().unwrap())
        );
        std::fs::remove_dir_all(d.path().join(".ssh")).unwrap();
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
