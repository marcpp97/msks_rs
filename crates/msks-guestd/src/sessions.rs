//! Persistent terminal sessions: a pty and its command that outlive the
//! connection that opened them. Closing the connection only detaches; the
//! next connection naming the session takes it over (the previous one is
//! told and closed). Replaces what a terminal multiplexer would do here.
//!
//! There is no scrollback: on attach the command gets a `SIGWINCH`, which
//! full-screen programs (agents, editors) answer by redrawing.

use super::{Out, Reader, build, open_pty, pre_exec_for, send, set_winsize};
use msks_agent_proto::{Exec, Frame, Kind, Resize, Signal};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

struct Session {
    name: String,
    master: Mutex<File>,
    fd: i32,
    pid: i32,
    created: i64,
    /// The connection now attached (its id, and where its frames go).
    client: Mutex<Option<(u64, Out)>>,
}

type Registry = Mutex<HashMap<String, Arc<Session>>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(Default::default)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Session {
    fn resize(&self, rows: u16, cols: u16) {
        if rows > 0 && cols > 0 {
            set_winsize(self.fd, rows, cols);
        }
        // The kernel only signals a real change; a reattach wants a redraw.
        unsafe { libc::kill(-self.pid, libc::SIGWINCH) };
    }

    fn detach(&self, id: u64) {
        let mut c = self.client.lock().unwrap();
        if c.as_ref().is_some_and(|(cid, _)| *cid == id) {
            *c = None;
        }
    }
}

/// `Kind::List`: `[{"name","attached","created","pid"}]` as JSON on stdout.
pub fn list(out: &Out) -> io::Result<()> {
    let mut rows: Vec<serde_json::Value> = registry()
        .lock()
        .unwrap()
        .values()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "attached": s.client.lock().unwrap().is_some(),
                "created": s.created,
                "pid": s.pid,
            })
        })
        .collect();
    rows.sort_by_key(|r| r["created"].as_i64());
    send(out, Frame::new(Kind::Stdout, serde_json::to_vec(&rows).map_err(io::Error::other)?))?;
    send(out, Frame::exit(0))
}

fn create(e: &Exec, name: &str, id: u64, out: &Out) -> io::Result<Arc<Session>> {
    let (mut cmd, acct) = build(e)?;
    let me = unsafe { libc::geteuid() };
    let ids = acct.as_ref().filter(|a| a.uid != me).map(|a| (a.uid, a.gid, a.groups.clone()));
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut cmd, pre_exec_for(ids, true)) };
    let (master, slave, path) = open_pty(e.rows.max(1), e.cols.max(1))?;
    if let Some(a) = &acct
        && let Ok(p) = CString::new(path)
    {
        unsafe { libc::chown(p.as_ptr(), a.uid, a.gid) };
    }
    cmd.stdin(Stdio::from(slave.try_clone()?)).stdout(Stdio::from(slave.try_clone()?)).stderr(Stdio::from(slave));
    let mut child = cmd.spawn()?;
    drop(cmd);
    let created = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let sess = Arc::new(Session {
        name: name.to_string(),
        fd: master.as_raw_fd(),
        pid: child.id() as i32,
        created,
        client: Mutex::new(Some((id, out.clone()))),
        master: Mutex::new(master.try_clone()?),
    });

    let s1 = sess.clone();
    let mut rdr = master;
    let pumper = std::thread::spawn(move || {
        let mut b = [0u8; 16384];
        loop {
            match rdr.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let target = s1.client.lock().unwrap().clone();
                    if let Some((cid, o)) = target
                        && send(&o, Frame::new(Kind::Stdout, &b[..n])).is_err()
                    {
                        s1.detach(cid);
                    }
                    // Nobody attached: the output is dropped, the command goes on.
                }
            }
        }
    });
    let s2 = sess.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        // Let the last output through; a daemon the command left behind may
        // keep the pty open, so do not wait for ever.
        for _ in 0..20 {
            if pumper.is_finished() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        {
            let mut reg = registry().lock().unwrap();
            if reg.get(&s2.name).is_some_and(|c| Arc::ptr_eq(c, &s2)) {
                reg.remove(&s2.name);
            }
        }
        let code = match status {
            Ok(st) => st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)),
            Err(_) => 1,
        };
        let c = s2.client.lock().unwrap().take();
        if let Some((_, o)) = c {
            let _ = send(&o, Frame::exit(code));
        }
    });
    Ok(sess)
}

/// Serve a connection that asked for a session: create it, or take it over.
pub(crate) fn serve_session(e: Exec, mut rd: Reader, out: Out) -> io::Result<()> {
    let name = e.session.clone().unwrap_or_default();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let sess = {
        let mut reg = registry().lock().unwrap();
        match reg.get(&name).cloned() {
            Some(s) => {
                let old = s.client.lock().unwrap().replace((id, out.clone()));
                if let Some((_, o)) = old {
                    let _ = send(&o, Frame::new(Kind::Error, "session taken over by another terminal"));
                    let _ = send(&o, Frame::exit(0));
                }
                s.resize(e.rows, e.cols);
                s
            }
            None if e.attach_only => {
                drop(reg);
                send(&out, Frame::new(Kind::Error, format!("no session {name:?} running; open one with `msks agent`")))?;
                return send(&out, Frame::exit(1));
            }
            None => match create(&e, &name, id, &out) {
                Ok(s) => {
                    reg.insert(name.clone(), s.clone());
                    s
                }
                Err(err) => {
                    drop(reg);
                    send(&out, Frame::new(Kind::Error, err.to_string()))?;
                    return send(&out, Frame::exit(127));
                }
            },
        }
    };
    while let Ok(Some(f)) = rd.next() {
        match f.kind {
            Kind::Stdin => {
                let _ = sess.master.lock().unwrap().write_all(&f.payload);
            }
            Kind::Resize => {
                if let Ok(r) = f.parse::<Resize>() {
                    sess.resize(r.rows, r.cols);
                }
            }
            Kind::Signal => {
                if let Ok(s) = f.parse::<Signal>() {
                    unsafe { libc::kill(-sess.pid, s.signo) };
                }
            }
            // Stdin ended (a pipe): keep serving until the session ends or
            // the connection closes; only that detaches.
            _ => {}
        }
    }
    sess.detach(id);
    Ok(())
}
