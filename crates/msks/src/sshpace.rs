//! Pacing of `msks ssh` after an authentication failure (msks-rs addition).
//!
//! A freshly started guest accepts connections on port 22 a few seconds before
//! cloud-init has planted the key. sshd's `PerSourcePenalties` charges 5 s per
//! failed authentication and drops the source past 15 s, so a client that
//! retries fast (this one starts in ~10 ms; the original's takes ~0.5 s) gets
//! itself locked out. Two rules keep us under that, whatever the guest does:
//!
//! - after an authentication failure, the next attempt waits until 3 s have
//!   passed since it — also across invocations (a user running `msks ssh` by
//!   hand over and over), through a timestamp kept in the cache dir;
//! - inside one invocation, a refused key is retried up to
//!   `MSKSC_SSH_RETRIES` times (default 3, 0 turns it off), 3 s apart. A key
//!   that is really wrong therefore ends, after about 9 s, with ssh's own
//!   error and a message saying so; it never hangs.
//!
//! Only "Permission denied" with ssh's exit code 255 counts: a refused
//! connection, a timeout or a remote command's own failure is never retried.
//! A failed login runs no remote command, so repeating one cannot run it twice.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SPACING: Duration = Duration::from_secs(3);
pub const DEFAULT_RETRIES: u32 = 3;
const TAIL: usize = 4096;

/// ssh was refused every key it offered (as opposed to any other failure).
pub fn is_auth_denied(code: i32, stderr: &str) -> bool {
    code == 255 && stderr.contains("Permission denied")
}

/// How much longer to hold off, given the last failure's time (ms since epoch).
pub fn remaining(last_ms: Option<u64>, now_ms: u64) -> Duration {
    match last_ms {
        Some(t) if now_ms >= t => SPACING.saturating_sub(Duration::from_millis(now_ms - t)),
        // A clock that went backwards: wait the full spacing, never longer.
        Some(_) => SPACING,
        None => Duration::ZERO,
    }
}

pub fn retries_from_env() -> u32 {
    std::env::var("MSKSC_SSH_RETRIES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_RETRIES)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The per-workspace "last authentication failure" stamp.
pub struct Stamp(PathBuf);

impl Stamp {
    pub fn new(cache: &std::path::Path, workspace_id: &str) -> Self {
        Stamp(cache.join("ssh-authfail").join(workspace_id))
    }
    pub fn read(&self) -> Option<u64> {
        std::fs::read_to_string(&self.0).ok()?.trim().parse().ok()
    }
    pub fn write(&self, ms: u64) {
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.0, ms.to_string());
    }
    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run `run` (one ssh attempt: exit code and the tail of its stderr) with the
/// pacing above. `sleep`, `now` and `say` are injected so tests need no time.
pub fn run_paced(
    stamp: &Stamp,
    retries: u32,
    mut run: impl FnMut() -> Result<(i32, String)>,
    mut sleep: impl FnMut(Duration),
    now: impl Fn() -> u64,
    mut say: impl FnMut(&str),
) -> Result<i32> {
    let wait = remaining(stamp.read(), now());
    if !wait.is_zero() {
        sleep(wait);
    }
    let mut attempt = 0;
    loop {
        let (code, err) = run()?;
        if !is_auth_denied(code, &err) {
            stamp.clear();
            return Ok(code);
        }
        stamp.write(now());
        if attempt >= retries {
            if retries > 0 {
                say(&format!(
                    "msks: the workspace refused the key {} times over {} s. If it was just started \
                     its key may not be planted yet: try again in a few seconds; otherwise \
                     check that MSKSC_IDENTITY_FILE (or your ssh agent) holds the key the \
                     workspace was created with.",
                    attempt + 1,
                    attempt as u64 * SPACING.as_secs()
                ));
            }
            return Ok(code);
        }
        attempt += 1;
        say(&format!(
            "msks: key refused (the guest may still be starting); retrying in {} s ({attempt}/{retries})",
            SPACING.as_secs()
        ));
        sleep(SPACING);
    }
}

/// One real ssh attempt: stdio inherited, stderr passed through while its tail
/// is kept for `is_auth_denied`.
pub fn exec_capture(argv: &[String]) -> Result<(i32, String)> {
    let mut child = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("msks: {} not found on PATH", argv[0]))?;
    let mut pipe = child.stderr.take().context("no stderr pipe")?;
    let mut tail: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut out = std::io::stderr();
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        let _ = out.write_all(&buf[..n]);
        let _ = out.flush();
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > TAIL {
            tail.drain(..tail.len() - TAIL);
        }
    }
    let st = child.wait()?;
    Ok((
        st.code().unwrap_or(255),
        String::from_utf8_lossy(&tail).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const DENIED: &str = "msks@host: Permission denied (publickey).\n";

    #[test]
    fn only_a_refused_key_counts() {
        assert!(is_auth_denied(255, DENIED));
        assert!(!is_auth_denied(1, DENIED));
        assert!(!is_auth_denied(
            255,
            "ssh: connect to host x port 22: Connection refused"
        ));
        assert!(!is_auth_denied(0, ""));
    }

    #[test]
    fn remaining_counts_down_and_survives_a_backwards_clock() {
        assert_eq!(remaining(None, 10_000), Duration::ZERO);
        assert_eq!(remaining(Some(10_000), 11_000), Duration::from_secs(2));
        assert_eq!(remaining(Some(10_000), 13_000), Duration::ZERO);
        assert_eq!(remaining(Some(10_000), 99_000), Duration::ZERO);
        assert_eq!(remaining(Some(20_000), 10_000), SPACING);
    }

    struct Harness {
        slept: RefCell<Vec<Duration>>,
        said: RefCell<Vec<String>>,
        clock: Cell<u64>,
        calls: Cell<u32>,
    }

    fn drive(h: &Harness, stamp: &Stamp, retries: u32, ok_on: Option<u32>) -> i32 {
        run_paced(
            stamp,
            retries,
            || {
                h.calls.set(h.calls.get() + 1);
                Ok(if Some(h.calls.get()) == ok_on {
                    (0, String::new())
                } else {
                    (255, DENIED.into())
                })
            },
            |d| {
                h.slept.borrow_mut().push(d);
                h.clock.set(h.clock.get() + d.as_millis() as u64);
            },
            || h.clock.get(),
            |m| h.said.borrow_mut().push(m.into()),
        )
        .unwrap()
    }

    fn harness(clock: u64) -> Harness {
        Harness {
            slept: RefCell::new(vec![]),
            said: RefCell::new(vec![]),
            clock: Cell::new(clock),
            calls: Cell::new(0),
        }
    }

    #[test]
    fn a_key_planted_late_gets_in_on_a_spaced_retry() {
        let d = tempfile::tempdir().unwrap();
        let stamp = Stamp::new(d.path(), "w1");
        let h = harness(1_000_000);
        assert_eq!(drive(&h, &stamp, 3, Some(3)), 0);
        assert_eq!(h.calls.get(), 3);
        assert_eq!(*h.slept.borrow(), vec![SPACING, SPACING]);
        assert_eq!(h.said.borrow().len(), 2);
        assert_eq!(stamp.read(), None, "a success clears the stamp");
    }

    #[test]
    fn a_wrong_key_ends_with_a_clear_error_after_bounded_retries() {
        let d = tempfile::tempdir().unwrap();
        let stamp = Stamp::new(d.path(), "w1");
        let h = harness(1_000_000);
        assert_eq!(drive(&h, &stamp, 3, None), 255);
        assert_eq!(h.calls.get(), 4);
        assert_eq!(h.slept.borrow().iter().sum::<Duration>(), SPACING * 3);
        let said = h.said.borrow();
        assert!(
            said.last().unwrap().contains("refused the key 4 times"),
            "{said:?}"
        );
        assert!(stamp.read().is_some());
    }

    #[test]
    fn retries_zero_is_the_plain_behaviour() {
        let d = tempfile::tempdir().unwrap();
        let stamp = Stamp::new(d.path(), "w1");
        let h = harness(1_000_000);
        assert_eq!(drive(&h, &stamp, 0, None), 255);
        assert_eq!(h.calls.get(), 1);
        assert!(h.slept.borrow().is_empty() && h.said.borrow().is_empty());
    }

    #[test]
    fn a_second_invocation_by_hand_waits_out_the_spacing() {
        let d = tempfile::tempdir().unwrap();
        let stamp = Stamp::new(d.path(), "w1");
        stamp.write(1_000_000);
        let h = harness(1_001_000); // 1 s after the last failure
        assert_eq!(drive(&h, &stamp, 0, Some(1)), 0);
        assert_eq!(*h.slept.borrow(), vec![Duration::from_secs(2)]);
        // another workspace is not held back
        let other = Stamp::new(d.path(), "w2");
        let h2 = harness(1_001_000);
        assert_eq!(drive(&h2, &other, 0, Some(1)), 0);
        assert!(h2.slept.borrow().is_empty());
    }

    #[test]
    fn other_failures_are_not_retried() {
        let d = tempfile::tempdir().unwrap();
        let stamp = Stamp::new(d.path(), "w1");
        let calls = Cell::new(0);
        let code = run_paced(
            &stamp,
            3,
            || {
                calls.set(calls.get() + 1);
                Ok((255, "ssh: Connection refused".into()))
            },
            |_| panic!("no sleep expected"),
            || 5,
            |_| panic!("nothing to say"),
        )
        .unwrap();
        assert_eq!((code, calls.get()), (255, 1));
        assert_eq!(stamp.read(), None);
    }

    #[test]
    fn exec_capture_returns_the_code_and_the_stderr_tail() {
        let argv: Vec<String> = [
            "sh",
            "-c",
            "echo 'x: Permission denied (publickey).' >&2; exit 255",
        ]
        .map(String::from)
        .into();
        let (code, err) = exec_capture(&argv).unwrap();
        assert!(is_auth_denied(code, &err), "{code} {err:?}");
        let ok: Vec<String> = ["sh", "-c", "exit 3"].map(String::from).into();
        assert_eq!(exec_capture(&ok).unwrap().0, 3);
    }
}
