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
    fn suspend(&mut self) {
        write_out(LEAVE);
        self.0 = None;
    }
    fn resume(&mut self) {
        self.0 = Some(RawTty::enter());
        write_out(ENTER);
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
    let mut prev = Prev(HashMap::new());
    let mut guard = Guard::enter();
    let mut shown: Option<screen::Screen> = None;
    let mut pending = Vec::new();
    let mut last = Instant::now() - Duration::from_secs(60);
    loop {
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
        let t = render(&mut a, 110, 30).join("\n");
        for want in [
            "claude-proj",
            "shell-x",
            "claude · /home/u/proj",
            "CPU 7% · RAM 200M · Disk 1G · up 2m",
            "[stop      ]",
            "[exec]",
            "[remove]",
            "[info]",
            "Network Log",
            "Network Rules (2)",
            "Filesystem Rules (1)",
            "4 total · 2 allowed · 1 blocked",
            "github.com",
            "pending",
            "^c quit",
            "Enter run",
            "c create",
            "n network",
            "Ctrl+s settings",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
    }

    #[test]
    fn small_terminals_do_not_panic() {
        let mut a = sample();
        for (w, h) in [(1, 1), (20, 5), (40, 10), (200, 60)] {
            render(&mut a, w, h);
        }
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
                "ssh".into(),
                "-t".into(),
                "claude-proj".into()
            ])]
        );
        assert_eq!(keys(&mut a, b"s"), [Action::Stop("claude-proj".into())]);
        assert_eq!(keys(&mut a, b"d"), [Action::None]);
        assert!(matches!(a.mode, Mode::Confirm(_)));
        assert_eq!(keys(&mut a, b"x"), [Action::None]);
        assert_eq!(a.mode, Mode::Normal);
        assert_eq!(keys(&mut a, b"d"), [Action::None]);
        assert_eq!(keys(&mut a, b"y"), [Action::Remove("claude-proj".into())]);
        assert_eq!(keys(&mut a, b"\x03"), [Action::Quit]);
    }

    #[test]
    fn log_keys_allow_and_block() {
        let mut a = sample();
        keys(&mut a, b"\t");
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
        keys(&mut a, b"\t\x1b[B\t");
        a.set_log(aggregate(
            &json!([{"id": "9", "dest_host": "h.io", "decision": "denied", "requested_at": 1.0}]),
        ));
        assert_eq!(keys(&mut a, b"a"), [Action::None]);
        assert!(a.msg.contains("open"));
    }

    #[test]
    fn rules_tabs_and_prompt() {
        let mut a = sample();
        keys(&mut a, b"\t\x1b[C");
        assert_eq!(a.tab, 1);
        let t = render(&mut a, 110, 30).join("\n");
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
        let t = render(&mut a, 110, 30).join("\n");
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
        keys(&mut a, b"\x1b[C"); // codex
        keys(&mut a, b"\t");
        keys(&mut a, b"\x7f\x7f\x7f\x7fw");
        keys(&mut a, b"\t");
        keys(&mut a, b"nm");
        let r = keys(&mut a, b"\r");
        assert_eq!(
            r,
            [Action::Child(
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
        let y = view::TOP + view::CARD_H + 4;
        let x = 19;
        assert_eq!(view::button_at(x), Some(1));
        assert_eq!(
            a.key(Key::Click(x, y)),
            Action::Child(vec!["ssh".into(), "-t".into(), "shell-x".into()])
        );
        assert_eq!(a.current().unwrap().name, "shell-x");
    }
}
