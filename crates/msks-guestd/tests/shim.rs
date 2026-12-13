//! The host-tool shim: a link named like the tool, run against a fake host.

use msks_agent_proto::{Exec, Exit, Frame, Kind};
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

#[test]
fn a_link_named_git_calls_the_host_and_returns_its_answer() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("h.sock");
    let l = UnixListener::bind(&sock).unwrap();
    let host = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let (mut buf, mut got) = (Vec::new(), None::<Exec>);
        let mut stdin = Vec::new();
        loop {
            let mut c = [0u8; 4096];
            let n = s.read(&mut c).unwrap();
            buf.extend_from_slice(&c[..n]);
            let mut eof = n == 0;
            while let Some(f) = Frame::decode(&mut buf).unwrap() {
                match f.kind {
                    Kind::Exec => got = Some(f.parse().unwrap()),
                    Kind::Stdin => stdin.extend(f.payload),
                    Kind::Eof => eof = true,
                    _ => {}
                }
            }
            if eof {
                break;
            }
        }
        s.write_all(&Frame::new(Kind::Stdout, b"host says hi\n".to_vec()).encode()).unwrap();
        s.write_all(&Frame::new(Kind::Stderr, b"warn\n".to_vec()).encode()).unwrap();
        s.write_all(&Frame::exit(3).encode()).unwrap();
        (got.unwrap(), stdin)
    });
    let link = d.path().join("git");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_msks-guestd"), &link).unwrap();
    let mut child = Command::new(&link)
        .args(["status", "-s"])
        .env("MSKS_HOST_TOOL_SOCKET", &sock)
        .current_dir(d.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"in\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "host says hi\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "warn\n");
    let (ex, stdin) = host.join().unwrap();
    assert_eq!(ex.argv, ["git", "status", "-s"]);
    assert_eq!(ex.cwd.as_deref(), Some(d.path().canonicalize().unwrap().to_str().unwrap()));
    assert_eq!(stdin, b"in\n");
    let _ = Exit { code: 0 };
}
