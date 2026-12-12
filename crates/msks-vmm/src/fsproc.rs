//! One virtiofsd per host share (original: `msks.microvm.fsdaemons`).
//!
//! The daemon binds `fs-<tag>.sock` and hands the listening fd to
//! virtiofsd (`--fd`); cloud-hypervisor connects to the same socket. A
//! pidfile `fs-<tag>.pid` lets a restarted msksd find and stop them.
//! A workspace owned by the daemon's own uid execs virtiofsd directly; any
//! other owner goes through the setuid `virtiofsd-as` helper (crate
//! `virtiofsd-as`), which drops to the owner's uid and execs the one fixed
//! virtiofsd path.

use msks_core::mounts::{MountSpec, check_host_share_denying, mount_tag};
use msks_core::settings::VmmSettings;
use msks_core::{MicrovmError, Result};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

use crate::procs;

/// virtiofsd older than this lacks the flags the arguments below use.
const MIN_VERSION: (u32, u32) = (1, 13);
const ANY_ID: u64 = 4_294_967_295;
const XATTRMAP: &str = ":bad:client:security.capability:::map::user.virtiofs.:";

pub fn socket_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("fs-{tag}.sock"))
}
fn pid_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("fs-{tag}.pid"))
}
fn log_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("fs-{tag}.log"))
}

/// The guest account whose uid the share is squashed onto.
pub fn guest_uid(login_user: Option<&str>) -> u32 {
    match login_user {
        None | Some("") | Some("root") | Some("msks") => 1000,
        Some(_) => 1001,
    }
}

/// `major.minor` out of `virtiofsd --version` output.
pub fn parse_version(out: &str) -> Option<(u32, u32)> {
    out.split_whitespace().find_map(|w| {
        let w = w.trim_start_matches('v');
        let mut it = w.split('.');
        let major = it.next()?.parse().ok()?;
        let minor = it.next()?.parse().ok()?;
        Some((major, minor))
    })
}

pub async fn check_version(settings: &VmmSettings) -> Result<()> {
    let out = Command::new(&settings.virtiofsd)
        .arg("--version")
        .output()
        .await
        .map_err(|e| {
            MicrovmError::failed(format!(
                "virtiofsd ({}) cannot run: {e}; install virtiofsd >= 1.13.0 for host shares",
                settings.virtiofsd
            ))
        })?;
    let text = String::from_utf8_lossy(&out.stdout);
    match parse_version(&text) {
        Some(v) if v >= MIN_VERSION => Ok(()),
        _ => Err(MicrovmError::failed(format!(
            "virtiofsd reports {:?}; host shares need virtiofsd >= 1.13.0",
            text.trim()
        ))),
    }
}

/// The `--sandbox` mode: the configured one when valid, else the original's
/// rule (namespace for root, none otherwise). `chroot` needs only
/// CAP_SYS_CHROOT, which containers usually keep, unlike `namespace`.
pub fn sandbox_for(configured: &str, root: bool) -> &'static str {
    match configured {
        "namespace" => "namespace",
        "chroot" => "chroot",
        "none" => "none",
        _ if root => "namespace",
        _ => "none",
    }
}

/// The virtiofsd argv (without the binary and `--fd`).
pub fn share_args(
    shared_dir: &Path,
    tag: &str,
    readonly: bool,
    uid: u32,
    gid: u32,
    guest_uid: u32,
    sandbox: &str,
) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "--shared-dir".into(),
        shared_dir.to_string_lossy().into_owned(),
        "--tag".into(),
        tag.into(),
        "--sandbox".into(),
        sandbox.into(),
        "--cache".into(),
        "never".into(),
    ];
    for (flag, host_id) in [("--translate-uid", uid), ("--translate-gid", gid)] {
        a.push(flag.into());
        a.push(format!("squash-guest:0:{host_id}:{ANY_ID}"));
        a.push(flag.into());
        a.push(format!("squash-host:0:{guest_uid}:{ANY_ID}"));
    }
    a.push("--xattrmap".into());
    a.push(XATTRMAP.into());
    if readonly {
        a.push("--readonly".into());
    }
    a
}

const HELPER_NAMES: [&str; 2] = ["virtiofsd-as", "msks-virtiofsd-as"];
const HELPER_LOCATION: &str = "/usr/local/libexec/msks/virtiofsd-as";

fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| is_executable_file(p))
}

/// The owner-exec helper: a name with a slash is used as named; a bare name
/// takes the first of the PATH names, then the setup tools' install location.
pub fn resolve_helper(name: &str) -> Option<String> {
    if name.contains('/') {
        return Some(name.into());
    }
    // The setup-installed copy is setuid root; a plain copy on PATH (from a
    // package or install.sh) is not, and would refuse at run time. Prefer a
    // setuid one, then any executable.
    let mut cands: Vec<PathBuf> = vec![PathBuf::from(HELPER_LOCATION)];
    cands.extend(HELPER_NAMES.iter().filter_map(|n| on_path(n)));
    cands.retain(|p| is_executable_file(p));
    let setuid = |p: &PathBuf| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o4000 != 0)
    };
    cands
        .iter()
        .find(|p| setuid(p))
        .or_else(|| cands.first())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Whether an account with this uid still exists.
fn owner_exists(uid: u32) -> bool {
    // SAFETY: getpwuid only reads the passwd database.
    !unsafe { libc::getpwuid(uid) }.is_null()
}

/// The helper to exec through for this owner; `None` is the direct lane.
/// Refuses by name when the owner is gone, no helper is installed, or the
/// helper would exec a virtiofsd other than the one the daemon resolved.
pub fn helper_for(settings: &VmmSettings, owner: u32, daemon: u32) -> Result<Option<String>> {
    if owner == daemon {
        return Ok(None);
    }
    if !owner_exists(owner) {
        return Err(MicrovmError::failed(format!(
            "cannot exec a share for a dead owner: uid {owner} has no account"
        )));
    }
    let Some(helper) = resolve_helper(&settings.virtiofsd_as) else {
        return Err(MicrovmError::failed(format!(
            "no owner-exec helper found ({}); shares for another owner need the \
             setuid virtiofsd-as installed (msksd setup puts it in {HELPER_LOCATION})",
            settings.virtiofsd_as
        )));
    };
    let target = std::process::Command::new(&helper)
        .arg("--print-target")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| MicrovmError::failed(format!("{helper} does not answer --print-target")))?;
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    if real(&target) != real(&settings.virtiofsd) {
        return Err(MicrovmError::failed(format!(
            "the helper {helper} execs {target} but the daemon resolved {}; \
             rebuild the helper against that virtiofsd or point MSKSD_VIRTIOFSD at {target}",
            settings.virtiofsd
        )));
    }
    Ok(Some(helper))
}

/// `helper <uid> --fd <n> -- <virtiofsd argv…>`: the helper's whole contract.
pub fn helper_argv(uid: u32, fd: i32, args: Vec<String>) -> Vec<String> {
    let mut v = vec![
        uid.to_string(),
        "--fd".into(),
        fd.to_string(),
        "--".into(),
        "--fd".into(),
        fd.to_string(),
    ];
    v.extend(args);
    v
}

/// Resolves a host path with the workspace owner's rights: directly when the
/// owner is the daemon's uid, else through `virtiofsd-as --realpath` (the
/// daemon user usually cannot enter the owner's home, mode 0700).
pub fn owner_resolver(
    settings: &VmmSettings,
    owner: u32,
) -> impl Fn(&str) -> std::result::Result<PathBuf, String> {
    // SAFETY: plain id query.
    let daemon = unsafe { libc::geteuid() };
    let helper = if owner == daemon {
        None
    } else {
        resolve_helper(&settings.virtiofsd_as)
    };
    move |p: &str| {
        let Some(h) = &helper else {
            return std::fs::canonicalize(p).map_err(|e| e.to_string());
        };
        let out = std::process::Command::new(h)
            .args(["--realpath", &owner.to_string(), "--", p])
            .output()
            .map_err(|e| format!("cannot run {h}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "{h} failed: {} (an old helper has no --realpath: reinstall it with `sudo msksd setup`)",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().next().unwrap_or("");
        match line.split_once('\t') {
            Some(("OK", r)) => Ok(PathBuf::from(r)),
            Some(("ERR", e)) => Err(format!("{e} (as uid {owner})")),
            _ => Err(format!("{h} gave no answer")),
        }
    }
}

/// Start the virtiofsd for one mount; returns the socket path. `owner_uid` is
/// the workspace's owner: the daemon's own uid execs directly, any other goes
/// through the helper.
pub async fn start_share(
    settings: &VmmSettings,
    dir: &Path,
    mount: &MountSpec,
    guest_uid: u32,
    owner_uid: u32,
) -> Result<PathBuf> {
    let resolve = owner_resolver(settings, owner_uid);
    let real = check_host_share_denying(
        &settings.mount_host_roots,
        &[settings.state_dir.to_string_lossy().into_owned()],
        &mount.host,
        &resolve,
    )
    .map_err(MicrovmError::failed)?;
    let tag = mount_tag(mount);
    let sock = socket_path(dir, &tag);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)
        .map_err(|e| MicrovmError::failed(format!("cannot bind {}: {e}", sock.display())))?;
    let fd = listener.as_raw_fd();
    // SAFETY: plain id queries.
    let (euid, egid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let helper = match helper_for(settings, owner_uid, euid) {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&sock);
            return Err(e);
        }
    };
    // The helper lane runs as the owner (gid = uid, user-private groups).
    let (uid, gid) = if helper.is_some() {
        (owner_uid, owner_uid)
    } else {
        (euid, egid)
    };
    let sandbox = sandbox_for(&settings.virtiofsd_sandbox, uid == 0);
    let args = share_args(&real, &tag, mount.readonly(), uid, gid, guest_uid, sandbox);
    let mut cmd;
    if let Some(h) = &helper {
        cmd = Command::new(h);
        cmd.args(helper_argv(owner_uid, fd, args));
    } else {
        cmd = Command::new(&settings.virtiofsd);
        cmd.arg("--fd").arg(fd.to_string());
        cmd.args(args);
    }
    let log = std::fs::File::create(log_path(dir, &tag))?;
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid and fcntl are async-signal-safe; the listener fd is
    // CLOEXEC by default and must survive the exec.
    unsafe {
        cmd.as_std_mut().pre_exec(move || {
            libc::setsid();
            libc::fcntl(fd, libc::F_SETFD, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_file(&sock);
        MicrovmError::failed(format!("cannot start virtiofsd: {e}"))
    })?;
    drop(listener);
    // A bad flag makes virtiofsd exit at once: catch it here, not at boot.
    tokio::time::sleep(Duration::from_millis(150)).await;
    if let Some(status) = child.try_wait()? {
        let _ = std::fs::remove_file(&sock);
        let tail = std::fs::read_to_string(log_path(dir, &tag)).unwrap_or_default();
        return Err(MicrovmError::failed(format!(
            "virtiofsd for {} exited with {status}: {}",
            mount.host,
            tail.trim()
        )));
    }
    if let Some(pid) = child.id() {
        std::fs::write(pid_path(dir, &tag), pid.to_string())?;
    }
    Ok(sock)
}

fn is_share_process(pid: u32, tag: &str) -> bool {
    procs::read_cmdline(pid).is_some_and(|c| {
        let fields: Vec<&[u8]> = c.split(|b| *b == 0).collect();
        fields
            .windows(2)
            .any(|w| w[0] == b"--tag" && w[1] == tag.as_bytes())
    })
}

/// Stop every share daemon of one VM dir and clear its sockets.
pub async fn stop_shares(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    files.sort();
    for p in files {
        let Some(name) = p.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        let Some(tag) = name
            .strip_prefix("fs-")
            .and_then(|r| r.strip_suffix(".pid"))
        else {
            continue;
        };
        if let Some(pid) = std::fs::read_to_string(&p)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
            && is_share_process(pid, tag)
        {
            procs::signal(pid, libc::SIGTERM);
            let end = Instant::now() + Duration::from_secs(3);
            while procs::pid_exists(pid) && !procs::is_zombie(pid) && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if procs::pid_exists(pid) && !procs::is_zombie(pid) {
                procs::signal(pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(socket_path(dir, tag));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use msks_core::mounts::check_host_share_with;

    #[test]
    fn versions_parse() {
        assert_eq!(parse_version("virtiofsd 1.13.0\n"), Some((1, 13)));
        assert_eq!(parse_version("virtiofsd 1.10.1"), Some((1, 10)));
        assert_eq!(parse_version("v2.0.1"), Some((2, 0)));
        assert_eq!(parse_version("nothing"), None);
    }

    #[test]
    fn guest_uid_follows_login() {
        assert_eq!(guest_uid(None), 1000);
        assert_eq!(guest_uid(Some("root")), 1000);
        assert_eq!(guest_uid(Some("alice")), 1001);
    }

    #[test]
    fn args_squash_both_ways() {
        let a = share_args(Path::new("/srv/a"), "hs-1", true, 1000, 100, 1001, "none");
        let line = a.join(" ");
        assert!(line.contains("--sandbox none"));
        assert!(line.contains("--translate-uid squash-guest:0:1000:4294967295"));
        assert!(line.contains("--translate-uid squash-host:0:1001:4294967295"));
        assert!(line.contains("--translate-gid squash-guest:0:100:4294967295"));
        assert!(line.contains("--cache never"));
        assert!(a.contains(&"--readonly".to_string()));
        let rw = share_args(Path::new("/srv/a"), "hs-1", false, 0, 0, 1000, "namespace");
        assert!(!rw.contains(&"--readonly".to_string()));
        assert!(rw.join(" ").contains("--sandbox namespace"));
        let ch = share_args(Path::new("/srv/a"), "hs-1", false, 0, 0, 1000, "chroot");
        assert!(ch.join(" ").contains("--sandbox chroot"));
    }

    #[test]
    fn sandbox_choice() {
        assert_eq!(sandbox_for("", true), "namespace");
        assert_eq!(sandbox_for("", false), "none");
        assert_eq!(sandbox_for("chroot", true), "chroot");
        assert_eq!(sandbox_for("bogus", false), "none");
    }

    #[tokio::test]
    async fn share_starts_with_inherited_fd_and_stops() {
        let owner = unsafe { libc::geteuid() };
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("share")).unwrap();
        let vm = d.path().join("vm");
        std::fs::create_dir_all(&vm).unwrap();
        let fake = d.path().join("virtiofsd");
        // Records argv and whether the --fd descriptor is open, then idles.
        std::fs::write(
            &fake,
            "#!/bin/sh\nfd=$2\nif [ -e /proc/$$/fd/$fd ]; then echo fdopen > \"$0.out\"; fi\n\
             echo \"$@\" >> \"$0.out\"\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = VmmSettings {
            virtiofsd: fake.to_string_lossy().into_owned(),
            mount_host_roots: vec![root.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let m = MountSpec {
            host: root.join("share").to_string_lossy().into_owned(),
            guest: "/mnt/s".into(),
            mode: "ro".into(),
        };
        let sock = start_share(&settings, &vm, &m, 1000, owner).await.unwrap();
        assert!(sock.exists());
        let tag = mount_tag(&m);
        let pid: u32 = std::fs::read_to_string(pid_path(&vm, &tag))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(is_share_process(pid, &tag));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let out = std::fs::read_to_string(format!("{}.out", fake.display())).unwrap();
        assert!(out.contains("fdopen"), "{out}");
        assert!(out.contains("--readonly"), "{out}");
        assert!(out.contains(&format!("--tag {tag}")), "{out}");
        stop_shares(&vm).await;
        assert!(!sock.exists());
        assert!(!pid_path(&vm, &tag).exists());
        assert!(!procs::pid_exists(pid) || procs::is_zombie(pid));
        // outside the roots: refused before anything starts
        let bad = MountSpec {
            host: d.path().to_string_lossy().into_owned(),
            ..m.clone()
        };
        assert!(
            start_share(&settings, &vm, &bad, 1000, owner)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn early_exit_is_reported() {
        let owner = unsafe { libc::geteuid() };
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("s")).unwrap();
        let fake = d.path().join("virtiofsd");
        std::fs::write(&fake, "#!/bin/sh\necho bad flag >&2\nexit 2\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = VmmSettings {
            virtiofsd: fake.to_string_lossy().into_owned(),
            mount_host_roots: vec![root.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let m = MountSpec {
            host: root.join("s").to_string_lossy().into_owned(),
            guest: "/mnt/s".into(),
            mode: "rw".into(),
        };
        let e = start_share(&settings, d.path(), &m, 1000, owner)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("bad flag"), "{e}");
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn helper_argv_is_the_helper_contract() {
        let v = helper_argv(5000, 7, vec!["--tag".into(), "t".into()]);
        assert_eq!(v.join(" "), "5000 --fd 7 -- --fd 7 --tag t");
    }

    #[test]
    fn helper_resolution_and_coherence() {
        let d = tempfile::tempdir().unwrap();
        let vfs = d.path().join("virtiofsd");
        script(&vfs, "exit 0\n");
        let helper = d.path().join("virtiofsd-as");
        script(
            &helper,
            &format!(
                "[ \"$1\" = --print-target ] && echo {} && exit 0\nexit 1\n",
                vfs.display()
            ),
        );
        let mut s = VmmSettings {
            virtiofsd: vfs.to_string_lossy().into_owned(),
            virtiofsd_as: helper.to_string_lossy().into_owned(),
            ..Default::default()
        };
        // owner == daemon: direct lane, no helper needed.
        assert_eq!(helper_for(&s, 1000, 1000).unwrap(), None);
        // uid 0 always has an account.
        assert_eq!(
            helper_for(&s, 0, 1000).unwrap().as_deref(),
            Some(s.virtiofsd_as.as_str())
        );
        // A dead owner refuses by name.
        let e = helper_for(&s, 4_000_000_000, 1000).unwrap_err().to_string();
        assert!(e.contains("dead owner"), "{e}");
        // A helper built against another virtiofsd refuses.
        s.virtiofsd = d.path().join("other").to_string_lossy().into_owned();
        let e = helper_for(&s, 0, 1000).unwrap_err().to_string();
        assert!(e.contains("execs") && e.contains("MSKSD_VIRTIOFSD"), "{e}");
        // A helper that does not answer the probe refuses.
        script(&helper, "exit 1\n");
        s.virtiofsd = vfs.to_string_lossy().into_owned();
        assert!(
            helper_for(&s, 0, 1000)
                .unwrap_err()
                .to_string()
                .contains("--print-target")
        );
    }

    #[test]
    fn owner_resolver_goes_through_the_helper() {
        let d = tempfile::tempdir().unwrap();
        let helper = d.path().join("virtiofsd-as");
        // Stand-in for `--realpath <uid> -- <path>`: answers as the real one does.
        script(
            &helper,
            "[ \"$1\" = --realpath ] || exit 1\n\
             case \"$4\" in\n\
             /locked/*) echo \"ERR\tPermission denied (os error 13)\";;\n\
             *) echo \"OK\t$4\";;\n\
             esac\n",
        );
        let s = VmmSettings {
            virtiofsd_as: helper.to_string_lossy().into_owned(),
            ..Default::default()
        };
        // Another owner: the answer comes from the helper, not the daemon's view.
        let r = owner_resolver(&s, 4_000_000_000);
        assert_eq!(r("/home/u/p").unwrap(), PathBuf::from("/home/u/p"));
        let e = r("/locked/x").unwrap_err();
        assert!(e.contains("Permission denied") && e.contains("as uid"), "{e}");
        // The 400's text names the path and the uid when the owner cannot read it.
        let roots = vec!["/locked".to_string(), "/home".to_string()];
        let r = owner_resolver(&s, 4_000_000_000);
        let e = check_host_share_with(&roots, "/locked/proj", &r).unwrap_err();
        assert!(
            e.contains("/locked/proj") && e.contains("Permission denied") && e.contains("4000000000"),
            "{e}"
        );
        assert!(check_host_share_with(&roots, "/home/u/p", &r).is_ok());
        // The daemon's own uid never calls the helper.
        let own = unsafe { libc::geteuid() };
        let r = owner_resolver(&s, own);
        assert!(r("/nonexistent-msks-path").is_err());
        assert!(r("/tmp").is_ok());
    }

    #[tokio::test]
    async fn helper_lane_execs_through_the_helper() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("share")).unwrap();
        let vm = d.path().join("vm");
        std::fs::create_dir_all(&vm).unwrap();
        let vfs = d.path().join("virtiofsd");
        script(&vfs, "exit 0\n");
        let helper = d.path().join("virtiofsd-as");
        script(
            &helper,
            &format!(
                "[ \"$1\" = --print-target ] && echo {} && exit 0\n\
                 [ \"$1\" = --realpath ] && printf 'OK\\t%s\\n' \"$4\" && exit 0\n\
                 echo \"$@\" > \"$0.out\"\nsleep 30\n",
                vfs.display()
            ),
        );
        let settings = VmmSettings {
            virtiofsd: vfs.to_string_lossy().into_owned(),
            virtiofsd_as: helper.to_string_lossy().into_owned(),
            mount_host_roots: vec![root.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let m = MountSpec {
            host: root.join("share").to_string_lossy().into_owned(),
            guest: "/mnt/s".into(),
            mode: "rw".into(),
        };
        start_share(&settings, &vm, &m, 1000, 0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let out = std::fs::read_to_string(format!("{}.out", helper.display())).unwrap();
        assert!(out.starts_with("0 --fd "), "{out}");
        assert!(out.contains(" -- --fd "), "{out}");
        // The share is squashed onto the owner, not the daemon.
        assert!(out.contains("squash-guest:0:0:"), "{out}");
        stop_shares(&vm).await;
    }
}
