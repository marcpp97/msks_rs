//! Drawing: `App` → `Screen`. Pure, so tests can read the result as text.

use super::app::*;
use super::screen::{Color, Screen, Style, clip, str_width};

pub const TOP: u16 = 2;
pub const CARD_H: u16 = 6;

pub fn pane_widths(cols: u16) -> (u16, u16) {
    let l = (cols * 2 / 5).clamp(30.min(cols), 52.min(cols));
    (l, cols - l)
}

pub fn cards_visible(rows: u16) -> usize {
    (rows.saturating_sub(TOP + 1) / CARD_H) as usize
}

const BTN_X: u16 = 3;

/// Which card button sits at column `x` (the card's fourth line).
pub fn button_at(x: u16) -> Option<usize> {
    let mut at = BTN_X;
    for (i, b) in BUTTONS.iter().enumerate() {
        let w = (b.chars().count() + 2) as u16;
        if x >= at && x < at + w {
            return Some(i);
        }
        at += w + 1;
    }
    None
}

const OK: Style = Style::fg(Color::Green);
const BAD: Style = Style::fg(Color::Red);
const WARN: Style = Style::fg(Color::Yellow);
const DIM: Style = Style::fg(Color::Gray);
const BOLD: Style = Style::fg(Color::Default).bold();
const SEL: Style = Style::fg(Color::Cyan).bold();

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// `200M`, `1.5G`: for the tight spots.
pub fn short_bytes(b: u64) -> String {
    let h = human_bytes(b);
    let (n, u) = h.split_once(' ').unwrap_or((&h, ""));
    let n = n.strip_suffix(".0").unwrap_or(n);
    format!("{n}{}", u.chars().next().unwrap_or('B'))
}

pub fn human_secs(s: f64) -> String {
    let s = s as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    }
}

/// `MM-DD HH:MM:SS` in local time.
pub fn stamp(t: f64) -> String {
    // SAFETY: localtime_r fills the caller's struct from a plain time_t.
    unsafe {
        let secs = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return "-".into();
        }
        format!(
            "{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn draw(app: &App, s: &mut Screen) {
    let (w, h) = (s.w, s.h);
    if w < 40 || h < 10 {
        s.put(0, 0, "terminal too small (40x10 needed)", WARN);
        return;
    }
    s.put(1, 0, "msks", SEL);
    s.put(7, 0, "microVM sandboxes for AI agents", DIM);
    let hint = "Ctrl+s settings";
    s.put(w.saturating_sub(hint.len() as u16 + 1), 0, hint, DIM);
    let (lw, rw) = pane_widths(w);
    draw_cards(app, s, lw, h);
    draw_detail(app, s, lw, rw, h);
    draw_footer(app, s, w, h);
    match &app.mode {
        Mode::Normal => {}
        Mode::Confirm(n) => popup(
            s,
            "Remove",
            &[
                format!("Remove {n} and its disks?"),
                String::new(),
                "y/Enter yes · any other key cancels".into(),
            ],
        ),
        Mode::Prompt(p, t) => {
            let title = match p {
                Prompt::AllowHost => "Allow host in this workspace",
                Prompt::GlobalAllow => "Allow (all workspaces)",
                Prompt::GlobalDeny => "Block (all workspaces)",
            };
            popup(
                s,
                title,
                &[
                    format!("host or rule: {t}▏"),
                    String::new(),
                    "Enter ok · Esc cancel".into(),
                ],
            );
        }
        Mode::Create(c) => {
            let mark = |i: usize| if c.field == i { "▸" } else { " " };
            popup(
                s,
                "Create a sandbox",
                &[
                    format!("{} agent:     ◂ {} ▸", mark(0), AGENTS[c.agent]),
                    format!(
                        "{} directory: {}{}",
                        mark(1),
                        c.dir,
                        if c.field == 1 { "▏" } else { "" }
                    ),
                    format!(
                        "{} name:      {}{}",
                        mark(2),
                        c.name,
                        if c.field == 2 { "▏" } else { "(optional)" }
                    ),
                    String::new(),
                    "Tab next field · ←/→ agent · Enter create · Esc cancel".into(),
                ],
            );
        }
        Mode::Global => draw_global(app, s),
    }
}

fn draw_cards(app: &App, s: &mut Screen, lw: u16, h: u16) {
    if app.wss.is_empty() {
        s.put(2, TOP + 1, "No sandboxes yet.", DIM);
        s.put(2, TOP + 2, "Press c to create one.", DIM);
        return;
    }
    let per = cards_visible(h).max(1);
    for (n, (i, w)) in app
        .wss
        .iter()
        .enumerate()
        .skip(app.scroll)
        .take(per)
        .enumerate()
    {
        let y = TOP + n as u16 * CARD_H;
        let sel = i == app.sel;
        let edge = if sel && app.focus == Focus::Cards {
            SEL
        } else if sel {
            BOLD
        } else {
            DIM
        };
        s.boxed(1, y, lw - 1, CARD_H, edge);
        let inner = (lw - 5) as usize;
        let (dot, dst) = if w.running() {
            ("●", OK)
        } else {
            ("○", DIM)
        };
        s.put(3, y + 1, dot, dst);
        s.put(
            5,
            y + 1,
            &clip(&w.name, inner.saturating_sub(4)),
            if sel { SEL } else { BOLD },
        );
        let path = w
            .mounts
            .first()
            .map(|m| m.0.as_str())
            .unwrap_or("(no folder)");
        s.put(
            3,
            y + 2,
            &clip(&format!("{} · {path}", w.agent()), inner),
            DIM,
        );
        let line = match (w.running(), app.stats.get(&w.id)) {
            (true, Some(st)) => format!(
                "CPU {} · RAM {} · Disk {} · up {}",
                st.cpu_pct.map_or("-".into(), |p| format!("{p:.0}%")),
                short_bytes(st.rss_bytes),
                short_bytes(st.disk_bytes),
                human_secs(st.uptime_seconds)
            ),
            (true, None) => w.status.clone(),
            _ => w.status.clone(),
        };
        s.put(
            3,
            y + 3,
            &clip(&line, inner),
            if w.running() { Style::default() } else { DIM },
        );
        let mut x = BTN_X;
        for (b, label) in BUTTONS.iter().enumerate() {
            let shown = if b == 0 {
                format!(
                    "{:<w$}",
                    if w.running() { "stop" } else { "start" },
                    w = label.chars().count()
                )
            } else {
                label.to_string()
            };
            let hot = sel && app.btn == Some(b) && app.focus == Focus::Cards;
            let st = if hot {
                Style::fg(Color::Cyan).rev()
            } else {
                DIM
            };
            s.put(x, y + 4, &format!("[{shown}]"), st);
            x += label.chars().count() as u16 + 3;
        }
    }
    if app.wss.len() > per {
        let more = format!("{}/{}", app.sel + 1, app.wss.len());
        s.put(lw.saturating_sub(more.len() as u16 + 1), h - 2, &more, DIM);
    }
}

fn tab_label(app: &App, i: usize) -> String {
    let w = app.current();
    match i {
        0 => "Network Log".into(),
        1 => format!("Network Rules ({})", w.map_or(0, |w| w.allow.len())),
        _ => format!("Filesystem Rules ({})", w.map_or(0, |w| w.mounts.len())),
    }
}

fn draw_detail(app: &App, s: &mut Screen, lw: u16, rw: u16, h: u16) {
    let x = lw + 1;
    let w = rw.saturating_sub(2) as usize;
    let Some(ws) = app.current() else { return };
    s.put(x, TOP, &clip(&ws.name, w), BOLD);
    let mut tx = x;
    for i in 0..3 {
        let lab = tab_label(app, i);
        let st = if i == app.tab {
            if app.focus == Focus::Detail {
                Style::fg(Color::Cyan).rev()
            } else {
                Style::fg(Color::Cyan).bold()
            }
        } else {
            DIM
        };
        tx = s.put(tx, TOP + 2, &format!(" {lab} "), st) + 1;
    }
    let body_top = TOP + 4;
    let body_h = h.saturating_sub(body_top + 3) as usize;
    match app.tab {
        0 => {
            let total: usize = app.log.iter().map(|r| r.hits).sum();
            let ok: usize = app
                .log
                .iter()
                .filter(|r| r.verdict == Verdict::Allowed)
                .map(|r| r.hits)
                .sum();
            let bad: usize = app
                .log
                .iter()
                .filter(|r| r.verdict == Verdict::Blocked)
                .map(|r| r.hits)
                .sum();
            s.put(
                x,
                body_top,
                &format!("{total} total · {ok} allowed · {bad} blocked"),
                DIM,
            );
            let hw = w.saturating_sub(15 + 6 + 10 + 3);
            s.put(
                x,
                body_top + 1,
                &format!("{:<15} {:<hw$} {:>5} {}", "Date", "Host", "Hits", "Status"),
                BOLD,
            );
            list(
                app.log_sel,
                app.log.len(),
                body_h.saturating_sub(2),
                app.focus == Focus::Detail,
                s,
                x,
                body_top + 2,
                |i| {
                    let r = &app.log[i];
                    let (txt, st) = match r.verdict {
                        Verdict::Allowed => ("allowed", OK),
                        Verdict::Blocked => ("blocked", BAD),
                        Verdict::Pending => ("pending", WARN),
                    };
                    (
                        format!(
                            "{:<15} {:<hw$} {:>5} {txt}",
                            stamp(r.last),
                            clip(&r.host, hw),
                            r.hits
                        ),
                        st,
                    )
                },
            );
            if app.log.is_empty() {
                s.put(x, body_top + 2, "No requests yet.", DIM);
            }
        }
        1 => {
            s.put(x, body_top, &format!("mode: {}", ws.mode), DIM);
            list(
                app.rule_sel,
                ws.allow.len(),
                body_h.saturating_sub(1),
                app.focus == Focus::Detail,
                s,
                x,
                body_top + 1,
                |i| (clip(&ws.allow[i], w), OK),
            );
            if ws.allow.is_empty() {
                s.put(x, body_top + 1, "No allow rules.", DIM);
            }
        }
        _ => {
            list(
                app.rule_sel,
                ws.mounts.len(),
                body_h,
                app.focus == Focus::Detail,
                s,
                x,
                body_top,
                |i| {
                    let (host, guest, mode) = &ws.mounts[i];
                    (
                        clip(&format!("{host} → {guest} ({mode})"), w),
                        Style::default(),
                    )
                },
            );
            if ws.mounts.is_empty() {
                s.put(x, body_top, "No shared folders.", DIM);
            }
        }
    }
    let ok = app
        .log
        .iter()
        .filter(|r| r.verdict == Verdict::Allowed)
        .count();
    let bad = app
        .log
        .iter()
        .filter(|r| r.verdict == Verdict::Blocked)
        .count();
    s.put(
        x,
        h - 3,
        &format!("{ok} allowed · {bad} blocked entries"),
        DIM,
    );
}

#[allow(clippy::too_many_arguments)]
fn list(
    sel: usize,
    n: usize,
    rows: usize,
    focused: bool,
    s: &mut Screen,
    x: u16,
    y: u16,
    line: impl Fn(usize) -> (String, Style),
) {
    let first = if rows == 0 {
        0
    } else {
        (sel + 1).saturating_sub(rows).min(n.saturating_sub(rows))
    };
    for (k, i) in (first..n).take(rows).enumerate() {
        let (txt, st) = line(i);
        let st = if i == sel && focused { st.rev() } else { st };
        s.put(x, y + k as u16, &txt, st);
    }
}

fn draw_footer(app: &App, s: &mut Screen, w: u16, h: u16) {
    let keys = match app.mode {
        Mode::Normal if app.focus == Focus::Detail && app.tab == 0 => {
            "^c quit · ←/→ tabs · ↑/↓ select · a allow · b block · Tab cards"
        }
        Mode::Normal if app.focus == Focus::Detail && app.tab == 1 => {
            "^c quit · ←/→ tabs · ↑/↓ select · a add · d remove · Tab cards"
        }
        Mode::Normal => "^c quit · ↑/↓ navigate · Tab pane · Enter run · c create · n network",
        _ => "Esc cancel",
    };
    s.put(1, h - 1, &clip(keys, w.saturating_sub(12) as usize), DIM);
    let v = format!("v{}", app.version);
    s.put(w.saturating_sub(v.len() as u16 + 1), h - 1, &v, DIM);
    if !app.msg.is_empty() {
        s.put(1, h - 2, &clip(&app.msg, w as usize - 2), WARN);
    }
}

fn draw_global(app: &App, s: &mut Screen) {
    let mut lines = vec![
        format!("{} rule(s) apply to every workspace", app.global.len()),
        String::new(),
    ];
    for (i, r) in app.global.iter().enumerate() {
        let scope = r.workspace.as_deref().unwrap_or("all");
        let mark = if i == app.global_sel { "▸" } else { " " };
        lines.push(format!("{mark} {:<6} {} ({scope})", r.action, r.rule));
    }
    if app.global.is_empty() {
        lines.push("  (none)".into());
    }
    lines.push(String::new());
    lines.push("a allow · b block · d delete · Esc back".into());
    popup(s, "Network rules", &lines);
}

fn popup(s: &mut Screen, title: &str, lines: &[String]) {
    let inner = lines
        .iter()
        .map(|l| str_width(l))
        .max()
        .unwrap_or(0)
        .max(str_width(title) + 2);
    let w = ((inner + 4) as u16).min(s.w);
    let h = (lines.len() as u16 + 2).min(s.h);
    let x = (s.w - w) / 2;
    let y = (s.h - h) / 2;
    s.fill(x, y, w, h, Style::default());
    s.boxed(x, y, w, h, SEL);
    s.put(x + 2, y, &format!(" {title} "), SEL);
    for (i, l) in lines.iter().enumerate().take(h as usize - 2) {
        s.put(
            x + 2,
            y + 1 + i as u16,
            &clip(l, w as usize - 4),
            Style::default(),
        );
    }
}
