//! `msks-guestd`: listens on vsock (guest) or a unix socket (`--unix PATH`,
//! for tests) and serves one command per connection.

use std::fs::File;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // A host-tool shim: `/usr/local/bin/git` is a link to this binary.
    let argv0 = std::env::args().next().unwrap_or_default();
    let base = argv0.rsplit('/').next().unwrap_or("").to_string();
    if !base.is_empty() && !base.starts_with("msks-guestd") {
        std::process::exit(msks_guestd::hostcall::call(&base, &args));
    }
    if let [f, tool, rest @ ..] = args.as_slice()
        && f == "--host-tool"
    {
        std::process::exit(msks_guestd::hostcall::call(tool, rest));
    }
    if let Some(code) = msks_guestd::tar_main(&args) {
        std::process::exit(code);
    }
    let r = match args.as_slice() {
        [] => listen_vsock(msks_agent_proto::AGENT_PORT),
        [f, p] if f == "--unix" => listen_unix(p),
        _ => {
            eprintln!("usage: msks-guestd [--unix PATH | --tar-put DST | --tar-get SRC | --host-tool NAME ARGS…]");
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("msks-guestd: {e}");
        std::process::exit(1);
    }
}

fn spawn_serve(f: File) {
    std::thread::spawn(move || {
        if let Err(e) = msks_guestd::serve(f) {
            eprintln!("msks-guestd: connection: {e}");
        }
    });
}

fn listen_unix(path: &str) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    for s in l.incoming() {
        let s = s?;
        spawn_serve(unsafe { File::from_raw_fd(std::os::fd::IntoRawFd::into_raw_fd(s)) });
    }
    Ok(())
}

fn listen_vsock(port: u32) -> std::io::Result<()> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let addr = libc::sockaddr_vm {
            svm_family: libc::AF_VSOCK as libc::sa_family_t,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: libc::VMADDR_CID_ANY,
            svm_zero: [0; 4],
        };
        if libc::bind(
            fd,
            (&addr as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        ) < 0
            || libc::listen(fd, 16) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        loop {
            let c = libc::accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), libc::SOCK_CLOEXEC);
            if c < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            spawn_serve(File::from_raw_fd(c));
        }
    }
}
