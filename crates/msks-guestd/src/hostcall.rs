//! The guest side of host tools: a shim (`/usr/local/bin/git` → `msks-guestd`)
//! sends the call over vsock to the host daemon, which checks its policy,
//! runs the real tool and streams the answer back.

use msks_agent_proto::{Exec, Frame, HOST_TOOL_PORT, Kind};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;

/// Where tests point the shim instead of vsock.
pub const SOCKET_ENV: &str = "MSKS_HOST_TOOL_SOCKET";

fn connect() -> io::Result<File> {
    if let Some(p) = std::env::var_os(SOCKET_ENV) {
        let s = std::os::unix::net::UnixStream::connect(p)?;
        return Ok(unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(s)) });
    }
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let addr = libc::sockaddr_vm {
            svm_family: libc::AF_VSOCK as libc::sa_family_t,
            svm_reserved1: 0,
            svm_port: HOST_TOOL_PORT,
            svm_cid: libc::VMADDR_CID_HOST,
            svm_zero: [0; 4],
        };
        if libc::connect(
            fd,
            (&addr as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        ) < 0
        {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// Run `tool args…` on the host. Returns the tool's exit code (126 when the
/// host refused or could not be reached).
pub fn call(tool: &str, args: &[String]) -> i32 {
    let f = match connect() {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{tool}: cannot reach the host ({e}); is host tool support enabled for this workspace?");
            return 126;
        }
    };
    let cwd = std::env::current_dir().ok().map(|p| p.display().to_string());
    let mut argv = vec![tool.to_string()];
    argv.extend(args.iter().cloned());
    drive(f, Exec { argv, cwd, ..Default::default() })
}

fn drive(f: File, exec: Exec) -> i32 {
    let mut w = match f.try_clone() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("msks-guestd: {e}");
            return 126;
        }
    };
    if w.write_all(&Frame::json(Kind::Exec, &exec).encode()).is_err() {
        eprintln!("{}: the host closed the connection", exec.argv[0]);
        return 126;
    }
    // Stdin goes up on its own thread; it ends with Eof (and dies with the process).
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        let mut stdin = io::stdin().lock();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if w.write_all(&Frame::new(Kind::Stdin, &buf[..n]).encode()).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = w.write_all(&Frame::new(Kind::Eof, Vec::new()).encode());
    });
    let mut r = f;
    let mut buf = Vec::new();
    let (mut so, mut se) = (io::stdout(), io::stderr());
    loop {
        match Frame::decode(&mut buf) {
            Ok(Some(fr)) => match fr.kind {
                Kind::Stdout => {
                    let _ = so.write_all(&fr.payload);
                    let _ = so.flush();
                }
                Kind::Stderr => {
                    let _ = se.write_all(&fr.payload);
                }
                Kind::Error => {
                    let _ = se.write_all(&fr.payload);
                    let _ = se.write_all(b"\n");
                }
                Kind::Exit => {
                    return fr
                        .parse::<msks_agent_proto::Exit>()
                        .map(|e| e.code)
                        .unwrap_or(126);
                }
                _ => {}
            },
            Ok(None) => {
                let mut chunk = [0u8; 16384];
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => return 126,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            Err(_) => return 126,
        }
    }
}
