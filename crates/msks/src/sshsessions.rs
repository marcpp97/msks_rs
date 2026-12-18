//! Per-user records of interactive `msks shell` sessions (original #858).
//!
//! One small JSON file per session under `<state>/sessions/<workspace>/<pid>.json`,
//! heartbeated while the session lives and removed at exit; a record whose
//! heartbeat is older than `STALE_S` is a dead session and is swept on read.
//! Original © Chris McDonough, MIT.

use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const HEARTBEAT: Duration = Duration::from_secs(5);
pub const STALE_S: f64 = 15.0;
const TOKEN_LEN: usize = 5;
const TOKEN_CHARS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";

/// `MSKSC_STATE_DIR` (absolute), else `<daemon data dir>/users/<you>` (see `msksd setup --data-dir`), else `$XDG_STATE_HOME/msks`, else `~/.local/state/msks`.
pub fn state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("MSKSC_STATE_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v);
    }
    // A daemon installed with `--data-dir` leaves one folder per user there.
    if let Ok(t) = std::fs::read_to_string("/etc/msks/data-dir") {
        // SAFETY: plain libc queries; the name is copied before anything else runs.
        let user = unsafe { libc::getpwuid(libc::getuid()) };
        if !user.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr((*user).pw_name) }.to_string_lossy().into_owned();
            let d = PathBuf::from(t.trim()).join("users").join(name);
            if d.is_dir() {
                return d;
            }
        }
    }
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local/state")
        });
    base.join("msks")
}

/// Directory name for a workspace pin: the pin itself when it is one
/// path-safe word, else a short hash.
pub fn record_key(pin: &str) -> String {
    let safe = pin
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && pin
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if safe {
        return pin.into();
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(pin.as_bytes());
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn dir_of(base: &Path, pin: &str) -> PathBuf {
    base.join("sessions").join(record_key(pin))
}

fn write_record(path: &Path, pin: &str, pid: u32, token: &str, when: f64) {
    let _ = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(path.parent().unwrap())?;
        let staged = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let doc = serde_json::json!({
            "workspace": pin, "pid": pid, "token": token, "heartbeat": when,
        });
        std::fs::write(&staged, doc.to_string())?;
        std::fs::rename(staged, path)
    })();
}

/// The fresh records of one workspace; stale or torn entries are swept.
pub fn scan(base: &Path, pin: &str, at: f64) -> Vec<serde_json::Value> {
    let dir = dir_of(base, pin);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    let mut live = vec![];
    for e in rd.flatten() {
        let rec = std::fs::read_to_string(e.path())
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .filter(|v| v.is_object());
        match rec {
            Some(r) if r["heartbeat"].as_f64().is_some_and(|b| at - b <= STALE_S) => live.push(r),
            _ => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    if live.is_empty() {
        let _ = std::fs::remove_dir(&dir);
    }
    live
}

/// Number of live interactive sessions on a workspace.
#[cfg(test)]
pub fn count(base: &Path, pin: &str) -> usize {
    scan(base, pin, now()).len()
}

/// A short token distinct from the workspace's live ones.
pub fn mint_token(base: &Path, pin: &str) -> String {
    let live: HashSet<String> = scan(base, pin, now())
        .iter()
        .filter_map(|r| r["token"].as_str().map(String::from))
        .collect();
    let rs = std::collections::hash_map::RandomState::new();
    for attempt in 0u32.. {
        let mut t = String::new();
        let mut h = rs.build_hasher();
        h.write_u32(attempt);
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        );
        let mut v = h.finish();
        for _ in 0..TOKEN_LEN {
            t.push(TOKEN_CHARS[(v % TOKEN_CHARS.len() as u64) as usize] as char);
            v /= TOKEN_CHARS.len() as u64;
        }
        if attempt > 0 {
            t.push_str(&attempt.to_string());
        }
        if !live.contains(&t) {
            return t;
        }
    }
    unreachable!()
}

/// Holds one session's record: heartbeated by a thread, removed on drop.
pub struct Session {
    /// The join key a window title carries (read by the tests; the GUI will use it).
    #[cfg_attr(not(test), allow(dead_code))]
    pub token: String,
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Session {
    pub fn open(base: &Path, pin: &str, beat: Duration) -> Session {
        let token = mint_token(base, pin);
        let pid = std::process::id();
        let path = dir_of(base, pin).join(format!("{pid}.json"));
        write_record(&path, pin, pid, &token, now());
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (stop, path, pin, token) =
                (stop.clone(), path.clone(), pin.to_string(), token.clone());
            std::thread::spawn(move || {
                let mut last = std::time::Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    // Short slices so drop stops the thread promptly.
                    std::thread::sleep(Duration::from_millis(100));
                    if last.elapsed() >= beat {
                        last = std::time::Instant::now();
                        write_record(&path, &pin, pid, &token, now());
                    }
                }
            });
        }
        Session { token, path, stop }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("msks-sess-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keys_are_path_safe() {
        assert_eq!(record_key("abc123"), "abc123");
        assert_eq!(record_key("my-ws.1"), "my-ws.1");
        let k = record_key("../evil/x");
        assert_eq!(k.len(), 12);
        assert!(!k.contains('/'));
    }

    #[test]
    fn stale_records_are_swept_and_fresh_counted() {
        let b = tmp("scan");
        let dir = dir_of(&b, "ws1");
        write_record(&dir.join("1.json"), "ws1", 1, "aaaaa", 1000.0);
        write_record(&dir.join("2.json"), "ws1", 2, "bbbbb", 1010.0);
        std::fs::write(dir.join("3.json"), "not json").unwrap();
        let live = scan(&b, "ws1", 1020.0);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["token"], "bbbbb");
        assert!(!dir.join("1.json").exists() && !dir.join("3.json").exists());
        assert!(scan(&b, "ws1", 2000.0).is_empty());
        assert!(!dir.exists(), "empty directory goes too");
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn session_registers_and_unregisters() {
        let b = tmp("session");
        {
            let s = Session::open(&b, "ws2", HEARTBEAT);
            assert_eq!(s.token.len(), TOKEN_LEN);
            assert_eq!(count(&b, "ws2"), 1);
        }
        assert_eq!(count(&b, "ws2"), 0);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn token_avoids_live_ones() {
        let b = tmp("token");
        let live = mint_token(&b, "ws3");
        write_record(&dir_of(&b, "ws3").join("9.json"), "ws3", 9, &live, now());
        assert_ne!(mint_token(&b, "ws3"), live);
        let _ = std::fs::remove_dir_all(&b);
    }
}
