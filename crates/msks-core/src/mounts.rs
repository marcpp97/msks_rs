//! Host-mount vocabulary (original: `msks.spec.mounts`).
//!
//! A mount names a host path, the guest path it lands at and a mode.
//! This module owns the grammar, the row rules, the guest-side systemd
//! unit text and the seed block. No filesystem access here.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MODE_RO: &str = "ro";
pub const MODE_RW: &str = "rw";
pub const HOST_TAG_PREFIX: &str = "hs-";
const HOST_TAG_HEX: usize = 8;
const FORBIDDEN_GUEST_ROOTS: [&str; 4] = ["/proc", "/sys", "/dev", "/run"];
/// Exact guest paths a mount may not take: `/home` (the home volume) and the
/// default user's `$HOME` (made by the seed). Anything below them is fine.
pub const HOME_GUEST_EXACT: [&str; 2] = ["/home", "/home/msks"];
const UNIT_NAME_MAX: usize = 255;
pub const PER_BOOT_DIR: &str = "/var/lib/cloud/scripts/per-boot";
pub const PER_BOOT_INSTALLER: &str = "/var/lib/cloud/scripts/per-boot/50-msks-mounts";

/// One workspace mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub guest: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub host: String,
}

fn default_mode() -> String {
    MODE_RW.into()
}

impl MountSpec {
    pub fn readonly(&self) -> bool {
        self.mode == MODE_RO
    }
}

/// Why one mount does not attach at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountIssue {
    pub kind: String,
    pub mount: MountSpec,
    pub detail: String,
}

impl MountIssue {
    /// Event-stream name: `mount.<kind>`.
    pub fn event(&self) -> String {
        format!("mount.{}", self.kind)
    }

    pub fn payload(&self, workspace_id: &str) -> Value {
        serde_json::json!({
            "id": workspace_id,
            "host": self.mount.host,
            "guest": self.mount.guest,
            "mode": self.mount.mode,
            "detail": self.detail,
        })
    }

    /// The `mount_issues` row shape.
    pub fn row(&self) -> Value {
        serde_json::json!({
            "kind": self.kind,
            "host": self.mount.host,
            "guest": self.mount.guest,
            "mode": self.mount.mode,
            "detail": self.detail,
        })
    }
}

type Res<T> = std::result::Result<T, String>;

/// Lexical POSIX normalisation as `PurePosixPath` does: collapse
/// separators, drop `.` components and the trailing slash, keep `..`.
fn posix_norm(p: &str) -> String {
    let abs = p.starts_with('/');
    let parts: Vec<&str> = p
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if abs {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

fn components(p: &str) -> Vec<&str> {
    p.split('/').filter(|c| !c.is_empty()).collect()
}

pub fn canonical_guest(guest: &str) -> String {
    posix_norm(guest)
}

pub fn canonical_host_path(host: &str) -> Res<String> {
    if host.is_empty() {
        return Err("a share path must be a non-empty string".into());
    }
    if host.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err(format!(
            "share path {host:?} must not contain control characters"
        ));
    }
    if !host.starts_with('/') {
        return Err(format!("share path {host:?} must be absolute"));
    }
    let norm = posix_norm(host);
    if components(&norm).contains(&"..") {
        return Err(format!("share path {host:?} must not contain '..'"));
    }
    if components(&norm).is_empty() {
        return Err("a share root is one host tree, not the filesystem root".into());
    }
    Ok(norm)
}

/// The virtiofs tag: `hs-` + first 8 hex of sha256(host).
pub fn mount_tag(m: &MountSpec) -> String {
    let d = hex::encode(Sha256::digest(m.host.as_bytes()));
    format!("{HOST_TAG_PREFIX}{}", &d[..HOST_TAG_HEX])
}

/// Decode a row's mounts value: JSON text or an already-decoded list.
/// Entries of the retired named form (`share` and no `host`) drop.
pub fn parse_mounts(raw: &Value) -> Res<Vec<MountSpec>> {
    let decoded;
    let entries: &Value = match raw {
        Value::String(s) => {
            decoded = serde_json::from_str::<Value>(s)
                .map_err(|_| "mounts must be a JSON array".to_string())?;
            &decoded
        }
        other => other,
    };
    match entries {
        Value::Null => Ok(vec![]),
        Value::Array(a) => a
            .iter()
            .filter(|e| {
                !e.as_object()
                    .is_some_and(|o| o.contains_key("share") && !o.contains_key("host"))
            })
            .map(mount_entry)
            .collect(),
        _ => Err("mounts must be a JSON array".into()),
    }
}

fn mount_entry(entry: &Value) -> Res<MountSpec> {
    let obj = entry.as_object().ok_or_else(|| {
        format!(
            "mounts entries must be mappings, got {}",
            match entry {
                Value::Null => "NoneType",
                Value::Bool(_) => "bool",
                Value::Number(_) => "number",
                Value::String(_) => "str",
                Value::Array(_) => "list",
                Value::Object(_) => "dict",
            }
        )
    })?;
    let mut unknown: Vec<&String> = obj
        .keys()
        .filter(|k| !["guest", "mode", "host"].contains(&k.as_str()))
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return Err(format!("mounts entry has unknown keys: {unknown:?}"));
    }
    let text = |key: &str| -> Option<&str> {
        obj.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let guest = text("guest").ok_or("mounts entry needs a guest")?;
    let host = text("host").ok_or("a host-form mounts entry needs a host path")?;
    let mode = match obj.get("mode") {
        None => MODE_RW.to_string(),
        Some(Value::String(s)) if s == MODE_RO || s == MODE_RW => s.clone(),
        Some(other) => {
            let shown = match other {
                Value::String(s) => format!("'{s}'"),
                v => v.to_string(),
            };
            return Err(format!(
                "mount mode must be one of ['ro', 'rw'], got {shown}"
            ));
        }
    };
    Ok(MountSpec {
        guest: canonical_guest(guest),
        host: canonical_host_path(host)?,
        mode,
    })
}

/// The row's JSON text; `None` for no mounts.
pub fn dump_mounts(mounts: &[MountSpec]) -> Option<String> {
    if mounts.is_empty() {
        None
    } else {
        Some(serde_json::to_string(mounts).expect("mounts serialise"))
    }
}

/// Row-level rules: guests mountable and disjoint, each host once.
pub fn validate_mounts(mounts: &[MountSpec]) -> Res<()> {
    let mut seen_tags: Vec<(String, &MountSpec)> = vec![];
    let mut seen_guests: Vec<&MountSpec> = vec![];
    for m in mounts {
        check_guest_path(m)?;
        let tag = mount_tag(m);
        if let Some((_, prior)) = seen_tags.iter().find(|(t, _)| *t == tag) {
            return Err(format!(
                "{:?} is mounted twice ({:?} shares its device name {:?}); \
                 what a mount serves appears once per workspace",
                m.host, prior.host, tag
            ));
        }
        seen_tags.push((tag, m));
        for prior in &seen_guests {
            check_shadowing(prior, m)?;
        }
        seen_guests.push(m);
    }
    Ok(())
}

fn check_guest_path(m: &MountSpec) -> Res<()> {
    let g = &m.guest;
    if !g.starts_with('/') {
        return Err(format!("guest path {g:?} must be absolute"));
    }
    let parts = components(g);
    if parts.contains(&"..") {
        return Err(format!("guest path {g:?} must not contain '..'"));
    }
    if g == "/" || parts.is_empty() {
        return Err(format!(
            "guest path {g:?} is the filesystem root; a mount lands below it"
        ));
    }
    if !g.chars().all(|c| (' '..='~').contains(&c)) {
        return Err(format!("guest path {g:?} must be printable ASCII"));
    }
    if mount_unit_name(m).len() > UNIT_NAME_MAX {
        return Err(format!(
            "guest path {g:?} escapes to a unit name longer than {UNIT_NAME_MAX} bytes"
        ));
    }
    let roots: Vec<(String, String)> = FORBIDDEN_GUEST_ROOTS
        .iter()
        .map(|r| (r.to_string(), format!("at or under {r}")))
        .collect();
    if let Some(h) = HOME_GUEST_EXACT.iter().find(|h| parts == components(h)) {
        return Err(format!(
            "guest path {g:?} is {h}, which the guest reserves (the home volume / the user's home); mount a directory below it"
        ));
    }
    for (root, why) in roots {
        let base = components(&root);
        if parts.len() >= base.len() && parts[..base.len()] == base[..] {
            return Err(format!("guest path {g:?} sits {why}"));
        }
    }
    Ok(())
}

fn check_shadowing(prior: &MountSpec, m: &MountSpec) -> Res<()> {
    if prior.guest == m.guest {
        return Err(format!(
            "guest path {:?} is mounted twice ({:?} and {:?})",
            m.guest, prior.host, m.host
        ));
    }
    let a = components(&prior.guest);
    let b = components(&m.guest);
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    if long[..short.len()] == short[..] {
        return Err(format!(
            "guest path {:?} shadows {:?} ({:?} and {:?})",
            m.guest, prior.guest, m.host, prior.host
        ));
    }
    Ok(())
}

/// `systemd-escape -p` spelling of a guest path.
pub fn systemd_escape_path(guest: &str) -> String {
    let mut out = String::new();
    for &b in guest.trim_start_matches('/').as_bytes() {
        let c = b as char;
        if c == '/' {
            out.push('-');
        } else if c == '.' && out.is_empty() {
            out.push_str("\\x2e");
        } else if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':') {
            out.push(c);
        } else {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

pub fn mount_unit_name(m: &MountSpec) -> String {
    format!("{}.mount", systemd_escape_path(&m.guest))
}

fn mount_parent(guest: &str) -> String {
    let parent = guest.rsplit_once('/').map_or("", |(p, _)| p);
    if parent.is_empty() {
        "/".into()
    } else {
        parent.into()
    }
}

/// One share's systemd mount unit.
pub fn mount_unit(m: &MountSpec) -> String {
    let options = if m.mode == MODE_RW {
        ""
    } else {
        "Options=ro\n"
    };
    format!(
        "# msks mount unit (#620): the seed writes and prunes this\n\
         # file; change the workspace's mounts, not the unit.\n\
         [Unit]\n\
         Description=msks share {} at {}\n\
         RequiresMountsFor={}\n\
         [Mount]\n\
         What={}\n\
         Where={}\n\
         Type=virtiofs\n\
         {}\
         [Install]\n\
         WantedBy=multi-user.target\n",
        m.host,
        m.guest,
        mount_parent(&m.guest),
        mount_tag(m),
        m.guest,
        options
    )
}

/// sha256 over the sorted `tag:guest:mode` lines; empty for no mounts.
pub fn mounts_fingerprint(mounts: &[MountSpec]) -> String {
    if mounts.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = mounts
        .iter()
        .map(|m| format!("{}:{}:{}", mount_tag(m), m.guest, m.mode))
        .collect();
    lines.sort();
    hex::encode(Sha256::digest(lines.join("\n").as_bytes()))
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn per_boot_installer() -> String {
    "#!/bin/sh\n\
     # msks (#620): reinstall the seed's mount units each boot.\n\
     set -eu\n\
     command -v systemctl >/dev/null 2>&1 || exit 0\n\
     install -d -m 0755 /run/systemd/system\n\
     for u in /etc/msks/mount-units/*.mount; do\n\
     \x20 [ -e \"$u\" ] || continue\n\
     \x20 cp \"$u\" /run/systemd/system/\n\
     done\n\
     systemctl daemon-reload 2>/dev/null || true\n\
     for u in /etc/msks/mount-units/*.mount; do\n\
     \x20 [ -e \"$u\" ] || continue\n\
     \x20 systemctl start \"${u##*/}\" 2>/dev/null || true\n\
     done\n\
     if [ -n \"$(ls /etc/msks/mount-units/*.mount 2>/dev/null)\" ]; then\n\
     \x20 modprobe virtiofs 2>/dev/null || true\n\
     \x20 grep -qw virtiofs /proc/filesystems || echo \
     'msks: this image does not ship virtio_fs; the workspace shares cannot mount' >&2\n\
     fi\n"
        .to_string()
}

/// Per-boot mounter for guests without systemd (the Alpine images): reads
/// `/etc/msks/mounts.list` (`tag<TAB>mode<TAB>guest path`) and mounts each
/// virtiofs share that is not mounted yet.
pub fn plain_mount_script() -> String {
    "#!/bin/sh\n\
     # msks: mount the workspace's host shares (guests without systemd).\n\
     [ -r /etc/msks/mounts.list ] || exit 0\n\
     while IFS='\t' read -r tag mode guest; do\n\
     \x20 [ -n \"$tag\" ] || continue\n\
     \x20 mountpoint -q \"$guest\" 2>/dev/null && continue\n\
     \x20 mkdir -p \"$guest\"\n\
     \x20 o=rw; [ \"$mode\" = ro ] && o=ro\n\
     \x20 mount -t virtiofs -o \"$o\" \"$tag\" \"$guest\" \\\n\
     \x20   || echo \"msks: could not mount the share $tag at $guest (virtiofs missing in the kernel?)\" >&2\n\
     done < /etc/msks/mounts.list\n"
        .to_string()
}

/// The seed script's mounts half. The empty set is a real payload:
/// the prune-only block removes the last mount's units.
pub fn mounts_seed_block(mounts: &[MountSpec]) -> String {
    let manifest: String = mounts
        .iter()
        .map(|m| format!("{}\n", mount_unit_name(m)))
        .collect();
    let writes: String = mounts
        .iter()
        .map(|m| {
            format!(
                "install -d -m 0755 {} 2>/dev/null \
                 || echo 'msks: could not make a mount point' >&2\n\
                 cat > '/etc/msks/mount-units/{}' <<'MSEOF'\n{}MSEOF\n",
                sh_quote(&m.guest),
                mount_unit_name(m),
                mount_unit(m)
            )
        })
        .collect();
    let list: String = mounts
        .iter()
        .map(|m| format!("{}\t{}\t{}\n", mount_tag(m), m.mode, m.guest))
        .collect();
    format!(
        "if command -v systemctl >/dev/null 2>&1; then\n\
         install -d -m 0755 /etc/msks /etc/msks/mount-units {PER_BOOT_DIR}\n\
         cat > /etc/msks/mount.units <<'MSEOF'\n\
         {manifest}MSEOF\n\
         {writes}\
         for u in /etc/msks/mount-units/*.mount; do\n\
         \x20 [ -e \"$u\" ] || continue\n\
         \x20 grep -qxF \"${{u##*/}}\" /etc/msks/mount.units && continue\n\
         \x20 systemctl stop \"${{u##*/}}\" 2>/dev/null || true\n\
         \x20 rm -f \"$u\" \"/run/systemd/system/${{u##*/}}\"\n\
         done\n\
         cat > '{PER_BOOT_INSTALLER}' <<'MSEOF'\n\
         {installer}MSEOF\n\
         chmod 0755 '{PER_BOOT_INSTALLER}'\n\
         sh '{PER_BOOT_INSTALLER}'\n\
         else\n\
         install -d -m 0755 /etc/msks {PER_BOOT_DIR}\n\
         cat > /etc/msks/mounts.list <<'MSEOF'\n\
         {list}MSEOF\n\
         cat > '{PER_BOOT_INSTALLER}' <<'MSEOF'\n\
         {plain}MSEOF\n\
         chmod 0755 '{PER_BOOT_INSTALLER}'\n\
         sh '{PER_BOOT_INSTALLER}'\n\
         fi\n",
        installer = per_boot_installer(),
        list = list,
        plain = plain_mount_script()
    )
}

/// Host paths a share may never cover (or contain): the daemon's own state
/// and sockets, the kernel's pseudo filesystems and the filesystem root.
const DENIED_HOST: [&str; 6] = ["/proc", "/sys", "/dev", "/run/msks", "/var/lib/msksd", "/etc/msks"];

/// Host-share gate (identity mode). The share path is resolved, and must be
/// openable as a directory, with the *owner's* rights (`resolve`), so no
/// allow-list is needed by default: the owner can only share what they can
/// already read. `roots`, when the administrator sets any
/// (`MSKSD_MOUNT_HOST_ROOTS`), restricts shares to those trees. Dangerous
/// system paths (`/`, `/proc`, `/sys`, `/dev`, the daemon's state dir and
/// sockets) are refused either way, and so is any directory that contains one.
pub fn check_host_share(roots: &[String], host: &str) -> Res<std::path::PathBuf> {
    check_host_share_with(roots, host, &|p| {
        std::fs::canonicalize(p).map_err(|e| e.to_string())
    })
}

/// How a path is resolved: with the daemon's own rights, or as the
/// workspace's owner (the daemon user often cannot enter the owner's home).
pub type Resolver<'a> = &'a dyn Fn(&str) -> Res<std::path::PathBuf>;

/// `check_host_share` with an explicit resolver for the share path and roots.
pub fn check_host_share_with(
    roots: &[String],
    host: &str,
    resolve: Resolver,
) -> Res<std::path::PathBuf> {
    check_host_share_denying(roots, &[], host, resolve)
}

/// As `check_host_share_with`, also refusing `extra_denied` (the daemon's state dir).
pub fn check_host_share_denying(
    roots: &[String],
    extra_denied: &[String],
    host: &str,
    resolve: Resolver,
) -> Res<std::path::PathBuf> {
    let canon = canonical_host_path(host)?;
    let real = resolve(&canon).map_err(|e| format!("host path {canon:?} cannot be used: {e}"))?;
    if real == std::path::Path::new("/") {
        return Err("host path \"/\" cannot be shared: it is the whole filesystem".into());
    }
    for d in DENIED_HOST.iter().map(|d| d.to_string()).chain(extra_denied.iter().cloned()) {
        let d = std::fs::canonicalize(&d).unwrap_or_else(|_| std::path::PathBuf::from(&d));
        if real.starts_with(&d) || d.starts_with(&real) {
            return Err(format!(
                "host path {host:?} cannot be shared: it is, contains or sits under {} (the daemon's or the system's own files)",
                d.display()
            ));
        }
    }
    if !roots.is_empty() {
        let allowed = roots
            .iter()
            .any(|r| resolve(r).map(|rr| real.starts_with(&rr)).unwrap_or(false));
        if !allowed {
            return Err(format!(
                "host path {host:?} is outside the allowed host-share roots (set by the \
                 administrator in MSKSD_MOUNT_HOST_ROOTS)"
            ));
        }
    }
    Ok(real)
}

/// A row's mounts split into the attachable and the skipped.
#[derive(Debug, Clone, Default)]
pub struct MountPlan {
    pub attach: Vec<MountSpec>,
    pub issues: Vec<MountIssue>,
}

/// Re-run the host gates on every read and start. A workspace owned by
/// another uid than the daemon's skips every mount unless the
/// `virtiofsd-as` helper is installed (`helper`): that lane execs the share's
/// virtiofsd as the owner.
pub fn plan_mounts(
    roots: &[String],
    mounts: &[MountSpec],
    owner_uid: u32,
    daemon_uid: u32,
    helper: bool,
) -> MountPlan {
    plan_mounts_with(
        roots,
        mounts,
        owner_uid,
        daemon_uid,
        helper,
        &|p| std::fs::canonicalize(p).map_err(|e| e.to_string()),
        &[],
    )
}

/// `plan_mounts` resolving paths through `resolve` (the owner's view).
pub fn plan_mounts_with(
    roots: &[String],
    mounts: &[MountSpec],
    owner_uid: u32,
    daemon_uid: u32,
    helper: bool,
    resolve: Resolver,
    denied: &[String],
) -> MountPlan {
    let mut plan = MountPlan::default();
    for m in mounts {
        let verdict = if owner_uid != daemon_uid && !helper {
            Err(format!(
                "the workspace is owned by uid {owner_uid}, not the daemon's uid \
                 {daemon_uid}; shares for another owner need the virtiofsd-as helper, \
                 which is not installed"
            ))
        } else {
            check_host_share_denying(roots, denied, &m.host, resolve).map(|_| ())
        };
        match verdict {
            Ok(()) => plan.attach.push(m.clone()),
            Err(detail) => plan.issues.push(MountIssue {
                kind: "skipped".into(),
                mount: m.clone(),
                detail,
            }),
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(host: &str, guest: &str, mode: &str) -> MountSpec {
        MountSpec {
            host: host.into(),
            guest: guest.into(),
            mode: mode.into(),
        }
    }

    #[test]
    fn tag_is_hs_plus_sha_prefix() {
        // sha256("abc") starts ba7816bf
        assert_eq!(mount_tag(&m("abc", "/x", "rw")), "hs-ba7816bf");
    }

    #[test]
    fn canonical_paths() {
        assert_eq!(canonical_guest("//a//b/./c/"), "/a/b/c");
        assert_eq!(canonical_guest("/a/../b"), "/a/../b");
        assert_eq!(canonical_host_path("/srv//x/").unwrap(), "/srv/x");
        assert!(canonical_host_path("/").is_err());
        assert!(canonical_host_path("rel").is_err());
        assert!(canonical_host_path("/a/../b").is_err());
        assert!(canonical_host_path("/a\nb").is_err());
    }

    #[test]
    fn parse_and_defaults() {
        let v = json!([{"host": "/srv/a", "guest": "/mnt/a"}]);
        let got = parse_mounts(&v).unwrap();
        assert_eq!(got, vec![m("/srv/a", "/mnt/a", "rw")]);
        let text = Value::String(dump_mounts(&got).unwrap());
        assert_eq!(parse_mounts(&text).unwrap(), got);
        assert_eq!(dump_mounts(&[]), None);
        assert!(parse_mounts(&Value::Null).unwrap().is_empty());
    }

    #[test]
    fn parse_errors_and_retired_form() {
        let retired = json!([{"share": "x", "guest": "/mnt/a"}]);
        assert!(parse_mounts(&retired).unwrap().is_empty());
        let typo = json!([{"host": "/a", "guest": "/mnt/a", "bogus": 1}]);
        assert!(parse_mounts(&typo).unwrap_err().contains("unknown keys"));
        let bad = json!([{"host": "/a", "guest": "/mnt/a", "mode": "x"}]);
        assert!(parse_mounts(&bad).unwrap_err().contains("mount mode"));
        assert!(parse_mounts(&json!("nope")).is_err());
        assert!(parse_mounts(&json!({"a": 1})).is_err());
    }

    #[test]
    fn guest_rules() {
        for bad in ["rel", "/", "/proc/x", "/home", "/home/msks", "/run", "/a/../b"] {
            assert!(validate_mounts(&[m("/srv/a", bad, "rw")]).is_err(), "{bad}");
        }
        assert!(validate_mounts(&[m("/srv/a", "/proc2", "rw")]).is_ok());
        for ok in ["/home/marc/proj", "/home/a", "/home/msks/proj", "/homework"] {
            assert!(validate_mounts(&[m("/srv/a", ok, "rw")]).is_ok(), "{ok}");
        }
        assert!(validate_mounts(&[m("/srv/a", "/mnt/p\u{e9}", "rw")]).is_err());
    }

    #[test]
    fn disjoint_and_once() {
        assert!(validate_mounts(&[m("/a", "/mnt/x", "rw"), m("/b", "/mnt/x", "rw")]).is_err());
        assert!(validate_mounts(&[m("/a", "/mnt/x", "rw"), m("/b", "/mnt/x/y", "rw")]).is_err());
        assert!(validate_mounts(&[m("/a", "/mnt/x/y", "rw"), m("/b", "/mnt/x", "rw")]).is_err());
        assert!(validate_mounts(&[m("/a", "/mnt/x", "rw"), m("/a", "/mnt/y", "rw")]).is_err());
        assert!(validate_mounts(&[m("/a", "/mnt/x", "rw"), m("/b", "/mnt/xy", "ro")]).is_ok());
    }

    #[test]
    fn unit_escape() {
        assert_eq!(systemd_escape_path("/mnt/data"), "mnt-data");
        assert_eq!(systemd_escape_path("/mnt/.cfg"), "mnt-.cfg");
        assert_eq!(systemd_escape_path("/.cfg"), "\\x2ecfg");
        assert_eq!(systemd_escape_path("/mnt/a b"), "mnt-a\\x20b");
        assert_eq!(systemd_escape_path("/mnt/a-b"), "mnt-a\\x2db");
        assert_eq!(
            mount_unit_name(&m("/a", "/mnt/data", "rw")),
            "mnt-data.mount"
        );
    }

    #[test]
    fn unit_text() {
        let u = mount_unit(&m("/srv/a", "/mnt/a", "ro"));
        assert!(u.contains("Options=ro\n"));
        assert!(u.contains("Where=/mnt/a\n"));
        assert!(u.contains("RequiresMountsFor=/mnt\n"));
        assert!(u.contains("Type=virtiofs\n"));
        assert!(!mount_unit(&m("/srv/a", "/mnt/a", "rw")).contains("Options"));
        assert_eq!(mount_parent("/top"), "/");
    }

    #[test]
    fn fingerprint_is_order_independent() {
        let a = m("/a", "/mnt/a", "rw");
        let b = m("/b", "/mnt/b", "ro");
        assert_eq!(
            mounts_fingerprint(&[a.clone(), b.clone()]),
            mounts_fingerprint(&[b, a])
        );
        assert_eq!(mounts_fingerprint(&[]), "");
    }

    #[test]
    fn seed_block_shapes() {
        let empty = mounts_seed_block(&[]);
        assert!(empty.contains("cat > /etc/msks/mount.units <<'MSEOF'\nMSEOF\n"));
        assert!(empty.contains("rm -f \"$u\""));
        let one = mounts_seed_block(&[m("/srv/a", "/mnt/a", "rw")]);
        assert!(one.contains("mnt-a.mount\nMSEOF\n"));
        assert!(one.contains("install -d -m 0755 '/mnt/a'"));
        assert!(one.contains("What=hs-"));
        assert!(one.contains("${u##*/}"));
        // No systemd: the list and the plain mounter, not a refusal.
        assert!(one.contains("cat > /etc/msks/mounts.list <<'MSEOF'\nhs-"));
        assert!(one.contains("\t/mnt/a\nMSEOF\n"));
        assert!(one.contains("mount -t virtiofs"));
        assert!(!one.contains("need systemd"));
        assert!(empty.contains("cat > /etc/msks/mounts.list <<'MSEOF'\nMSEOF\n"));
    }

    #[test]
    fn plan_splits_attachable_from_skipped() {
        let dir = std::env::temp_dir().join(format!("msks-plan-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ok")).unwrap();
        let roots = vec![dir.to_string_lossy().into_owned()];
        let good = m(dir.join("ok").to_str().unwrap(), "/mnt/ok", "rw");
        let bad = m("/nonexistent-msks-dir", "/mnt/bad", "ro");
        let plan = plan_mounts(&roots, &[good.clone(), bad.clone()], 1000, 1000, false);
        assert_eq!(plan.attach, vec![good.clone()]);
        assert_eq!(plan.issues.len(), 1);
        assert_eq!(plan.issues[0].event(), "mount.skipped");
        assert_eq!(plan.issues[0].row()["guest"], "/mnt/bad");
        let other = plan_mounts(&roots, std::slice::from_ref(&good), 5000, 1000, false);
        assert!(other.attach.is_empty());
        assert!(other.issues[0].detail.contains("virtiofsd-as"));
        // With the helper installed the other owner's share attaches.
        let helped = plan_mounts(&roots, std::slice::from_ref(&good), 5000, 1000, true);
        assert_eq!(helped.attach, vec![good.clone()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn host_gate() {
        let dir = std::env::temp_dir().join(format!("msks-mnt-{}", std::process::id()));
        let root = dir.join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let roots = vec![root.to_string_lossy().into_owned()];
        assert!(check_host_share(&roots, root.join("sub").to_str().unwrap()).is_ok());
        assert!(check_host_share(&roots, root.to_str().unwrap()).is_ok());
        let out = check_host_share(&roots, dir.join("other").to_str().unwrap());
        assert!(
            out.unwrap_err()
                .contains("outside the allowed host-share roots")
        );
        assert!(check_host_share(&roots, root.join("nope").to_str().unwrap()).is_err());
        // No roots configured: any directory the owner can open is allowed...
        assert!(check_host_share(&[], root.to_str().unwrap()).is_ok());
        assert!(check_host_share(&[], root.join("nope").to_str().unwrap()).is_err());
        // ...except the system's and the daemon's own paths, or a parent of them.
        for bad in ["/", "/proc", "/proc/1", "/sys", "/dev", "/dev/shm", "/run", "/run/msks", "/var/lib/msksd", "/var/lib/msksd/vms", "/etc/msks"] {
            let r = check_host_share(&[], bad);
            assert!(r.is_err(), "{bad} was allowed");
        }
        let state = root.join("state").to_string_lossy().into_owned();
        std::fs::create_dir_all(root.join("state/vms")).unwrap();
        let denied = vec![state];
        let ok = |p: &str| {
            check_host_share_denying(&[], &denied, p, &|p| {
                std::fs::canonicalize(p).map_err(|e| e.to_string())
            })
        };
        assert!(ok(root.join("sub").to_str().unwrap()).is_ok());
        assert!(ok(root.join("state/vms").to_str().unwrap()).is_err());
        assert!(ok(root.to_str().unwrap()).is_err(), "a parent of the state dir");
        // a symlink escaping the root is refused
        std::os::unix::fs::symlink(dir.join("other"), root.join("link")).unwrap();
        assert!(check_host_share(&roots, root.join("link").to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
