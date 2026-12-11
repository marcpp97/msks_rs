//! virtiofsd-as — the owner-exec helper behind msks host shares.
//!
//! Contract: `virtiofsd-as <uid> --fd <n> -- <argv...>` or
//! `virtiofsd-as --print-target`.
//!
//! The daemon owns every policy decision; this binary is only the privilege
//! boundary: it validates the invocation, drops every privilege but the target
//! uid and execs one fixed virtiofsd path with one inherited listening-socket
//! fd. Installed setuid-root (root:msksd, mode 4750). The fixed path is
//! compile-time (`VIRTIOFSD_PATH` env at build), default
//! `/usr/libexec/virtiofsd`.
//!
//! Port of the original's `virtiofsd-as.c` (© Chris McDonough, MIT).

use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

const VIRTIOFSD_PATH: &str = match option_env!("VIRTIOFSD_PATH") {
    Some(p) => p,
    None => "/usr/libexec/virtiofsd",
};
const ENVIRONMENT: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn journal(priority: libc::c_int, text: &str) {
    let ident = c"virtiofsd-as";
    let Ok(msg) = CString::new(text.replace('\0', "?")) else {
        return;
    };
    // SAFETY: valid C strings; "%s" format keeps the text inert.
    unsafe {
        libc::openlog(ident.as_ptr(), libc::LOG_PID, libc::LOG_AUTHPRIV);
        libc::syslog(priority, c"%s".as_ptr(), msg.as_ptr());
        libc::closelog();
    }
}

fn refuse(message: &str) -> ! {
    eprintln!("virtiofsd-as: {message}");
    journal(libc::LOG_WARNING, message);
    std::process::exit(2);
}

fn fail(what: &str) -> ! {
    let text = format!("{what}: {}", std::io::Error::last_os_error());
    eprintln!("virtiofsd-as: {text}");
    journal(libc::LOG_ERR, &text);
    std::process::exit(1);
}

/// Decimal digits only (no sign, no whitespace, not empty), at most `max`.
pub fn parse_number(text: &str, name: &str, max: u64) -> u64 {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        refuse(&format!("{name}: expected a number"));
    }
    let mut v: u64 = 0;
    for b in text.bytes() {
        v = v * 10 + u64::from(b - b'0');
        if v > max {
            refuse(&format!("{name}: out of range"));
        }
    }
    v
}

/// One audit line: control bytes replaced so no argv byte forges a journal line.
pub fn audit_line(uid: u64, fd: i32, argv: &[String]) -> String {
    let mut line = format!("exec uid={uid} fd={fd} argv=");
    let joined = argv.join(" ");
    for c in joined.chars() {
        if line.len() >= 4095 {
            break;
        }
        line.push(if (c as u32) < 0x20 || c as u32 == 0x7f {
            '?'
        } else {
            c
        });
    }
    line
}

fn drop_capabilities() {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x2008_0522, // _LINUX_CAPABILITY_VERSION_3
        pid: 0,
    };
    let data = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    // SAFETY: capset with correctly shaped header and two data words.
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
        fail("cannot drop capabilities");
    }
}

fn reset_signals() {
    for sig in 1..libc::SIGRTMAX() {
        if sig == libc::SIGKILL || sig == libc::SIGSTOP {
            continue;
        }
        // SAFETY: resetting to the default disposition.
        let r = unsafe { libc::signal(sig, libc::SIG_DFL) };
        if r == libc::SIG_ERR
            && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL)
        {
            fail("cannot reset a signal disposition");
        }
    }
    // SAFETY: an empty set installed as the mask.
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
            fail("cannot unblock the signal mask");
        }
    }
}

/// `--realpath <uid> -- <path>...`: resolve each path with the owner's
/// rights (the daemon user often cannot enter the owner's home). One line per
/// path on stdout: `OK<TAB>realpath` or `ERR<TAB>message`. The path must be
/// an openable directory for the owner.
fn realpath_mode(args: &[String]) -> ! {
    let uid = parse_number(&args[2], "uid", 4_294_967_294);
    // SAFETY: plain id changes; same order and gid policy as the exec lane.
    unsafe {
        if libc::geteuid() != 0 {
            refuse("not running setuid-root (install root-owned, mode 4750)");
        }
        if libc::setgroups(0, std::ptr::null()) != 0 {
            fail("cannot clear supplementary groups");
        }
        let id = uid as libc::uid_t;
        if libc::setresgid(id, id, id) != 0 {
            fail("cannot set the owner gid");
        }
        if libc::setresuid(id, id, id) != 0 {
            fail("cannot become the owner uid");
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            fail("cannot set no-new-privileges");
        }
    }
    drop_capabilities();
    let mut out = std::io::stdout().lock();
    for p in &args[4..] {
        if !p.starts_with('/') || p.contains('\0') || p.contains('\n') {
            let _ = writeln!(out, "ERR\tnot an absolute path");
            continue;
        }
        let res = std::fs::canonicalize(p).and_then(|r| {
            std::fs::File::open(&r)?;
            Ok(r)
        });
        match res {
            Ok(r) => {
                let _ = out.write_all(b"OK\t");
                let _ = out.write_all(r.as_os_str().as_bytes());
                let _ = out.write_all(b"\n");
            }
            Err(e) => {
                let _ = writeln!(out, "ERR\t{e}");
            }
        }
    }
    let _ = out.flush();
    std::process::exit(0);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 4 && args[1] == "--realpath" && args[3] == "--" {
        realpath_mode(&args);
    }
    if args.len() == 2 && args[1] == "--print-target" {
        println!("{VIRTIOFSD_PATH}");
        return;
    }
    if args.len() < 6 || args[2] != "--fd" || args[4] != "--" {
        refuse("usage: virtiofsd-as <uid> --fd <n> -- <argv...> | virtiofsd-as --print-target");
    }
    let uid = parse_number(&args[1], "uid", 4_294_967_294);
    let fd = parse_number(&args[3], "fd", 2_147_483_647) as i32;
    if fd < 3 {
        refuse("fd: 0, 1, and 2 are the standard streams; pass the listening fd as 3 or above");
    }
    // SAFETY: fstat on a caller-named fd into a zeroed struct.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            fail("the listening fd is not open");
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
            refuse("the fd is not a socket");
        }
        if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
            fail("cannot clear close-on-exec on the fd");
        }
        if libc::geteuid() != 0 {
            refuse("not running setuid-root (install root-owned, mode 4750)");
        }
        // Order is load-bearing: groups need CAP_SETGID, the bounding-set drop
        // needs CAP_SETPCAP; both leave with the setresuid.
        if libc::setgroups(0, std::ptr::null()) != 0 {
            fail("cannot clear supplementary groups");
        }
        let id = uid as libc::uid_t;
        if libc::setresgid(id, id, id) != 0 {
            fail("cannot set the owner gid");
        }
        let mut cap = 0;
        loop {
            if libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) == 0 {
                cap += 1;
                continue;
            }
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
                break;
            }
            fail("cannot drop the capability bounding set");
        }
        // EINVAL can also be a seccomp filter's answer: verify the drop.
        if libc::prctl(libc::PR_CAPBSET_READ, 0, 0, 0, 0) != 0 {
            fail("cannot verify the capability bounding set drop");
        }
        if libc::setresuid(id, id, id) != 0 {
            fail("cannot become the owner uid");
        }
    }
    drop_capabilities();
    // SAFETY: prctl flags with no pointers.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            fail("cannot set no-new-privileges");
        }
    }
    reset_signals();
    // SAFETY: prctl/getppid/close_range with plain integers.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
            fail("cannot set the parent-death signal");
        }
        if libc::getppid() == 1 {
            refuse("the spawning parent is gone; refusing to linger");
        }
        // Exactly one fd crosses the exec.
        if fd > 3 && libc::syscall(libc::SYS_close_range, 3u32, fd as u32 - 1, 0u32) != 0 {
            fail("cannot close stray fds");
        }
        if libc::syscall(libc::SYS_close_range, fd as u32 + 1, u32::MAX, 0u32) != 0 {
            fail("cannot close stray fds");
        }
    }
    let line = audit_line(uid, fd, &args[5..]);
    journal(libc::LOG_INFO, &line);
    let _ = writeln!(std::io::stderr(), "virtiofsd-as: audit: {line}");

    let mut child: Vec<CString> = vec![CString::new(VIRTIOFSD_PATH).unwrap()];
    for a in &args[5..] {
        match CString::new(std::ffi::OsStr::new(a).as_bytes()) {
            Ok(c) => child.push(c),
            Err(_) => refuse("argv: embedded NUL"),
        }
    }
    let mut ptrs: Vec<*const libc::c_char> = child.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let env = CString::new(ENVIRONMENT).unwrap();
    let envp = [env.as_ptr(), std::ptr::null()];
    // SAFETY: NUL-terminated argv/envp arrays of valid C strings.
    unsafe { libc::execve(child[0].as_ptr(), ptrs.as_ptr(), envp.as_ptr()) };
    fail(&format!("cannot exec {VIRTIOFSD_PATH}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_line_masks_control_bytes() {
        let l = audit_line(1000, 3, &["--tag".into(), "a\nb".into()]);
        assert_eq!(l, "exec uid=1000 fd=3 argv=--tag a?b");
    }
}
