//! Refusal paths of the helper; the privileged path needs setuid-root and
//! is exercised by `scripts/real-vm-test.sh` only.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

fn run(args: &[&str], fd3: Option<i32>) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_virtiofsd-as"));
    c.args(args);
    if let Some(fd) = fd3 {
        // SAFETY: dup2 is async-signal-safe.
        unsafe {
            c.pre_exec(move || {
                if fd == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0);
                } else {
                    libc::dup2(fd, 3);
                }
                Ok(())
            });
        }
    }
    c.output().unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn prints_target_and_refuses_bad_invocations() {
    let o = run(&["--print-target"], None);
    assert!(o.status.success());
    assert!(
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .ends_with("virtiofsd")
    );

    for (args, want) in [
        (vec![], "usage"),
        (vec!["1000", "--fd", "3"], "usage"),
        (
            vec!["abc", "--fd", "3", "--", "x"],
            "uid: expected a number",
        ),
        (vec!["-1", "--fd", "3", "--", "x"], "uid: expected a number"),
        (
            vec!["4294967295", "--fd", "3", "--", "x"],
            "uid: out of range",
        ),
        (
            vec!["1000", "--fd", "x", "--", "x"],
            "fd: expected a number",
        ),
        (vec!["1000", "--fd", "1", "--", "x"], "standard streams"),
    ] {
        let o = run(&args, None);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
        assert!(stderr(&o).contains(want), "{args:?}: {}", stderr(&o));
    }
}

#[test]
fn fd_must_be_a_socket_and_the_binary_setuid_root() {
    let file = std::fs::File::open("/dev/null").unwrap();
    let o = run(&["1000", "--fd", "3", "--", "x"], Some(file.as_raw_fd()));
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("not a socket"), "{}", stderr(&o));

    let dir = std::env::temp_dir().join(format!("vfsas-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let l = UnixListener::bind(dir.join("s")).unwrap();
    let o = run(&["1000", "--fd", "3", "--", "x"], Some(l.as_raw_fd()));
    // Not root here: refused, never exec'd.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(o.status.code(), Some(2));
        assert!(
            stderr(&o).contains("not running setuid-root"),
            "{}",
            stderr(&o)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closed_fd_fails() {
    let o = run(&["1000", "--fd", "9", "--", "x"], None);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("not open"));
}
