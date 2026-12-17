//! Serve one connection: read `Exec`, run it (pty or pipes), pump bytes both
//! ways, report `Exit`. Generic over a `File` so tests use a socketpair and
//! the real agent uses a vsock fd.

pub mod hostcall;
mod sessions;

use msks_agent_proto::{Exec, Exit, Frame, Kind, Resize, SetTime, Signal};
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Out = Arc<Mutex<File>>;

fn send(out: &Out, f: Frame) -> io::Result<()> {
    out.lock().unwrap().write_all(&f.encode())
}

struct Reader {
    f: File,
    buf: Vec<u8>,
}

impl Reader {
    fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            match Frame::decode(&mut self.buf) {
                Ok(Some(f)) => return Ok(Some(f)),
                Ok(None) => {}
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            }
            let mut chunk = [0u8; 16384];
            let n = self.f.read(&mut chunk)?;
            if n == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

struct Account {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
    name: String,
    home: String,
    shell: String,
}

fn lookup(user: &str) -> io::Result<Account> {
    let cname = CString::new(user).map_err(|_| io::Error::other("bad user name"))?;
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 4096];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwnam_r(cname.as_ptr(), &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return Err(io::Error::other(format!("no such user: {user}")));
    }
    let s = |p: *const libc::c_char| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    let mut n: libc::c_int = 32;
    let mut groups = vec![0 as libc::gid_t; n as usize];
    unsafe {
        if libc::getgrouplist(cname.as_ptr(), pw.pw_gid, groups.as_mut_ptr(), &mut n) < 0 {
            groups = vec![0 as libc::gid_t; n as usize];
            libc::getgrouplist(cname.as_ptr(), pw.pw_gid, groups.as_mut_ptr(), &mut n);
        }
    }
    groups.truncate(n.max(0) as usize);
    Ok(Account {
        uid: pw.pw_uid,
        gid: pw.pw_gid,
        groups,
        name: user.to_string(),
        home: s(pw.pw_dir),
        shell: s(pw.pw_shell),
    })
}

fn open_pty(rows: u16, cols: u16) -> io::Result<(File, File, String)> {
    unsafe {
        let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if m < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = File::from_raw_fd(m);
        if libc::grantpt(m) < 0 || libc::unlockpt(m) < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut name = [0 as libc::c_char; 128];
        if libc::ptsname_r(m, name.as_mut_ptr(), name.len()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let path = CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned();
        let s = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
        if s < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = File::from_raw_fd(s);
        set_winsize(m, rows, cols);
        Ok((master, slave, path))
    }
}

fn set_winsize(fd: i32, rows: u16, cols: u16) {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
}

/// Where the host's stdin bytes go.
enum Sink {
    Pipe(Option<std::process::ChildStdin>),
    Pty(File),
}

fn build(e: &Exec) -> io::Result<(Command, Option<Account>)> {
    let acct = match e.user.as_deref() {
        Some(u) => Some(lookup(u)?),
        None => None,
    };
    let mut argv = e.argv.clone();
    let mut login = None;
    if argv.is_empty() {
        let shell = acct.as_ref().map(|a| a.shell.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let base = shell.rsplit('/').next().unwrap_or("sh").to_string();
        login = Some(format!("-{base}"));
        argv.push(shell);
    }
    if argv[0] == "msks-guestd" {
        argv[0] = self_path();
    }
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    if let Some(l) = login {
        c.arg0(l);
    }
    c.env_clear();
    // The NixOS image keeps its tools in /run/current-system/sw/bin and sudo in
    // /run/wrappers/bin; both are absent (and so harmless) on the other images.
    c.env("PATH", "/run/wrappers/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/run/current-system/sw/bin");
    if let Some(a) = &acct {
        c.env("HOME", &a.home).env("USER", &a.name).env("LOGNAME", &a.name).env("SHELL", &a.shell);
    }
    if e.tty {
        c.env("TERM", "xterm-256color");
    }
    for (k, v) in &e.env {
        c.env(k, v);
    }
    if let Some(d) = e.cwd.clone().or_else(|| acct.as_ref().map(|a| a.home.clone())) {
        c.current_dir(d);
    }
    Ok((c, acct))
}

/// Applied in the child after fork: only raw syscalls.
fn pre_exec_for(acct: Option<(libc::uid_t, libc::gid_t, Vec<libc::gid_t>)>, tty: bool) -> impl FnMut() -> io::Result<()> {
    move || unsafe {
        if tty {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::ioctl(0, libc::TIOCSCTTY, 0);
        }
        if let Some((uid, gid, groups)) = &acct
            && (libc::setgroups(groups.len(), groups.as_ptr()) < 0 || libc::setgid(*gid) < 0 || libc::setuid(*uid) < 0)
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn pump(mut src: impl Read, out: Out, kind: Kind) {
    let mut b = [0u8; 16384];
    loop {
        match src.read(&mut b) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if send(&out, Frame::new(kind, &b[..n])).is_err() {
                    break;
                }
            }
        }
    }
}

/// Commands wait for the seed consumer's marker, so the workspace's shares,
/// accounts and keys are in place before anything runs in it. The agent
/// itself answers at once (`List`, `SetTime`). The wait ends at `deadline`,
/// counted from the agent's start, so a stuck seed holds each command only
/// until then and the workspace stays reachable for debugging.
#[derive(Clone, Debug)]
pub struct SeedGate {
    pub marker: PathBuf,
    pub deadline: Instant,
}

/// How long after its start the agent waits for the seed at most.
pub const SEED_GATE_CAP: Duration = Duration::from_secs(120);

impl SeedGate {
    pub fn new(marker: PathBuf) -> SeedGate {
        SeedGate { marker, deadline: Instant::now() + SEED_GATE_CAP }
    }

    /// Wait for the marker; false when the deadline passed first.
    fn wait(&self) -> bool {
        while !self.marker.exists() {
            if Instant::now() >= self.deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    }
}

pub fn serve(conn: File) -> io::Result<()> {
    serve_gated(conn, None)
}

pub fn serve_gated(conn: File, gate: Option<&SeedGate>) -> io::Result<()> {
    let out: Out = Arc::new(Mutex::new(conn.try_clone()?));
    let mut rd = Reader { f: conn, buf: Vec::new() };
    let first = match rd.next()? {
        Some(f) => f,
        None => return Ok(()),
    };
    match first.kind {
        Kind::SetTime => {
            let t: SetTime = first.parse().map_err(io::Error::other)?;
            let ts = libc::timespec { tv_sec: t.epoch, tv_nsec: 0 };
            let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
            if rc < 0 {
                send(&out, Frame::new(Kind::Error, io::Error::last_os_error().to_string()))?;
                return send(&out, Frame::exit(1));
            }
            return send(&out, Frame::exit(0));
        }
        Kind::List => return sessions::list(&out),
        Kind::Exec => {}
        k => {
            send(&out, Frame::new(Kind::Error, format!("expected exec, got {k:?}")))?;
            return send(&out, Frame::exit(1));
        }
    }
    let e: Exec = first.parse().map_err(io::Error::other)?;
    if let Some(g) = gate
        && !g.wait()
    {
        let (kind, eol) = if e.tty { (Kind::Stdout, "\r\n") } else { (Kind::Stderr, "\n") };
        let msg = format!(
            "msks-guestd: the seed has not finished ({} missing); running anyway{eol}",
            g.marker.display()
        );
        send(&out, Frame::new(kind, msg))?;
    }
    if e.session.is_some() {
        if !e.tty {
            send(&out, Frame::new(Kind::Error, "a session needs a terminal"))?;
            return send(&out, Frame::exit(2));
        }
        return sessions::serve_session(e, rd, out);
    }
    let (mut cmd, acct) = match build(&e) {
        Ok(x) => x,
        Err(err) => {
            send(&out, Frame::new(Kind::Error, err.to_string()))?;
            return send(&out, Frame::exit(127));
        }
    };
    // Already that user (a test, or the agent run unprivileged): nothing to drop.
    let me = unsafe { libc::geteuid() };
    let ids = acct.as_ref().filter(|a| a.uid != me).map(|a| (a.uid, a.gid, a.groups.clone()));
    unsafe { cmd.pre_exec(pre_exec_for(ids, e.tty)) };

    let mut readers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let (mut child, sink, master_fd) = if e.tty {
        let (master, slave, path) = match open_pty(e.rows.max(1), e.cols.max(1)) {
            Ok(x) => x,
            Err(err) => {
                send(&out, Frame::new(Kind::Error, format!("pty: {err}")))?;
                return send(&out, Frame::exit(127));
            }
        };
        if let Some(a) = &acct
            && let Ok(p) = CString::new(path)
        {
            unsafe { libc::chown(p.as_ptr(), a.uid, a.gid) };
        }
        cmd.stdin(Stdio::from(slave.try_clone()?)).stdout(Stdio::from(slave.try_clone()?)).stderr(Stdio::from(slave));
        let child = spawn(&mut cmd, &out)?;
        // `cmd` still holds the slave fds: without this the master never
        // sees EOF when the command ends.
        drop(cmd);
        let o = out.clone();
        let m2 = master.try_clone()?;
        readers.push(std::thread::spawn(move || pump(m2, o, Kind::Stdout)));
        let fd = master.as_raw_fd();
        (child, Sink::Pty(master), fd)
    } else {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = spawn(&mut cmd, &out)?;
        let (so, se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (o1, o2) = (out.clone(), out.clone());
        readers.push(std::thread::spawn(move || pump(so, o1, Kind::Stdout)));
        readers.push(std::thread::spawn(move || pump(se, o2, Kind::Stderr)));
        let si = child.stdin.take();
        (child, Sink::Pipe(si), -1)
    };
    let sink = Arc::new(Mutex::new(sink));
    let pid = child.id() as i32;
    let tty = e.tty;
    let s2 = sink.clone();
    // Host → guest. Detached: it ends when the host closes the connection.
    std::thread::spawn(move || {
        while let Ok(Some(f)) = rd.next() {
            match f.kind {
                Kind::Stdin => {
                    let mut g = s2.lock().unwrap();
                    let _ = match &mut *g {
                        Sink::Pipe(Some(p)) => p.write_all(&f.payload),
                        Sink::Pty(m) => m.write_all(&f.payload),
                        _ => Ok(()),
                    };
                }
                Kind::Eof => {
                    let mut g = s2.lock().unwrap();
                    match &mut *g {
                        Sink::Pipe(p) => *p = None,
                        Sink::Pty(m) => {
                            let _ = m.write_all(&[4]);
                        }
                    }
                }
                Kind::Resize => {
                    if let Ok(r) = f.parse::<Resize>()
                        && master_fd >= 0
                    {
                        set_winsize(master_fd, r.rows, r.cols);
                        unsafe { libc::kill(-pid, libc::SIGWINCH) };
                    }
                }
                Kind::Signal => {
                    if let Ok(s) = f.parse::<Signal>() {
                        unsafe { libc::kill(if tty { -pid } else { pid }, s.signo) };
                    }
                }
                _ => {}
            }
        }
        // Host went away: do not leave the command running.
        unsafe { libc::kill(if tty { -pid } else { pid }, libc::SIGHUP) };
    });

    let status = child.wait()?;
    for h in readers {
        let _ = h.join();
    }
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    send(&out, Frame::json(Kind::Exit, &Exit { code }))
}

fn spawn(cmd: &mut Command, out: &Out) -> io::Result<std::process::Child> {
    cmd.spawn().inspect_err(|e| {
        let _ = send(out, Frame::new(Kind::Error, format!("{e}")));
        let _ = send(out, Frame::exit(127));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn pair() -> (File, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        let f = unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(a)) };
        (f, b)
    }

    fn collect(host: &mut UnixStream) -> (Vec<u8>, Vec<u8>, i32) {
        let (mut so, mut se, mut buf) = (vec![], vec![], vec![]);
        loop {
            let mut chunk = [0u8; 4096];
            let n = host.read(&mut chunk).unwrap();
            assert!(n > 0, "connection closed before Exit");
            buf.extend_from_slice(&chunk[..n]);
            while let Some(fr) = Frame::decode(&mut buf).unwrap() {
                match fr.kind {
                    Kind::Stdout => so.extend(fr.payload),
                    Kind::Stderr => se.extend(fr.payload),
                    Kind::Exit => return (so, se, fr.parse::<Exit>().unwrap().code),
                    _ => {}
                }
            }
        }
    }

    fn run(e: Exec, extra: Vec<Frame>) -> (Vec<u8>, Vec<u8>, i32) {
        let (f, mut host) = pair();
        let t = std::thread::spawn(move || serve(f));
        host.write_all(&Frame::json(Kind::Exec, &e).encode()).unwrap();
        for x in extra {
            host.write_all(&x.encode()).unwrap();
        }
        let r = collect(&mut host);
        t.join().unwrap().unwrap();
        r
    }

    fn sh(script: &str, tty: bool) -> Exec {
        Exec { argv: vec!["sh".into(), "-c".into(), script.into()], tty, rows: 24, cols: 80, ..Default::default() }
    }

    fn run_gated(e: Exec, gate: SeedGate) -> (Vec<u8>, Vec<u8>, i32) {
        let (f, mut host) = pair();
        let t = std::thread::spawn(move || serve_gated(f, Some(&gate)));
        host.write_all(&Frame::json(Kind::Exec, &e).encode()).unwrap();
        let r = collect(&mut host);
        t.join().unwrap().unwrap();
        r
    }

    #[test]
    fn a_command_waits_for_the_seed_marker() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("seed-done");
        let gate = SeedGate::new(marker.clone());
        let m2 = marker.clone();
        let w = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&m2, "").unwrap();
        });
        let t0 = Instant::now();
        let script = format!("test -e {} && echo seeded", marker.display());
        let (so, se, code) = run_gated(sh(&script, false), gate);
        w.join().unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(300));
        assert_eq!((so, se, code), (b"seeded\n".to_vec(), vec![], 0));
    }

    #[test]
    fn past_the_deadline_a_command_runs_with_a_warning() {
        let d = tempfile::tempdir().unwrap();
        let gate = SeedGate { marker: d.path().join("never"), deadline: Instant::now() };
        let (so, se, code) = run_gated(sh("echo ran", false), gate);
        assert_eq!((so, code), (b"ran\n".to_vec(), 0));
        assert!(String::from_utf8_lossy(&se).contains("seed has not finished"), "{se:?}");
    }

    #[test]
    fn listing_sessions_does_not_wait_for_the_seed() {
        let d = tempfile::tempdir().unwrap();
        let gate = SeedGate { marker: d.path().join("never"), deadline: Instant::now() + Duration::from_secs(60) };
        let (f, mut host) = pair();
        let t = std::thread::spawn(move || serve_gated(f, Some(&gate)));
        host.write_all(&Frame::new(Kind::List, "").encode()).unwrap();
        let t0 = Instant::now();
        let (_, _, code) = collect(&mut host);
        t.join().unwrap().unwrap();
        assert_eq!(code, 0);
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn pipes_keep_stdout_stderr_and_exit_code_apart() {
        let (so, se, code) = run(sh("echo out; echo err >&2; exit 3", false), vec![]);
        assert_eq!((so, se, code), (b"out\n".to_vec(), b"err\n".to_vec(), 3));
    }

    #[test]
    fn stdin_reaches_the_command_until_eof() {
        let extra = vec![Frame::new(Kind::Stdin, "hola\n"), Frame::new(Kind::Eof, "")];
        let (so, _, code) = run(sh("tr a-z A-Z", false), extra);
        assert_eq!((so, code), (b"HOLA\n".to_vec(), 0));
    }

    #[test]
    fn a_pty_has_the_requested_size_and_a_tty() {
        let (so, _, code) = run(sh("test -t 0 && stty size", true), vec![]);
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&so).contains("24 80"), "{so:?}");
    }

    #[test]
    fn a_missing_program_is_an_error_and_127() {
        let e = Exec { argv: vec!["/no/such/prog".into()], ..Default::default() };
        let (f, mut host) = pair();
        let t = std::thread::spawn(move || serve(f));
        host.write_all(&Frame::json(Kind::Exec, &e).encode()).unwrap();
        let (_, _, code) = collect(&mut host);
        let _ = t.join();
        assert_eq!(code, 127);
    }

    fn collect_until(host: &mut UnixStream, want: &str) -> String {
        let (mut got, mut buf) = (String::new(), vec![]);
        while !got.contains(want) {
            let mut chunk = [0u8; 4096];
            let n = host.read(&mut chunk).unwrap();
            assert!(n > 0, "closed while waiting for {want:?}; got {got:?}");
            buf.extend_from_slice(&chunk[..n]);
            while let Some(fr) = Frame::decode(&mut buf).unwrap() {
                if fr.kind == Kind::Stdout {
                    got.push_str(&String::from_utf8_lossy(&fr.payload));
                }
            }
        }
        got
    }

    fn open_session(name: &str, attach_only: bool) -> UnixStream {
        let (f, mut host) = pair();
        std::thread::spawn(move || serve(f));
        let e = Exec {
            argv: vec!["cat".into()],
            tty: true,
            rows: 24,
            cols: 80,
            session: Some(name.into()),
            attach_only,
            ..Default::default()
        };
        host.write_all(&Frame::json(Kind::Exec, &e).encode()).unwrap();
        host
    }

    fn listed(name: &str) -> Option<bool> {
        let (f, mut host) = pair();
        std::thread::spawn(move || serve(f));
        host.write_all(&Frame::new(Kind::List, "").encode()).unwrap();
        let (so, _, _) = collect(&mut host);
        let v: serde_json::Value = serde_json::from_slice(&so).unwrap();
        v.as_array()?.iter().find(|r| r["name"] == name).map(|r| r["attached"].as_bool().unwrap())
    }

    #[test]
    fn a_session_survives_the_connection_and_can_be_reattached() {
        let mut a = open_session("t-reattach", false);
        a.write_all(&Frame::new(Kind::Stdin, "one\n").encode()).unwrap();
        collect_until(&mut a, "one");
        assert_eq!(listed("t-reattach"), Some(true));
        drop(a);
        // The agent notices the close and marks it detached.
        for _ in 0..100 {
            if listed("t-reattach") == Some(false) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(listed("t-reattach"), Some(false), "still attached after the connection closed");
        let mut b = open_session("t-reattach", true);
        b.write_all(&Frame::new(Kind::Stdin, "two\n").encode()).unwrap();
        collect_until(&mut b, "two");
        // Ctrl-D ends `cat`: the session ends and is gone.
        b.write_all(&Frame::new(Kind::Stdin, [4u8]).encode()).unwrap();
        let (_, _, code) = collect(&mut b);
        assert_eq!(code, 0);
        assert_eq!(listed("t-reattach"), None);
    }

    #[test]
    fn attaching_to_a_missing_session_fails_with_1() {
        let mut h = open_session("t-missing", true);
        let (_, _, code) = collect(&mut h);
        assert_eq!(code, 1);
        assert_eq!(listed("t-missing"), None);
    }

    #[test]
    fn a_second_terminal_takes_the_session_over() {
        let mut a = open_session("t-takeover", false);
        a.write_all(&Frame::new(Kind::Stdin, "x\n").encode()).unwrap();
        collect_until(&mut a, "x");
        let mut b = open_session("t-takeover", true);
        let (_, _, code) = collect(&mut a);
        assert_eq!(code, 0, "the first terminal is told and closed");
        b.write_all(&Frame::new(Kind::Stdin, "y\n").encode()).unwrap();
        collect_until(&mut b, "y");
        b.write_all(&Frame::new(Kind::Stdin, [4u8]).encode()).unwrap();
        collect(&mut b);
    }

    #[test]
    fn a_killed_command_reports_128_plus_the_signal() {
        let (so, _, code) = run(sh("kill -TERM $$", false), vec![]);
        assert_eq!((so, code), (vec![], 128 + 15));
    }
}

/// Where the agent binary lives; `msks cp` runs it as `msks-guestd --tar-*`
/// as the target user through a normal `Exec` (so file access, ownership and
/// permissions are that user's). Tests point `MSKS_GUESTD_PATH` at their own.
pub fn self_path() -> String {
    std::env::var("MSKS_GUESTD_PATH").unwrap_or_else(|_| "/usr/sbin/msks-guestd".into())
}

/// `--tar-put DST [--slash] [--contents]` unpacks a tar from stdin;
/// `--tar-get SRC [--contents] [--follow]` writes one to stdout. `None` when
/// `args` is not a copy request. Returns the process exit code.
pub fn tar_main(args: &[String]) -> Option<i32> {
    let mode = args.first()?.as_str();
    if mode != "--tar-put" && mode != "--tar-get" {
        return None;
    }
    let path = std::path::PathBuf::from(args.get(1)?);
    let has = |f: &str| args[2..].iter().any(|a| a == f);
    let r = if mode == "--tar-put" {
        msks_agent_proto::copy::unpack(&path, has("--slash"), has("--contents"), io::stdin().lock())
    } else {
        let mut out = io::BufWriter::new(io::stdout().lock());
        msks_agent_proto::copy::pack(&path, has("--contents"), has("--follow"), &mut out).and_then(|_| out.flush())
    };
    Some(match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{}: {e}", path.display());
            1
        }
    })
}
