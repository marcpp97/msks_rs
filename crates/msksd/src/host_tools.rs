//! Host tools on demand: a guest may run an allow-listed program of the
//! host through a shim (`git` in the guest is a link to `msks-guestd`, which
//! calls vsock port 1025). The daemon checks every call against its rules
//! (tool, arguments, working directory), runs the real tool as the
//! workspace's owner with a clean environment, and writes an audit line.
//!
//! Threat model: see `docs/host-tools.md`. Default is deny; nothing but the
//! rules decides; the guest never chooses the program path, the user or the
//! environment, and its working directory must lie inside a directory the
//! workspace shares with the host.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use msks_agent_proto::{Exec, Frame, Kind};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Where a tool may live: fixed, never the guest's choice.
const TOOL_DIRS: &[&str] = &["/usr/local/bin", "/usr/bin", "/bin"];
/// A call that runs longer than this is killed.
const CALL_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ARGS: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Rule {
    pub id: u64,
    /// `allow` or `deny` (deny wins).
    pub action: String,
    /// Program name, no slash: `git`.
    pub tool: String,
    /// Argument patterns: literal, `*` (one argument), `prefix*`, and a last
    /// `**` (any rest). Empty: the tool takes no arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// The call's working directory (guest path) must be this or below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// One workspace (id); none: every workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub created_at: f64,
}

/// What a workspace looks like to a call.
pub struct Caller {
    pub id: String,
    pub name: String,
    pub owner_uid: u32,
    /// `(guest path, host path)` of the shared directories.
    pub mounts: Vec<(String, String)>,
}

pub struct HostTools {
    file: PathBuf,
    log: PathBuf,
    rules: Mutex<Vec<Rule>>,
    cancels: Mutex<std::collections::HashMap<String, tokio_util::sync::CancellationToken>>,
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn valid_tool(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && !t.starts_with('-')
        && !t.starts_with('.')
        && t.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// Do the patterns accept exactly these arguments?
pub fn args_match(pats: &[String], args: &[String]) -> bool {
    let mut i = 0;
    for (n, p) in pats.iter().enumerate() {
        if p == "**" && n == pats.len() - 1 {
            return true;
        }
        let Some(a) = args.get(i) else { return false };
        let ok = if p == "*" {
            true
        } else if let Some(pre) = p.strip_suffix('*') {
            a.starts_with(pre)
        } else {
            a == p
        };
        if !ok {
            return false;
        }
        i += 1;
    }
    i == args.len()
}

fn under(prefix: &str, path: &str) -> bool {
    let p = prefix.trim_end_matches('/');
    path == p || path.starts_with(&format!("{p}/")) || p.is_empty()
}

/// The host directory for a guest working directory, if it lies in a share.
pub fn map_cwd(mounts: &[(String, String)], cwd: &str) -> Option<PathBuf> {
    if !cwd.starts_with('/') || cwd.split('/').any(|c| c == "..") {
        return None;
    }
    // The longest guest prefix wins.
    let (g, h) = mounts
        .iter()
        .filter(|(g, _)| under(g, cwd))
        .max_by_key(|(g, _)| g.len())?;
    let rest = cwd[g.trim_end_matches('/').len()..].trim_start_matches('/');
    let p = Path::new(h).join(rest);
    Some(p)
}

impl HostTools {
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join("host-tools.json");
        let rules = std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            file,
            log: state_dir.join("host-tools.log"),
            rules: Mutex::new(rules),
            cancels: Default::default(),
        }
    }

    pub fn list(&self) -> Vec<Rule> {
        self.rules.lock().unwrap().clone()
    }

    fn save(&self, rules: &[Rule]) -> Result<(), String> {
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(rules).map_err(|e| e.to_string())?)
            .and_then(|_| std::fs::rename(&tmp, &self.file))
            .map_err(|e| e.to_string())
    }

    pub fn add(
        &self,
        action: &str,
        tool: &str,
        args: Vec<String>,
        cwd: Option<String>,
        workspace: Option<String>,
    ) -> Result<Rule, String> {
        if action != "allow" && action != "deny" {
            return Err("action must be allow or deny".into());
        }
        if !valid_tool(tool) {
            return Err(format!("not a program name: {tool:?} (no slash; letters, digits, . _ + -)"));
        }
        if args.len() > MAX_ARGS || args.iter().enumerate().any(|(i, a)| a == "**" && i != args.len() - 1) {
            return Err("`**` is only valid as the last argument pattern".into());
        }
        if let Some(c) = &cwd
            && (!c.starts_with('/') || c.split('/').any(|p| p == ".."))
        {
            return Err("cwd must be an absolute guest path without ..".into());
        }
        let mut list = self.rules.lock().unwrap();
        if let Some(r) = list.iter().find(|r| {
            r.action == action && r.tool == tool && r.args == args && r.cwd == cwd && r.workspace == workspace
        }) {
            return Ok(r.clone());
        }
        let id = list.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        let r = Rule { id, action: action.into(), tool: tool.into(), args, cwd, workspace, created_at: now() };
        list.push(r.clone());
        self.save(&list)?;
        Ok(r)
    }

    pub fn remove(&self, id: u64) -> Result<bool, String> {
        let mut list = self.rules.lock().unwrap();
        let n = list.len();
        list.retain(|r| r.id != id);
        if list.len() == n {
            return Ok(false);
        }
        self.save(&list)?;
        Ok(true)
    }

    /// `(allow, reason)`: deny wins; no matching allow is a deny.
    pub fn check(&self, ws: &str, tool: &str, args: &[String], cwd: &str) -> (bool, String) {
        let list = self.rules.lock().unwrap();
        let hit = |r: &&Rule| {
            r.tool == tool
                && r.workspace.as_deref().is_none_or(|w| w == ws)
                && r.cwd.as_deref().is_none_or(|c| under(c, cwd))
                && args_match(&r.args, args)
        };
        if let Some(r) = list.iter().filter(|r| r.action == "deny").find(hit) {
            return (false, format!("denied by rule {}", r.id));
        }
        if let Some(r) = list.iter().filter(|r| r.action == "allow").find(hit) {
            return (true, format!("rule {}", r.id));
        }
        (false, "no allow rule matches".into())
    }

    fn audit(&self, c: &Caller, argv: &[String], cwd: &str, verdict: &str, reason: &str, exit: Option<i32>) {
        let line = serde_json::json!({
            "ts": now(), "workspace": c.id, "name": c.name, "uid": c.owner_uid,
            "tool": argv.first(), "args": argv.get(1..).unwrap_or(&[]), "cwd": cwd,
            "verdict": verdict, "reason": reason, "exit": exit,
        });
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log) {
            let _ = writeln!(f, "{line}");
        }
    }

    /// The last `limit` audit lines, newest first.
    pub fn recent(&self, limit: usize) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str(l).ok())
            .take(limit)
            .collect()
    }

    /// Listen for one workspace's calls on `<vsock socket>_1025`.
    pub fn listen(
        self: &std::sync::Arc<Self>,
        vsock_socket: &Path,
        ws_id: &str,
        lookup: impl Fn() -> Option<Caller> + Send + Sync + 'static,
    ) {
        let mut name = vsock_socket.as_os_str().to_owned();
        name.push(format!("_{}", msks_agent_proto::HOST_TOOL_PORT));
        let path = PathBuf::from(name);
        let _ = std::fs::remove_file(&path);
        let Ok(l) = tokio::net::UnixListener::bind(&path) else {
            tracing::warn!("host tools: cannot listen on {}", path.display());
            return;
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        if let Some(old) = self.cancels.lock().unwrap().insert(ws_id.to_string(), cancel.clone()) {
            old.cancel();
        }
        let me = self.clone();
        let lookup = std::sync::Arc::new(lookup);
        tokio::spawn(async move {
            loop {
                let s = tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = l.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
                };
                let (me, lookup) = (me.clone(), lookup.clone());
                tokio::spawn(async move {
                    let c = tokio::task::spawn_blocking(move || lookup()).await.ok().flatten();
                    if let Some(c) = c {
                        let _ = tokio::time::timeout(CALL_TIMEOUT + Duration::from_secs(5), me.serve(&c, s)).await;
                    }
                });
            }
            let _ = std::fs::remove_file(&path);
        });
    }

    pub fn stop(&self, ws_id: &str) {
        if let Some(c) = self.cancels.lock().unwrap().remove(ws_id) {
            c.cancel();
        }
    }

    /// One call: read `Exec`, decide, run, stream, report `Exit`.
    pub async fn serve(&self, c: &Caller, mut s: tokio::net::UnixStream) {
        let mut buf = Vec::new();
        let exec: Exec = loop {
            match Frame::decode(&mut buf) {
                Ok(Some(f)) if f.kind == Kind::Exec => match f.parse() {
                    Ok(e) => break e,
                    Err(_) => return,
                },
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {}
            }
            let mut chunk = [0u8; 8192];
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let cwd = exec.cwd.clone().unwrap_or_default();
        let Some((tool, args)) = exec.argv.split_first() else {
            return;
        };
        if !valid_tool(tool) || args.len() > MAX_ARGS {
            self.audit(c, &exec.argv, &cwd, "deny", "invalid call", None);
            return refuse(s, format!("{tool}: not a valid host tool call")).await;
        }
        let (ok, reason) = self.check(&c.id, tool, args, &cwd);
        if !ok {
            self.audit(c, &exec.argv, &cwd, "deny", &reason, None);
            return refuse(s, format!(
                "{tool}: not allowed on the host ({reason}). On the host: msks host-tool allow {tool} …"
            ))
            .await;
        }
        let Some(host_cwd) = map_cwd(&c.mounts, &cwd) else {
            self.audit(c, &exec.argv, &cwd, "deny", "cwd outside the shared directories", None);
            return refuse(s, format!("{tool}: run it from a directory shared with the host (cwd {cwd:?})")).await;
        };
        let Some(prog) = TOOL_DIRS
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| is_exec(p))
        else {
            self.audit(c, &exec.argv, &cwd, "deny", "not installed on the host", None);
            return refuse(s, format!("{tool}: not installed on the host")).await;
        };
        let code = match self.run(c, &prog, args, &host_cwd, s, buf).await {
            Ok(code) => code,
            Err(e) => {
                self.audit(c, &exec.argv, &cwd, "allow", &format!("failed: {e}"), None);
                return;
            }
        };
        self.audit(c, &exec.argv, &cwd, "allow", &reason, Some(code));
    }

    async fn run(
        &self,
        c: &Caller,
        prog: &Path,
        args: &[String],
        cwd: &Path,
        s: tokio::net::UnixStream,
        mut pending: Vec<u8>,
    ) -> Result<i32, String> {
        let acct = account(c.owner_uid).ok_or("no such account on the host")?;
        let mut cmd = tokio::process::Command::new(prog);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", TOOL_DIRS.join(":"))
            .env("HOME", &acct.home)
            .env("USER", &acct.name)
            .env("LOGNAME", &acct.name)
            .env("LANG", "C.UTF-8")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: a pre_exec closure may only use async-signal-safe calls;
        // setgroups/setgid/setuid are.
        let euid = unsafe { libc::geteuid() };
        if euid == 0 {
            let (uid, gid, groups) = (acct.uid, acct.gid, acct.groups.clone());
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setgroups(groups.len(), groups.as_ptr()) != 0
                        || libc::setgid(gid) != 0
                        || libc::setuid(uid) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        } else if euid != c.owner_uid {
            return Err("the daemon cannot act as the workspace owner".into());
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let (mut rd, wr) = s.into_split();
        let wr = std::sync::Arc::new(tokio::sync::Mutex::new(wr));
        let mut stdin = child.stdin.take();
        let mut pumps = Vec::new();
        for (kind, mut out) in [
            (Kind::Stdout, Box::new(child.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            (Kind::Stderr, Box::new(child.stderr.take().unwrap())),
        ] {
            let wr = wr.clone();
            pumps.push(tokio::spawn(async move {
                let mut b = vec![0u8; 16384];
                loop {
                    match out.read(&mut b).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if wr.lock().await.write_all(&Frame::new(kind, &b[..n]).encode()).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }));
        }
        // Stdin frames (and a guest that hangs up: stop the tool) while it runs.
        let feed = async {
            loop {
                while let Ok(Some(f)) = Frame::decode(&mut pending) {
                    match f.kind {
                        Kind::Stdin => {
                            if let Some(i) = stdin.as_mut() {
                                let _ = i.write_all(&f.payload).await;
                            }
                        }
                        Kind::Eof => drop(stdin.take()),
                        _ => {}
                    }
                }
                let mut chunk = [0u8; 16384];
                match rd.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => pending.extend_from_slice(&chunk[..n]),
                }
            }
        };
        let status = tokio::select! {
            r = child.wait() => r.map_err(|e| e.to_string())?,
            _ = feed => {
                let _ = child.kill().await;
                return Err("the guest hung up".into());
            }
            _ = tokio::time::sleep(CALL_TIMEOUT) => {
                let _ = child.kill().await;
                return Err("timed out".into());
            }
        };
        for p in pumps {
            let _ = p.await;
        }
        use std::os::unix::process::ExitStatusExt;
        let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        let _ = wr.lock().await.write_all(&Frame::exit(code).encode()).await;
        Ok(code)
    }
}

async fn refuse(mut s: tokio::net::UnixStream, msg: String) {
    let _ = s.write_all(&Frame::new(Kind::Error, msg.into_bytes()).encode()).await;
    let _ = s.write_all(&Frame::exit(126).encode()).await;
    // Close cleanly. The guest keeps sending Stdin/Eof frames that nobody
    // reads; closing a socket with unread data can reset the connection and
    // drop the refusal still queued for the guest (a rare empty stderr).
    let _ = s.shutdown().await;
    let mut sink = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while matches!(tokio::io::AsyncReadExt::read(&mut s, &mut sink).await, Ok(n) if n > 0) {}
    })
    .await;
}

fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

struct Account {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
    name: String,
    home: String,
}

fn account(uid: u32) -> Option<Account> {
    use std::ffi::CStr;
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 8192];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwuid_r fills `pw` from our own buffer.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr().cast(), buf.len(), &mut res) };
    if rc != 0 || res.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned();
    let home = unsafe { CStr::from_ptr(pw.pw_dir) }.to_string_lossy().into_owned();
    let mut n: libc::c_int = 64;
    let mut groups = vec![0 as libc::gid_t; n as usize];
    // SAFETY: `groups` holds `n` entries.
    let got = unsafe { libc::getgrouplist(pw.pw_name, pw.pw_gid, groups.as_mut_ptr(), &mut n) };
    if got < 0 {
        groups = vec![pw.pw_gid];
    } else {
        groups.truncate(n as usize);
    }
    Some(Account { uid, gid: pw.pw_gid, groups, name, home })
}

// ---- API ----

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::api::{ApiError, ApiResult, Shared};
use crate::auth::Caller as Who;

pub async fn list(State(st): Shared, _who: Who) -> Json<Value> {
    Json(json!({"rules": st.host_tools.list()}))
}

#[derive(Deserialize)]
pub struct NewRule {
    action: String,
    tool: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
}

pub async fn add(State(st): Shared, who: Who, Json(b): Json<NewRule>) -> ApiResult<Json<Rule>> {
    who.operator_only()?;
    let ws = match b.workspace.filter(|r| !r.is_empty()) {
        None => None,
        Some(r) => Some(crate::api::workspace_or_404(&st, r, who.viewer()).await?.id),
    };
    st.host_tools
        .add(&b.action, &b.tool, b.args, b.cwd, ws)
        .map(Json)
        .map_err(|m| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, m))
}

pub async fn remove(State(st): Shared, who: Who, UrlPath(id): UrlPath<u64>) -> ApiResult<Json<Value>> {
    who.operator_only()?;
    if !st.host_tools.remove(id).map_err(ApiError::internal)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such rule"));
    }
    Ok(Json(json!({"removed": id})))
}

#[derive(Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    limit: Option<usize>,
}

pub async fn log(State(st): Shared, who: Who, Query(q): Query<LogQuery>) -> ApiResult<Json<Value>> {
    who.operator_only()?;
    Ok(Json(json!({"calls": st.host_tools.recent(q.limit.unwrap_or(50).min(1000))})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn argument_patterns() {
        assert!(args_match(&s(&[]), &s(&[])));
        assert!(!args_match(&s(&[]), &s(&["x"])));
        assert!(args_match(&s(&["status"]), &s(&["status"])));
        assert!(!args_match(&s(&["status"]), &s(&["status", "-s"])));
        assert!(args_match(&s(&["log", "**"]), &s(&["log"])), "** may match nothing");
        assert!(args_match(&s(&["log", "**"]), &s(&["log", "-1", "x"])));
        assert!(args_match(&s(&["commit", "-m", "*"]), &s(&["commit", "-m", "hi"])));
        assert!(args_match(&s(&["--format=*"]), &s(&["--format=%H"])));
        assert!(!args_match(&s(&["push"]), &s(&["pull"])));
    }

    #[test]
    fn cwd_maps_only_inside_a_share() {
        let m = vec![("/w/a".to_string(), "/home/u/a".to_string()), ("/w/a/sub".to_string(), "/srv/s".to_string())];
        assert_eq!(map_cwd(&m, "/w/a"), Some(PathBuf::from("/home/u/a/")));
        assert_eq!(map_cwd(&m, "/w/a/x/y"), Some(PathBuf::from("/home/u/a/x/y")));
        assert_eq!(map_cwd(&m, "/w/a/sub/z"), Some(PathBuf::from("/srv/s/z")));
        assert_eq!(map_cwd(&m, "/w/ab"), None);
        assert_eq!(map_cwd(&m, "/w/a/../b"), None);
        assert_eq!(map_cwd(&m, "/etc"), None);
        assert_eq!(map_cwd(&m, "rel"), None);
    }

    #[test]
    fn rules_deny_wins_and_default_is_deny() {
        let d = tempfile::tempdir().unwrap();
        let h = HostTools::load(d.path());
        assert!(!h.check("w", "git", &s(&["status"]), "/w").0);
        h.add("allow", "git", s(&["status"]), None, None).unwrap();
        h.add("allow", "git", s(&["log", "**"]), Some("/w".into()), Some("w1".into())).unwrap();
        assert!(h.check("w", "git", &s(&["status"]), "/w/x").0);
        assert!(!h.check("w", "git", &s(&["push"]), "/w").0);
        assert!(!h.check("w", "git", &s(&["log"]), "/w").0, "log rule is for w1 only");
        assert!(h.check("w1", "git", &s(&["log", "-1"]), "/w/sub").0);
        assert!(!h.check("w1", "git", &s(&["log", "-1"]), "/other").0);
        h.add("deny", "git", s(&["status"]), None, None).unwrap();
        assert!(!h.check("w", "git", &s(&["status"]), "/w").0);
        assert!(h.add("allow", "../bin/sh", vec![], None, None).is_err());
        assert!(h.add("allow", "git", s(&["**", "x"]), None, None).is_err());
        // Persisted.
        assert_eq!(HostTools::load(d.path()).list().len(), 3);
    }

    #[tokio::test]
    async fn a_call_runs_as_allowed_and_is_audited() {
        let d = tempfile::tempdir().unwrap();
        let share = d.path().join("share");
        std::fs::create_dir(&share).unwrap();
        let h = std::sync::Arc::new(HostTools::load(d.path()));
        h.add("allow", "echo", s(&["**"]), None, None).unwrap();
        h.add("allow", "pwd", vec![], None, None).unwrap();
        let uid = unsafe { libc::geteuid() };
        let mk = || Caller {
            id: "w1".into(),
            name: "box".into(),
            owner_uid: uid,
            mounts: vec![("/work".into(), share.display().to_string())],
        };
        async fn call(h: &HostTools, c: &Caller, argv: &[&str], cwd: &str) -> (String, i32) {
            let (a, b) = tokio::net::UnixStream::pair().unwrap();
            let ex = Exec { argv: argv.iter().map(|x| x.to_string()).collect(), cwd: Some(cwd.into()), ..Default::default() };
            let mut a = a;
            a.write_all(&Frame::json(Kind::Exec, &ex).encode()).await.unwrap();
            a.write_all(&Frame::new(Kind::Eof, Vec::new()).encode()).await.unwrap();
            h.serve(c, b).await;
            let mut buf = Vec::new();
            a.read_to_end(&mut buf).await.unwrap();
            let (mut out, mut code) = (String::new(), -1);
            while let Ok(Some(f)) = Frame::decode(&mut buf) {
                match f.kind {
                    Kind::Stdout | Kind::Error => out += &String::from_utf8_lossy(&f.payload),
                    Kind::Exit => code = f.parse::<msks_agent_proto::Exit>().unwrap().code,
                    _ => {}
                }
            }
            (out, code)
        }
        let c = mk();
        let (out, code) = call(&h, &c, &["echo", "hi", "there"], "/work").await;
        assert_eq!((out.as_str(), code), ("hi there\n", 0));
        let (out, code) = call(&h, &c, &["pwd"], "/work").await;
        assert_eq!(code, 0);
        assert_eq!(out.trim(), share.display().to_string());
        // Not allowed, outside a share, not a name.
        let (out, code) = call(&h, &c, &["id"], "/work").await;
        assert_eq!(code, 126);
        assert!(out.contains("not allowed"), "{out}");
        let (out, code) = call(&h, &c, &["pwd"], "/etc").await;
        assert_eq!(code, 126);
        assert!(out.contains("shared with the host"), "{out}");
        let (_, code) = call(&h, &c, &["/bin/echo", "x"], "/work").await;
        assert_eq!(code, 126);
        let log = h.recent(10);
        assert_eq!(log.len(), 5);
        assert_eq!(log[4]["verdict"], "allow");
        assert_eq!(log[4]["exit"], 0);
        assert_eq!(log[2]["verdict"], "deny");
    }
}
