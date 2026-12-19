//! `msks` with no arguments: a full-screen view of the sandboxes, their
//! network log and rules. Own terminal layer (termios, alternate screen,
//! SGR mouse, diff drawing); no TUI crates.

pub mod app;
pub mod input;
pub mod screen;
pub mod view;

use crate::client::Client;
use crate::forward::{RawTty, terminal_size};
use anyhow::{Result, bail};
use app::*;
use hyper::Method;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h";
const LEAVE: &str = "\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l";

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn parse_workspaces(v: &Value) -> Vec<Ws> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|w| {
                    let raw = match &w["mounts"] {
                        Value::String(t) => serde_json::from_str(t).unwrap_or(Value::Null),
                        o => o.clone(),
                    };
                    let mounts = raw
                        .as_array()
                        .map(|m| {
                            m.iter()
                                .map(|x| (s(x, "host"), s(x, "guest"), s(x, "mode")))
                                .collect()
                        })
                        .unwrap_or_default();
                    Ws {
                        id: s(w, "id"),
                        name: match s(w, "name") {
                            n if n.is_empty() => s(w, "id"),
                            n => n,
                        },
                        status: s(w, "status"),
                        mode: s(w, "egress_mode"),
                        allow: w["egress_allowlist"]
                            .as_array()
                            .map(|l| {
                                l.iter()
                                    .filter_map(|h| h.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        mounts,
                        cpus: w["cpus"].as_u64().unwrap_or(1),
                        mem_mib: w["mem_mib"].as_u64().unwrap_or(0),
                        root_mib: w["root_mib"].as_u64().unwrap_or(0),
                        home_mib: w["home_mib"].as_u64().unwrap_or(0),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One row per host: hits, last time, and the verdict of the newest request.
pub fn aggregate(v: &Value) -> Vec<LogRow> {
    let mut by: HashMap<String, LogRow> = HashMap::new();
    let mut newest: HashMap<String, f64> = HashMap::new();
    for r in v.as_array().into_iter().flatten() {
        let host = s(r, "dest_host");
        let t = r["requested_at"].as_f64().unwrap_or(0.0);
        let verdict = match s(r, "decision").as_str() {
            "allowed" => Verdict::Allowed,
            "pending" => Verdict::Pending,
            _ => Verdict::Blocked,
        };
        let row = by.entry(host.clone()).or_insert(LogRow {
            host: host.clone(),
            hits: 0,
            last: 0.0,
            verdict,
            pending_id: None,
        });
        row.hits += 1;
        if t >= row.last {
            row.last = t;
            row.verdict = verdict;
        }
        if verdict == Verdict::Pending && t >= *newest.get(&host).unwrap_or(&0.0) {
            newest.insert(host, t);
            row.pending_id = r["id"]
                .as_str()
                .map(String::from)
                .or_else(|| r["id"].as_i64().map(|n| n.to_string()));
        }
    }
    let mut out: Vec<LogRow> = by.into_values().collect();
    for r in &mut out {
        if r.verdict != Verdict::Pending {
            r.pending_id = None;
        }
    }
    out.sort_by(|a, b| b.last.total_cmp(&a.last).then(a.host.cmp(&b.host)));
    out
}

fn samples(v: &Value) -> Vec<Sample> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let a = r.as_array()?;
            Some([
                a.first()?.as_f64()?,
                a.get(1)?.as_f64()?,
                a.get(2)?.as_f64()?,
                a.get(3)?.as_f64()?,
            ])
        })
        .collect()
}

/// `GET /api/v1/stats/history` → host figures and per-workspace samples.
pub fn parse_history(v: &Value) -> (Host, HashMap<String, Vec<Sample>>, f64) {
    let h = &v["host"];
    let host = Host {
        cpus: h["cpus"].as_u64().unwrap_or(0),
        load1: h["load1"].as_f64().unwrap_or(0.0),
        mem_total: h["mem_total"].as_u64().unwrap_or(0),
        mem_available: h["mem_available"].as_u64().unwrap_or(0),
        disk_total: h["disk_total"].as_u64().unwrap_or(0),
        disk_free: h["disk_free"].as_u64().unwrap_or(0),
        samples: samples(&h["samples"]),
    };
    let ws = v["workspaces"]
        .as_object()
        .map(|m| m.iter().map(|(k, x)| (k.clone(), samples(x))).collect())
        .unwrap_or_default();
    (host, ws, v["now"].as_f64().unwrap_or(0.0))
}

pub fn parse_procs(v: &Value) -> Vec<Proc> {
    v["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| Proc {
            pid: p["pid"].as_u64().unwrap_or(0),
            cpu_pct: p["cpu_pct"].as_f64().unwrap_or(0.0),
            rss_bytes: p["rss_bytes"].as_u64().unwrap_or(0),
            name: s(p, "name"),
        })
        .collect()
}

pub fn parse_disk(v: &Value) -> DiskInfo {
    let n = |x: &Value, k: &str| x[k].as_u64().unwrap_or(0);
    let mut d = DiskInfo::default();
    for (key, label) in [
        ("root", "root disk"),
        ("home", "home volume"),
        ("image", "base image"),
        ("snapshot", "snapshot"),
    ] {
        let e = &v["host"][key];
        if e.is_object() {
            d.host.push((
                label.into(),
                n(e, "used_bytes"),
                n(e, "max_bytes"),
                e["shared"].as_bool().unwrap_or(false),
            ));
        }
    }
    for f in v["guest"]["filesystems"].as_array().into_iter().flatten() {
        d.fs.push((s(f, "mount"), n(f, "total_bytes"), n(f, "used_bytes")));
    }
    for e in v["guest"]["dirs"].as_array().into_iter().flatten() {
        d.dirs.push((s(e, "path"), n(e, "bytes")));
    }
    d.guest_error = v["guest_error"].as_str().map(String::from);
    d
}

/// GET that reports the daemon's `detail` when it refuses.
async fn fetch_json(c: &Client, path: &str) -> Result<Value, String> {
    match c.request(Method::GET, path, None).await {
        Ok((200, v)) => Ok(v),
        Ok((_, v)) => Err(v["detail"]
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| v["detail"].to_string())),
        Err(e) => Err(e.to_string()),
    }
}

enum Msg {
    Procs(String, Result<Vec<Proc>, String>),
    Disk(String, Result<DiskInfo, String>),
}

async fn get(c: &Client, path: &str) -> Option<Value> {
    match c.request(Method::GET, path, None).await {
        Ok((200, v)) => Some(v),
        _ => None,
    }
}

struct Prev(HashMap<String, (f64, Instant)>);

async fn refresh(c: &Client, app: &mut App, prev: &mut Prev) {
    if let Some(v) = get(c, "/api/v1/workspaces").await {
        app.set_workspaces(parse_workspaces(&v));
    }
    if let Some(v) = get(c, "/api/v1/stats").await {
        let now = Instant::now();
        app.stats.clear();
        for r in v.as_array().into_iter().flatten() {
            let id = s(r, "id");
            let cpu = r["cpu_seconds"].as_f64().unwrap_or(0.0);
            let pct = prev.0.get(&id).and_then(|(c0, t0)| {
                let dt = now.duration_since(*t0).as_secs_f64();
                (dt > 0.2).then(|| ((cpu - c0) / dt * 100.0).max(0.0))
            });
            prev.0.insert(id.clone(), (cpu, now));
            app.stats.insert(
                id,
                Stat {
                    rss_bytes: r["rss_bytes"].as_u64().unwrap_or(0),
                    cpu_seconds: cpu,
                    uptime_seconds: r["uptime_seconds"].as_f64().unwrap_or(0.0),
                    disk_bytes: r["disk_bytes"].as_u64().unwrap_or(0),
                    cpu_pct: pct,
                },
            );
        }
        prev.0.retain(|id, _| app.stats.contains_key(id));
    }
    let q = match app.current() {
        Some(w) if app.mode != Mode::Host => format!("?id={}", w.id),
        _ => String::new(),
    };
    if let Some(v) = get(c, &format!("/api/v1/stats/history{q}")).await {
        let (host, ws, now) = parse_history(&v);
        app.host = Some(host);
        app.hist_now = now;
        for (id, sm) in ws {
            app.hist.insert(id, sm);
        }
    }
    if let Some(w) = app.current()
        && let Some(v) = get(
            c,
            &format!("/api/v1/workspaces/{}/egress/requests?limit=500", w.id),
        )
        .await
    {
        app.set_log(aggregate(&v));
    }
    if (app.mode == Mode::Global || matches!(app.mode, Mode::Prompt(..)))
        && let Some(v) = get(c, "/api/v1/policy").await
    {
        app.global = v["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| Rule {
                id: r["id"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| r["id"].to_string()),
                action: s(r, "action"),
                rule: s(r, "rule"),
                workspace: r["workspace"].as_str().map(String::from),
            })
            .collect();
        app.global_sel = app.global_sel.min(app.global.len().saturating_sub(1));
    }
}

/// Wait for input up to `ms`, then read what is there.
fn poll_read(ms: i32) -> Vec<u8> {
    let mut fd = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; read into a local buffer of the stated size.
    unsafe {
        if libc::poll(&mut fd, 1, ms) > 0 && fd.revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 512];
            let n = libc::read(0, buf.as_mut_ptr().cast(), buf.len());
            if n > 0 {
                return buf[..n as usize].to_vec();
            }
            if n == 0 {
                return vec![0x03]; // stdin closed: leave like ^c
            }
        }
    }
    Vec::new()
}

fn write_out(t: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(t.as_bytes());
    let _ = o.flush();
}

/// Restores the terminal on every way out.
struct Guard(Option<RawTty>);

impl Guard {
    fn enter() -> Self {
        let g = Guard(Some(RawTty::enter()));
        write_out(ENTER);
        g
    }
    /// Hands the terminal to a child. It stays on the alternate screen
    /// (cleared) so nothing the child prints lands in the shell's history.
    fn suspend(&mut self) {
        write_out("\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[0m\x1b[2J\x1b[H");
        self.0 = None;
    }
    fn resume(&mut self) {
        self.0 = Some(RawTty::enter());
        // The child (an agent with its own full-screen UI) may have left the
        // alternate screen: enter it again.
        // Whatever it printed on the normal screen on its way out (an
        // agent's "resume this session" line) is erased: back to the cursor
        // saved on entering, clear below, and enter again.
        write_out("\x1b[?1049l\x1b[?1048l\x1b[J\x1b[?1049h\x1b[2J\x1b[?25l\x1b[?1000h\x1b[?1006h");
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        write_out(LEAVE);
    }
}

pub async fn run(c: &Client) -> Result<()> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the interface needs a terminal; try `msks --help`");
    }
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let mut app = App::new(cwd);
    // Only the operator may read the global rules (the daemon answers 403 to the rest).
    app.operator = get(c, "/api/v1/policy").await.is_some();
    let mut prev = Prev(HashMap::new());
    let mut guard = Guard::enter();
    let mut shown: Option<screen::Screen> = None;
    let mut pending = Vec::new();
    let mut last = Instant::now() - Duration::from_secs(60);
    screen::set_depth(screen::detect_depth(
        std::env::var("NO_COLOR").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
        std::env::var("COLORTERM").ok().as_deref(),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
    let (mut busy_p, mut busy_d) = (false, false);
    let mut last_procs = Instant::now() - Duration::from_secs(60);
    loop {
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Procs(id, r) => {
                    busy_p = false;
                    app.procs = (id, r.map_or_else(Fetch::Failed, Fetch::Ready));
                }
                Msg::Disk(id, r) => {
                    busy_d = false;
                    app.disk = (id, r.map_or_else(Fetch::Failed, Fetch::Ready));
                }
            }
        }
        if app.mode == Mode::Normal
            && let Some(w) = app.current().filter(|w| w.running()).cloned()
        {
            let now = std::mem::take(&mut app.fetch_now);
            if app.tab == T_PROC
                && !busy_p
                && (now || app.procs.0 != w.id || last_procs.elapsed() > Duration::from_secs(5))
            {
                busy_p = true;
                last_procs = Instant::now();
                if app.procs.0 != w.id {
                    app.procs = (w.id.clone(), Fetch::Loading);
                }
                let (c2, tx2) = (c.clone(), tx.clone());
                tokio::spawn(async move {
                    let r =
                        fetch_json(&c2, &format!("/api/v1/workspaces/{}/usage/procs", w.id)).await;
                    let _ = tx2.send(Msg::Procs(w.id, r.map(|v| parse_procs(&v))));
                });
            } else if app.tab == T_DISK && !busy_d && (now || app.disk.0 != w.id) {
                busy_d = true;
                if app.disk.0 != w.id || !matches!(app.disk.1, Fetch::Ready(_)) {
                    app.disk = (w.id.clone(), Fetch::Loading);
                }
                let (c2, tx2) = (c.clone(), tx.clone());
                tokio::spawn(async move {
                    let r =
                        fetch_json(&c2, &format!("/api/v1/workspaces/{}/usage/disk", w.id)).await;
                    let _ = tx2.send(Msg::Disk(w.id, r.map(|v| parse_disk(&v))));
                });
            }
        }
        let (rows, cols) = terminal_size().unwrap_or((24, 80));
        app.layout(cols, rows);
        let mut scr = screen::Screen::new(cols, rows);
        view::draw(&app, &mut scr);
        let out = scr.diff(shown.as_ref());
        if !out.is_empty() {
            write_out(&out);
        }
        shown = Some(scr);
        if last.elapsed() > Duration::from_secs(2) {
            let ok = tokio::time::timeout(Duration::from_secs(2), refresh(c, &mut app, &mut prev))
                .await
                .is_ok();
            last = Instant::now();
            if !ok {
                app.msg = "the daemon is not answering".into();
                last += Duration::from_secs(3);
            }
        }
        let bytes = tokio::task::spawn_blocking(|| poll_read(250)).await?;
        let idle = bytes.is_empty();
        pending.extend(bytes);
        let mut act = Vec::new();
        for k in input::parse(&mut pending, idle) {
            act.push(app.key(k));
        }
        for a in act {
            match apply(c, &mut app, a, &mut guard).await {
                Flow::Quit => return Ok(()),
                Flow::Redraw => shown = None,
                Flow::Go => {}
            }
            last = Instant::now() - Duration::from_secs(60);
        }
    }
}

/// Runs `msks <args>` without touching the terminal, with a spinner box
/// over the interface meanwhile. Returns (success, stdout, stderr).
async fn quiet(app: &mut App, title: &str, args: Vec<String>) -> (bool, String, String) {
    app.mode = Mode::Busy(title.to_string());
    let job = tokio::task::spawn_blocking(move || {
        std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .output()
        })
    });
    tokio::pin!(job);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let res = loop {
        tokio::select! {
            r = &mut job => break r,
            _ = tick.tick() => {
                app.spin += 1;
                let (rows, cols) = terminal_size().unwrap_or((24, 80));
                app.layout(cols, rows);
                let mut scr = screen::Screen::new(cols, rows);
                view::draw(app, &mut scr);
                write_out(&scr.diff(None));
            }
        }
    };
    app.mode = Mode::Normal;
    match res {
        Ok(Ok(o)) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        ),
        Ok(Err(e)) => (false, String::new(), e.to_string()),
        Err(e) => (false, String::new(), e.to_string()),
    }
}

/// The text of a command's output as lines for a box, without ANSI colors.
fn plain_lines(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut esc = false;
    let mut line = String::new();
    for ch in s.chars() {
        match ch {
            '\x1b' => esc = true,
            _ if esc => esc = !ch.is_ascii_alphabetic(),
            '\n' => out.push(std::mem::take(&mut line)),
            '\r' => {}
            _ => line.push(ch),
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out
}

enum Flow {
    Go,
    Redraw,
    Quit,
}

async fn call(c: &Client, m: Method, path: &str, body: Option<Value>) -> String {
    match c.request(m, path, body).await {
        Ok((st, _)) if st < 300 => String::new(),
        Ok((st, v)) => format!(
            "{st}: {}",
            v["detail"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| v["detail"].to_string())
        ),
        Err(e) => e.to_string(),
    }
}

async fn apply(c: &Client, app: &mut App, a: Action, guard: &mut Guard) -> Flow {
    let ws = |id: &str, tail: &str| format!("/api/v1/workspaces/{id}{tail}");
    match a {
        Action::None | Action::Refresh => {}
        Action::Quit => return Flow::Quit,
        Action::Child(args) => {
            guard.suspend();
            let pause = matches!(args[0].as_str(), "inspect" | "diagnose");
            let status = std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).args(&args).status());
            let failed = !matches!(&status, Ok(s) if s.success());
            if pause || failed {
                if failed {
                    eprintln!("\n`msks {}` did not finish cleanly.", args.join(" "));
                }
                eprint!("\nPress Enter to return… ");
                let mut l = String::new();
                let _ = std::io::stdin().read_line(&mut l);
            }
            guard.resume();
            return Flow::Redraw;
        }
        Action::Show(args) => {
            let title = args[0].clone();
            let (ok, out, err) = quiet(app, &format!("{title}…"), args).await;
            let mut lines = plain_lines(&out);
            if !ok || lines.is_empty() {
                lines.extend(plain_lines(&err));
            }
            app.mode = Mode::Text(title, lines);
            return Flow::Redraw;
        }
        Action::Create(args) => {
            let what = args.get(1).cloned().unwrap_or_default();
            let mut a = args;
            a.insert(0, "--json".into());
            a.push("--detach".into());
            let (ok, out, err) = quiet(app, &format!("creating a {what} sandbox…"), a).await;
            let name = serde_json::from_str::<Value>(out.trim())
                .ok()
                .and_then(|v| v["name"].as_str().map(String::from));
            match name {
                Some(n) if ok => {
                    return Box::pin(apply(c, app, Action::Child(vec!["agent".into(), n]), guard))
                        .await;
                }
                _ => {
                    let mut lines = plain_lines(&err);
                    if lines.is_empty() {
                        lines.push("it did not finish".into());
                    }
                    app.mode = Mode::Text("Could not create the sandbox".into(), lines);
                    return Flow::Redraw;
                }
            }
        }
        Action::Start(n) => app.msg = call(c, Method::POST, &ws(&n, "/start"), None).await,
        Action::Stop(n) => app.msg = call(c, Method::POST, &ws(&n, "/stop"), None).await,
        Action::Remove(n) => app.msg = call(c, Method::DELETE, &ws(&n, ""), None).await,
        Action::AllowHost {
            ws: id,
            host,
            pending,
        } => {
            app.msg = match pending {
                Some(rid) => {
                    call(
                        c,
                        Method::POST,
                        &ws(&id, &format!("/egress/requests/{rid}")),
                        Some(json!({"decision": "allow", "duration": "forever"})),
                    )
                    .await
                }
                None => {
                    put_list(c, app, &id, |l| {
                        if !l.contains(&host) {
                            l.push(host.clone());
                        }
                    })
                    .await
                }
            };
        }
        Action::RemoveFromList { ws: id, host } => {
            app.msg = put_list(c, app, &id, |l| l.retain(|h| *h != host)).await;
        }
        Action::BlockHost { ws: id, host } => {
            app.msg = call(
                c,
                Method::POST,
                "/api/v1/policy",
                Some(json!({"action": "deny", "rule": host, "workspace": id})),
            )
            .await;
        }
        Action::GlobalRule { action, rule } => {
            app.msg = call(
                c,
                Method::POST,
                "/api/v1/policy",
                Some(json!({"action": action, "rule": rule})),
            )
            .await;
        }
        Action::DeleteRule(id) => {
            app.msg = call(c, Method::DELETE, &format!("/api/v1/policy/{id}"), None).await
        }
    }
    Flow::Go
}

/// Rewrite a workspace's egress allow-list (the API replaces it whole).
async fn put_list(c: &Client, app: &App, id: &str, edit: impl FnOnce(&mut Vec<String>)) -> String {
    let Some(w) = app.wss.iter().find(|w| w.id == id) else {
        return "workspace gone".into();
    };
    let mode = if w.mode.is_empty() || w.mode == "allow" {
        "static".to_string()
    } else {
        w.mode.clone()
    };
    let mut list = w.allow.clone();
    edit(&mut list);
    call(
        c,
        Method::PUT,
        &format!("/api/v1/workspaces/{id}/egress/policy"),
        Some(json!({"mode": mode, "allow_list": list, "confirm_empty": true})),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use input::{Key, parse};
    use screen::Screen;

    fn sample() -> App {
        let mut a = App::new("/home/u/proj".into());
        a.set_workspaces(parse_workspaces(&json!([
            {"id": "aaaaaaaaaa", "name": "claude-proj", "status": "running", "egress_mode": "static",
             "cpus": 2, "mem_mib": 2048, "root_mib": 4096, "home_mib": 8192,
             "egress_allowlist": ["github.com", "*.pypi.org"],
             "mounts": [{"host": "/home/u/proj", "guest": "/home/u/proj", "mode": "rw"}]},
            {"id": "bbbbbbbbbb", "name": "shell-x", "status": "stopped", "egress_mode": "allow",
             "egress_allowlist": [], "mounts": "[]"}
        ])));
        a.stats.insert(
            "aaaaaaaaaa".into(),
            Stat {
                rss_bytes: 200 << 20,
                cpu_seconds: 3.0,
                uptime_seconds: 125.0,
                disk_bytes: 1 << 30,
                cpu_pct: Some(7.0),
            },
        );
        let hist: Vec<Value> = (0..120)
            .map(|i| {
                json!([
                    1000.0 + i as f64 * 5.0,
                    (100 + i) as f64 * 1048576.0,
                    (i % 40) as f64,
                    1e9 + i as f64 * 1e6
                ])
            })
            .collect();
        let host: Vec<Value> = (0..120)
            .map(|i| json!([1000.0 + i as f64 * 5.0, (i % 60) as f64, 4e9, 1e11]))
            .collect();
        let (h, ws, now) = parse_history(&json!({"now": 1595.0, "host": {"cpus": 8, "load1": 0.5,
            "mem_total": 16000000000u64, "mem_available": 12000000000u64, "disk_total": 500000000000u64, "disk_free": 300000000000u64, "samples": host},
            "workspaces": {"aaaaaaaaaa": hist}}));
        a.host = Some(h);
        a.hist = ws;
        a.hist_now = now;
        a.set_log(aggregate(&json!([
            {"id": "1", "dest_host": "github.com", "dest_port": 443, "decision": "allowed", "requested_at": 100.0},
            {"id": "2", "dest_host": "github.com", "dest_port": 443, "decision": "allowed", "requested_at": 110.0},
            {"id": "3", "dest_host": "evil.test", "dest_port": 443, "decision": "denied", "requested_at": 120.0},
            {"id": "4", "dest_host": "new.test", "dest_port": 443, "decision": "pending", "requested_at": 130.0}
        ])));
        a
    }

    fn render(a: &mut App, w: u16, h: u16) -> Vec<String> {
        a.layout(w, h);
        let mut s = Screen::new(w, h);
        view::draw(a, &mut s);
        s.text()
    }

    fn keys(a: &mut App, b: &[u8]) -> Vec<Action> {
        parse(&mut b.to_vec(), true)
            .into_iter()
            .map(|k| a.key(k))
            .collect()
    }

    #[test]
    fn aggregates_the_log_by_host() {
        let a = sample();
        assert_eq!(a.log.len(), 3);
        assert_eq!(a.log[0].host, "new.test");
        assert_eq!(a.log[0].pending_id.as_deref(), Some("4"));
        let g = a.log.iter().find(|r| r.host == "github.com").unwrap();
        assert_eq!((g.hits, g.verdict), (2, Verdict::Allowed));
        assert_eq!(
            a.log
                .iter()
                .find(|r| r.host == "evil.test")
                .unwrap()
                .verdict,
            Verdict::Blocked
        );
    }

    #[test]
    fn renders_cards_and_the_log() {
        let mut a = sample();
        let cards = render(&mut a, 140, 30).join("\n");
        for want in ["navigate", "run", "create", "overview", "network", "quit"] {
            assert!(cards.contains(want), "missing {want:?} in\n{cards}");
        }
        keys(&mut a, b"\t4");
        let t = render(&mut a, 140, 30).join("\n");
        for want in [
            "claude-proj",
            "shell-x",
            "claude · /home/u/proj",
            "CPU 7% · RAM 200M · Disk 1G · up 2m",
            " stop ",
            " start ",
            " exec ",
            " remove ",
            " info ",
            "Resources",
            "Processes",
            "Net Log",
            "Net Rules (2)",
            "Folders (1)",
            "4 total · 2 allowed · 1 blocked",
            "github.com",
            "pending",
            "allow",
            "block",
            "Ctrl+s settings",
            "1/2 running",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn small_terminals_do_not_panic() {
        let mut a = sample();
        for tab in 0..TABS {
            a.tab = tab;
            for (w, h) in [(1, 1), (20, 5), (40, 10), (45, 12), (80, 24), (200, 60)] {
                render(&mut a, w, h);
            }
        }
        a.mode = Mode::Host;
        for (w, h) in [(40, 10), (60, 14), (80, 24), (200, 60)] {
            render(&mut a, w, h);
        }
    }

    #[test]
    fn resources_tab_charts_the_history() {
        let mut a = sample();
        let t = render(&mut a, 120, 40).join("\n");
        for want in [
            "CPU",
            "RAM",
            "DISK",
            "of 200% (2 vCPU)",
            "of 2G",
            "avg",
            "peak",
            "scale 0–",
            "-15m",
            "now",
            "2 vCPU",
            "█",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        // the charts use block glyphs and nothing else odd
        assert!(t.contains('▁') || t.contains('▂') || t.contains('▃'), "{t}");
        keys(&mut a, b"\tw"); // next window
        assert!(render(&mut a, 120, 40).join("\n").contains("-30m"));
    }

    #[test]
    fn resample_buckets_by_time() {
        let sm: Vec<Sample> = vec![
            [10.0, 1.0, 10.0, 0.0],
            [11.0, 1.0, 30.0, 0.0],
            [19.0, 1.0, 50.0, 0.0],
        ];
        let v = view::resample(&sm, 2, 20.0, 10.0, 5);
        assert_eq!(v.len(), 5);
        assert_eq!(v[0], Some(30.0)); // t=11 → bucket 0; t=10 is the edge, excluded
        assert_eq!(v[4], Some(50.0));
        assert_eq!(v[2], None);
    }

    #[test]
    fn parses_guest_figures() {
        let p = parse_procs(
            &json!({"processes": [{"pid": 7, "cpu_pct": 12.5, "rss_bytes": 4096, "name": "node"}]}),
        );
        assert_eq!(
            p,
            [Proc {
                pid: 7,
                cpu_pct: 12.5,
                rss_bytes: 4096,
                name: "node".into()
            }]
        );
        let d = parse_disk(&json!({
            "host": {"root": {"used_bytes": 5, "max_bytes": 10}, "image": {"used_bytes": 3, "max_bytes": 9, "shared": true}},
            "guest": {"filesystems": [{"mount": "/", "total_bytes": 100, "used_bytes": 40}],
                      "dirs": [{"path": "/usr", "bytes": 30}]}}));
        assert_eq!(d.host.len(), 2);
        assert!(d.host[1].3);
        assert_eq!(d.fs, [("/".to_string(), 100, 40)]);
        assert_eq!(d.dirs, [("/usr".to_string(), 30)]);
    }

    #[test]
    fn process_and_disk_tabs_render() {
        let mut a = sample();
        keys(&mut a, b"\t2");
        assert!(
            render(&mut a, 120, 30)
                .join("\n")
                .contains("Reading the guest")
        );
        a.procs = (
            "aaaaaaaaaa".into(),
            Fetch::Ready(vec![
                Proc {
                    pid: 1,
                    cpu_pct: 0.0,
                    rss_bytes: 1 << 20,
                    name: "init".into(),
                },
                Proc {
                    pid: 9,
                    cpu_pct: 55.0,
                    rss_bytes: 300 << 20,
                    name: "node server.js".into(),
                },
            ]),
        );
        let t = render(&mut a, 120, 30).join("\n");
        assert!(
            t.contains("2 processes") && t.contains("node server.js") && t.contains("55.0%"),
            "{t}"
        );
        keys(&mut a, b"s");
        assert!(a.by_mem);
        keys(&mut a, b"3");
        a.disk = (
            "aaaaaaaaaa".into(),
            Fetch::Ready(DiskInfo {
                host: vec![
                    ("root disk".into(), 1 << 28, 4 << 30, false),
                    ("base image".into(), 1 << 29, 1 << 30, true),
                ],
                fs: vec![("/".into(), 10 << 30, 2 << 30)],
                dirs: vec![("/usr".into(), 900 << 20), ("/var/cache".into(), 100 << 20)],
                guest_error: None,
            }),
        );
        let t = render(&mut a, 120, 36).join("\n");
        for want in [
            "On your disk",
            "root disk",
            "base image",
            "shared",
            "Inside the guest",
            "Largest directories",
            "/usr",
            "/var/cache",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn overview_ranks_by_the_chosen_column() {
        let mut a = sample();
        a.stats.insert(
            "bbbbbbbbbb".into(),
            Stat {
                rss_bytes: 1 << 30,
                cpu_seconds: 1.0,
                uptime_seconds: 5.0,
                disk_bytes: 1 << 20,
                cpu_pct: Some(1.0),
            },
        );
        assert_eq!(keys(&mut a, b"o"), [Action::Refresh]);
        assert_eq!(a.mode, Mode::Host);
        // by CPU: claude-proj (7%) first; by RAM: shell-x (1 GiB) first
        assert_eq!(a.ranking()[0], "aaaaaaaaaa");
        keys(&mut a, b"m");
        assert_eq!(a.ranking()[0], "bbbbbbbbbb");
        let t = render(&mut a, 120, 40).join("\n");
        for want in [
            "Host",
            "8 cores",
            "CPU",
            "RAM",
            "Disk",
            "NAME",
            "claude-proj",
            "shell-x",
            "sandboxes",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        keys(&mut a, b"\r"); // opens the top one's resources
        assert_eq!(
            (a.mode.clone(), a.tab, a.current().unwrap().id.clone()),
            (Mode::Normal, T_RES, "bbbbbbbbbb".into())
        );
    }

    /// `cargo test -p msks --bin msks dump_screens -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dump_screens() {
        let mut a = sample();
        for (name, keys_) in [
            ("resources", &b""[..]),
            ("disk", b"\t3"),
            ("overview", b"\x1b\x1b"),
        ] {
            keys(&mut a, keys_);
            if name == "overview" {
                a.mode = Mode::Host;
            }
            println!("=== {name}\n{}", render(&mut a, 120, 36).join("\n"));
        }
    }

    #[test]
    fn tabs_can_be_clicked() {
        let mut a = sample();
        a.layout(140, 30);
        let (lw, rw) = view::pane_widths(140);
        let x = (lw..140)
            .find(|x| view::tab_at(&a, *x, lw, rw) == Some(T_LOG))
            .unwrap();
        a.key(Key::Click(x, view::TOP + 1));
        assert_eq!(a.tab, T_LOG);
    }

    #[test]
    fn colors_follow_no_color() {
        use screen::{Color, Style};
        let mut s = Screen::new(10, 1);
        s.put(0, 0, "ab", Style::fg(Color::RED).on(Color::GREEN));
        screen::set_depth(2);
        assert!(s.diff(None).contains("38;5;203") && s.diff(None).contains("48;5;78"));
        screen::set_depth(1);
        let d = s.diff(None);
        assert!(!d.contains("5;203") && d.contains(";9"), "{d:?}");
        screen::set_depth(0);
        let d = s.diff(None);
        assert!(
            !d.contains("38;") && !d.contains("48;") && d.contains(";7"),
            "{d:?}"
        );
        screen::set_depth(2);
    }

    #[test]
    fn keys_drive_the_cards() {
        let mut a = sample();
        assert_eq!(keys(&mut a, b"\x1b[B"), [Action::None]);
        assert_eq!(a.current().unwrap().name, "shell-x");
        assert_eq!(keys(&mut a, b"\r"), [Action::None]); // stopped: no agent
        assert!(a.msg.contains("press s"));
        assert_eq!(keys(&mut a, b"s"), [Action::Start("shell-x".into())]);
        assert_eq!(keys(&mut a, b"\x1b[A"), [Action::None]);
        assert_eq!(
            keys(&mut a, b"\r"),
            [Action::Child(vec!["agent".into(), "claude-proj".into()])]
        );
        assert_eq!(
            keys(&mut a, b"e"),
            [Action::Child(vec![
                "shell".into(),
                "claude-proj".into(),
                "-t".into()
            ])]
        );
        assert_eq!(keys(&mut a, b"s"), [Action::Stop("claude-proj".into())]);
        assert_eq!(keys(&mut a, b"r"), [Action::None]);
        assert!(matches!(a.mode, Mode::Confirm(_)));
        assert_eq!(keys(&mut a, b"x"), [Action::None]);
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(keys(&mut a, b"r"), [Action::None]);
        assert_eq!(keys(&mut a, b"y"), [Action::Remove("claude-proj".into())]);
        assert_eq!(keys(&mut a, b"\x03"), [Action::Quit]);
    }

    #[test]
    fn log_keys_allow_and_block() {
        let mut a = sample();
        keys(&mut a, b"\t4");
        assert_eq!(a.focus, Focus::Detail);
        // newest first: new.test is pending
        assert_eq!(
            keys(&mut a, b"a"),
            [Action::AllowHost {
                ws: "aaaaaaaaaa".into(),
                host: "new.test".into(),
                pending: Some("4".into())
            }]
        );
        keys(&mut a, b"\x1b[B");
        assert_eq!(
            keys(&mut a, b"b"),
            [Action::BlockHost {
                ws: "aaaaaaaaaa".into(),
                host: "evil.test".into()
            }]
        );
        // open network: allow only warns
        keys(&mut a, b"\t\x1b[B\t4");
        a.set_log(aggregate(
            &json!([{"id": "9", "dest_host": "h.io", "decision": "denied", "requested_at": 1.0}]),
        ));
        assert_eq!(keys(&mut a, b"a"), [Action::None]);
        assert!(a.msg.contains("open"));
    }

    #[test]
    fn rules_tabs_and_prompt() {
        let mut a = sample();
        keys(&mut a, b"\t5");
        assert_eq!(a.tab, T_RULES);
        let t = render(&mut a, 140, 30).join("\n");
        assert!(
            t.contains("*.pypi.org") && t.contains("mode: static"),
            "{t}"
        );
        assert_eq!(keys(&mut a, b"\x1b[B"), [Action::None]);
        assert_eq!(
            keys(&mut a, b"d"),
            [Action::RemoveFromList {
                ws: "aaaaaaaaaa".into(),
                host: "*.pypi.org".into()
            }]
        );
        keys(&mut a, b"a");
        assert!(matches!(a.mode, Mode::Prompt(..)));
        keys(&mut a, b"x.io");
        assert_eq!(
            keys(&mut a, b"\r"),
            [Action::AllowHost {
                ws: "aaaaaaaaaa".into(),
                host: "x.io".into(),
                pending: None
            }]
        );
        keys(&mut a, b"\x1b[C");
        let t = render(&mut a, 140, 30).join("\n");
        assert!(t.contains("/home/u/proj → /home/u/proj (rw)"), "{t}");
    }

    #[test]
    fn create_wizard_builds_a_run_command() {
        let mut a = sample();
        keys(&mut a, b"c");
        assert!(
            render(&mut a, 100, 30)
                .join("\n")
                .contains("Create a sandbox")
        );
        keys(&mut a, b"\x7f\x7f\x7f\x7f\x7f\x7fcodex"); // the agent is typed
        keys(&mut a, b"\t");
        keys(&mut a, b"\x7f\x7f\x7f\x7fw");
        keys(&mut a, b"\t");
        keys(&mut a, b"nm");
        let r = keys(&mut a, b"\r");
        assert_eq!(
            r,
            [Action::Create(
                ["run", "codex", "/home/u/w", "--name", "nm"]
                    .map(String::from)
                    .to_vec()
            )]
        );
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn global_rules_screen() {
        let mut a = sample();
        assert_eq!(keys(&mut a, b"n"), [Action::Refresh]);
        a.global = vec![Rule {
            id: "7".into(),
            action: "deny".into(),
            rule: "bad.io".into(),
            workspace: None,
        }];
        assert!(
            render(&mut a, 100, 30)
                .join("\n")
                .contains("deny   bad.io (all)")
        );
        assert_eq!(keys(&mut a, b"d"), [Action::DeleteRule("7".into())]);
        keys(&mut a, b"b");
        keys(&mut a, b"z.io");
        assert_eq!(
            keys(&mut a, b"\r"),
            [Action::GlobalRule {
                action: "deny",
                rule: "z.io".into()
            }]
        );
        assert_eq!(a.mode, Mode::Global);
        keys(&mut a, b"\x1b");
        assert_eq!(a.mode, Mode::Normal);
    }

    #[test]
    fn mouse_clicks_select_and_press() {
        let mut a = sample();
        a.layout(110, 30);
        // second card, its button row, the "exec" button
        let y = view::TOP + view::card_h(30) + 4;
        let x = 12;
        assert_eq!(view::button_at(x, false), Some(1));
        // stopped: exec does nothing but say why
        assert_eq!(a.key(Key::Click(x, y)), Action::None);
        assert!(a.msg.contains("press s"));
        assert_eq!(a.current().unwrap().name, "shell-x");
    }
}
