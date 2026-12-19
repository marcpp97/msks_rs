//! Drawing: `App` → `Screen`. Pure, so tests can read the result as text.

use super::app::*;
use super::screen::{Color, Screen, Style, clip, str_width};

pub const TOP: u16 = 2;

/// Cards are taller (a bar per metric) when the terminal has room.
pub fn card_h(rows: u16) -> u16 {
    if rows >= 32 { 8 } else { 6 }
}

pub fn pane_widths(cols: u16) -> (u16, u16) {
    let l = (cols * 2 / 5).clamp(30.min(cols), 52.min(cols));
    (l, cols - l)
}

pub fn cards_visible(rows: u16) -> usize {
    (rows.saturating_sub(TOP + 1) / card_h(rows)) as usize
}

/// The right panel: (box x, box width, inner x, inner width).
fn panel(lw: u16, rw: u16) -> (u16, u16, u16, usize) {
    let pw = rw.saturating_sub(2);
    (lw + 1, pw, lw + 3, pw.saturating_sub(4) as usize)
}

const BTN_X: u16 = 3;

fn labels(running: bool) -> [&'static str; 4] {
    [
        if running { "stop" } else { "start" },
        "exec",
        "remove",
        "info",
    ]
}

/// Which card button sits at column `x` (the card's button line).
pub fn button_at(x: u16, running: bool) -> Option<usize> {
    let mut at = BTN_X;
    for (i, b) in labels(running).iter().enumerate() {
        let w = (b.chars().count() + 2) as u16;
        if x >= at && x < at + w {
            return Some(i);
        }
        at += w + 1;
    }
    None
}

// Palette: indices of the 256-color table, mapped down on poorer terminals.
const OK: Style = Style::fg(Color::GREEN);
const BAD: Style = Style::fg(Color::RED);
const WARN: Style = Style::fg(Color::YELLOW);
const DIM: Style = Style::fg(Color::GRAY);
const FAINT: Style = Style::fg(Color::FAINT);
const BOLD: Style = Style::fg(Color::Default).bold();
const ACCENT: Style = Style::fg(Color::BLUE).bold();
const SEL: Style = Style::fg(Color::BLUE).bold();
const BAR_BG: Color = Color::Idx(238);
const KEY_BG: Color = Color::Idx(238);
const FOOT_BG: Color = Color::Idx(236);

fn level_color(frac: f64) -> Color {
    if frac < 0.6 {
        Color::GREEN
    } else if frac < 0.85 {
        Color::YELLOW
    } else {
        Color::RED
    }
}

fn state_style(status: &str) -> Style {
    match status {
        "running" | "active" => OK.bold(),
        "starting" | "stopping" | "creating" => Style::fg(Color::CYAN).bold(),
        "suspended" | "paused" => WARN.bold(),
        "error" | "failed" => BAD.bold(),
        _ => DIM,
    }
}

fn button_style(b: usize, running: bool, hot: bool) -> Style {
    let (calm, bright) = match (b, running) {
        (0, true) => (178, 220),
        (0, false) => (71, 114),
        (1, false) => (240, 244),
        (1, true) => (68, 111),
        (2, _) => (167, 210),
        _ => (244, 252),
    };
    let st = Style::fg(Color::BLACK).on(Color::Idx(if hot { bright } else { calm }));
    if hot { st.bold().ul() } else { st }
}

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

// ---- small widgets -------------------------------------------------------

const PART: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// A horizontal gauge `w` cells wide, filled to `frac` (eighth-cell steps).
fn bar(s: &mut Screen, x: u16, y: u16, w: u16, frac: f64, fill: Color) {
    let frac = if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut eighths = (frac * w as f64 * 8.0).round() as usize;
    if frac > 0.0 && eighths == 0 {
        eighths = 1;
    }
    let (full, rem) = (eighths / 8, eighths % 8);
    for i in 0..w as usize {
        let (ch, st) = if i < full {
            ('█', Style::fg(fill))
        } else if i == full && rem > 0 {
            (PART[rem], Style::fg(fill).on(BAR_BG))
        } else {
            (' ', Style::fg(fill).on(BAR_BG))
        };
        s.put(x + i as u16, y, &ch.to_string(), st);
    }
}

/// Average the samples into `cols` buckets covering the last `window` seconds.
pub fn resample(
    samples: &[Sample],
    idx: usize,
    now: f64,
    window: f64,
    cols: usize,
) -> Vec<Option<f64>> {
    let mut sum = vec![0.0; cols];
    let mut n = vec![0u32; cols];
    let start = now - window;
    for sm in samples {
        let t = sm[0];
        if t <= start || t > now + 1.0 || cols == 0 {
            continue;
        }
        let c = (((t - start) / window * cols as f64) as usize).min(cols - 1);
        sum[c] += sm[idx];
        n[c] += 1;
    }
    (0..cols)
        .map(|c| (n[c] > 0).then(|| sum[c] / n[c] as f64))
        .collect()
}

/// A column chart `h` rows tall in eighth-block steps; `vals` has one value
/// per column. Empty columns show a faint dot, zero a faint baseline.
fn chart(
    s: &mut Screen,
    x: u16,
    y: u16,
    h: u16,
    vals: &[Option<f64>],
    max: f64,
    color: &dyn Fn(f64) -> Color,
) {
    let max = if max > 0.0 { max } else { 1.0 };
    for (i, v) in vals.iter().enumerate() {
        let cx = x + i as u16;
        let Some(v) = v else {
            s.put(cx, y + h - 1, "·", FAINT);
            continue;
        };
        let frac = (v / max).clamp(0.0, 1.0);
        let mut levels = (frac * h as f64 * 8.0).round() as i32;
        if *v > 0.0 && levels == 0 {
            levels = 1;
        }
        let st = Style::fg(color(*v));
        for r in 0..h as i32 {
            let l = (levels - r * 8).clamp(0, 8) as usize;
            let row = y + h - 1 - r as u16;
            if l == 0 {
                if r == 0 {
                    s.put(cx, row, "▁", FAINT);
                }
            } else {
                s.put(cx, row, &BLOCKS[l].to_string(), st);
            }
        }
    }
}

fn rule(s: &mut Screen, x: u16, y: u16, w: u16, st: Style) {
    s.put(x, y, &"─".repeat(w as usize), st);
}

/// Border with the title set into the top edge.
fn titled_box(
    s: &mut Screen,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    edge: Style,
    title: &[(String, Style)],
) {
    s.boxed(x, y, w, h, edge);
    let mut tx = x + 2;
    s.put(tx - 1, y, " ", edge);
    for (t, st) in title {
        tx = s.put(tx, y, t, *st);
    }
    s.put(tx, y, " ", edge);
}

// ---- screen --------------------------------------------------------------

pub fn draw(app: &App, s: &mut Screen) {
    let (w, h) = (s.w, s.h);
    if w < 40 || h < 10 {
        s.put(0, 0, "terminal too small (40x10 needed)", WARN);
        return;
    }
    draw_header(app, s, w);
    let (lw, rw) = pane_widths(w);
    if app.mode == Mode::Host {
        draw_host(app, s, w, h);
    } else {
        draw_cards(app, s, lw, h);
        draw_detail(app, s, lw, rw, h);
    }
    draw_footer(app, s, w, h);
    match &app.mode {
        Mode::Normal | Mode::Host => {}
        Mode::Busy(t) => {
            const F: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            popup(
                s,
                "Working",
                &[format!("{} {t}", F[app.spin % F.len()])],
                "please wait",
                SEL,
            );
        }
        Mode::Text(t, lines) => popup(s, t, lines, "any key closes", SEL),
        Mode::Confirm(n) => popup(
            s,
            "Remove",
            &[format!("Remove {n} and its disks?")],
            "y/Enter yes · any other key cancels",
            BAD.bold(),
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
                &[format!("host or rule: {t}▏")],
                "Enter ok · Esc cancel",
                SEL,
            );
        }
        Mode::Create(c) => {
            let mark = |i: usize| if c.field == i { "▸" } else { " " };
            popup(
                s,
                "Create a sandbox",
                &[
                    format!(
                        "{} agent:     {}{}",
                        mark(0),
                        c.agent,
                        if c.field == 0 { "▏" } else { "" }
                    ),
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
                ],
                "Tab next field · Enter create · Esc cancel",
                SEL,
            );
        }
        Mode::Global => draw_global(app, s),
    }
}

fn draw_header(app: &App, s: &mut Screen, w: u16) {
    s.put(
        1,
        0,
        " msks ",
        Style::fg(Color::BLACK).on(Color::BLUE).bold(),
    );
    let hint = "Ctrl+s settings";
    let hx = w.saturating_sub(hint.len() as u16 + 1);
    s.put(hx, 0, hint, DIM);
    s.put(8, 0, "microVM sandboxes for AI agents", DIM);
    let running = app.wss.iter().filter(|w| w.running()).count();
    let mut sum = format!("● {running}/{} running", app.wss.len());
    if let Some(h) = &app.host {
        if let Some(l) = h.samples.last() {
            sum += &format!(" · CPU {:.0}%", l[1]);
        }
        if h.mem_total > 0 {
            sum += &format!(
                " · RAM {}/{}",
                short_bytes(h.mem_total.saturating_sub(h.mem_available)),
                short_bytes(h.mem_total)
            );
        }
    }
    let sw = str_width(&sum) as u16;
    if hx > 8 + 31 + sw + 3 {
        let x = hx - sw - 2;
        s.put(x, 0, &sum, if running > 0 { OK } else { DIM });
    }
    rule(s, 0, 1, w, FAINT);
}

fn draw_cards(app: &App, s: &mut Screen, lw: u16, h: u16) {
    if app.wss.is_empty() {
        s.put(2, TOP + 1, "No sandboxes yet.", DIM);
        s.put(
            2,
            TOP + 3,
            " c ",
            Style::fg(Color::BLACK).on(Color::BLUE).bold(),
        );
        s.put(6, TOP + 3, "create one", DIM);
        return;
    }
    let ch = card_h(h);
    let per = cards_visible(h).max(1);
    let full = ch >= 8;
    for (n, (i, w)) in app
        .wss
        .iter()
        .enumerate()
        .skip(app.scroll)
        .take(per)
        .enumerate()
    {
        let y = TOP + n as u16 * ch;
        if y + ch > h - 1 {
            break;
        }
        let sel = i == app.sel;
        let edge = if sel && app.focus == Focus::Cards {
            SEL
        } else if sel {
            Style::fg(Color::GRAY).bold()
        } else {
            FAINT
        };
        s.boxed(1, y, lw - 1, ch, edge);
        let inner = (lw - 5) as usize;
        let running = w.running();
        let word = w.status_word();
        let dot = if running { "●" } else { "○" };
        s.put(3, y + 1, dot, state_style(&w.status));
        let name_w = inner.saturating_sub(4 + word.len());
        s.put(
            5,
            y + 1,
            &clip(&w.name, name_w),
            if sel { SEL } else { BOLD },
        );
        s.put(
            (lw - 3).saturating_sub(word.len() as u16),
            y + 1,
            word,
            state_style(&w.status),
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
        let st = app.stats.get(&w.id).filter(|_| running);
        if full {
            let cap_ram = (w.mem_mib << 20) as f64;
            let cap_disk = ((w.root_mib + w.home_mib) << 20) as f64;
            let cpu = st.and_then(|s| s.cpu_pct);
            gauge_line(
                s,
                3,
                y + 3,
                inner,
                "CPU",
                cpu.map(|p| p / (w.cpus.max(1) as f64 * 100.0)),
                &cpu.map_or("-".into(), |p| format!("{p:.0}%")),
            );
            gauge_line(
                s,
                3,
                y + 4,
                inner,
                "RAM",
                st.map(|t| t.rss_bytes as f64 / cap_ram.max(1.0)),
                &st.map_or("-".into(), |t| short_bytes(t.rss_bytes)),
            );
            gauge_line(
                s,
                3,
                y + 5,
                inner,
                "DSK",
                st.map(|t| t.disk_bytes as f64 / cap_disk.max(1.0)),
                &st.map_or("-".into(), |t| short_bytes(t.disk_bytes)),
            );
        } else {
            let line = match st {
                Some(t) => format!(
                    "CPU {} · RAM {} · Disk {} · up {}",
                    t.cpu_pct.map_or("-".into(), |p| format!("{p:.0}%")),
                    short_bytes(t.rss_bytes),
                    short_bytes(t.disk_bytes),
                    human_secs(t.uptime_seconds)
                ),
                None => w.status.clone(),
            };
            s.put(
                3,
                y + 3,
                &clip(&line, inner),
                if running { Style::default() } else { DIM },
            );
        }
        let mut x = BTN_X;
        for (b, label) in labels(running).iter().enumerate() {
            let hot = sel && app.btn == Some(b) && app.focus == Focus::Cards;
            x = s.put(
                x,
                y + ch - 2,
                &format!(" {label} "),
                button_style(b, running, hot),
            ) + 1;
        }
    }
    if app.wss.len() > per {
        let more = format!(" {}/{} ", app.sel + 1, app.wss.len());
        s.put(
            lw.saturating_sub(more.len() as u16 + 2),
            h - 1 - 1,
            &more,
            DIM,
        );
    }
}

/// `CPU ███░░░  12%` on one line: label, bar, right-aligned value.
fn gauge_line(
    s: &mut Screen,
    x: u16,
    y: u16,
    inner: usize,
    label: &str,
    frac: Option<f64>,
    value: &str,
) {
    s.put(x, y, label, DIM);
    let vw = 6usize;
    let bw = inner.saturating_sub(4 + vw + 1);
    match frac {
        Some(f) if bw >= 4 => {
            bar(s, x + 4, y, bw as u16, f, level_color(f));
            s.put(
                x + 4 + bw as u16 + 1 + (vw - value.len().min(vw)) as u16,
                y,
                value,
                Style::fg(level_color(f)),
            );
        }
        Some(f) => {
            s.put(x + 4, y, value, Style::fg(level_color(f)));
        }
        None => {
            s.put(x + 4, y, "-", FAINT);
        }
    }
}

fn tab_label(app: &App, i: usize, compact: bool) -> String {
    let w = app.current();
    let (a, n) = (
        w.map_or(0, |w| w.allow.len()),
        w.map_or(0, |w| w.mounts.len()),
    );
    match (i, compact) {
        (T_RES, false) => "Resources".into(),
        (T_RES, true) => "Res".into(),
        (T_PROC, false) => "Processes".into(),
        (T_PROC, true) => "Procs".into(),
        (T_DISK, _) => "Disk".into(),
        (T_LOG, false) => "Net Log".into(),
        (T_LOG, true) => "Log".into(),
        (T_RULES, false) => format!("Net Rules ({a})"),
        (T_RULES, true) => format!("Rules ({a})"),
        (_, false) => format!("Folders ({n})"),
        (_, true) => format!("Dirs ({n})"),
    }
}

/// (x, width) of every tab, and whether the short labels were needed.
fn tab_spans(app: &App, x: u16, iw: usize) -> (Vec<(u16, u16)>, bool) {
    for compact in [false, true] {
        let widths: Vec<u16> = (0..TABS)
            .map(|i| str_width(&tab_label(app, i, compact)) as u16 + 2)
            .collect();
        if widths.iter().sum::<u16>() as usize + TABS - 1 <= iw || compact {
            let mut at = x;
            let spans = widths
                .iter()
                .map(|w| {
                    let r = (at, *w);
                    at += w + 1;
                    r
                })
                .collect();
            return (spans, compact);
        }
    }
    unreachable!()
}

/// Which tab sits at column `x` of the tab row.
pub fn tab_at(app: &App, x: u16, lw: u16, rw: u16) -> Option<usize> {
    let (_, _, ix, iw) = panel(lw, rw);
    let (spans, _) = tab_spans(app, ix, iw);
    spans.iter().position(|(sx, w)| x >= *sx && x < sx + w)
}

fn draw_detail(app: &App, s: &mut Screen, lw: u16, rw: u16, h: u16) {
    let (px, pw, x, iw) = panel(lw, rw);
    let Some(ws) = app.current() else { return };
    let edge = if app.focus == Focus::Detail {
        SEL
    } else {
        FAINT
    };
    let ph = h - 1 - TOP;
    titled_box(
        s,
        px,
        TOP,
        pw,
        ph,
        edge,
        &[
            (clip(&ws.name, iw.saturating_sub(14)), BOLD),
            (format!(" · {}", ws.status_word()), state_style(&ws.status)),
        ],
    );
    let (spans, compact) = tab_spans(app, x, iw);
    for (i, (sx, _)) in spans.iter().enumerate() {
        let lab = format!(" {} ", tab_label(app, i, compact));
        let st = if i == app.tab {
            if app.focus == Focus::Detail {
                Style::fg(Color::BLACK).on(Color::BLUE).bold()
            } else {
                Style::fg(Color::BLUE).bold().ul()
            }
        } else {
            DIM
        };
        s.put(*sx, TOP + 1, &lab, st);
    }
    rule(s, px + 1, TOP + 2, pw.saturating_sub(2), FAINT);
    let by = TOP + 3;
    let bh = (h - 2).saturating_sub(by);
    if bh == 0 {
        return;
    }
    let focused = app.focus == Focus::Detail;
    match app.tab {
        T_RES => draw_resources(app, s, ws, x, by, iw, bh),
        T_PROC => draw_procs(app, s, ws, x, by, iw, bh, focused),
        T_DISK => draw_disk(app, s, ws, x, by, iw, bh, focused),
        T_LOG => draw_log(app, s, x, by, iw, bh, focused),
        T_RULES => {
            let n = ws.allow.len();
            s.put(x, by, &format!("mode: {}", ws.mode), DIM);
            list(
                app.rule_sel,
                n,
                (bh as usize).saturating_sub(1),
                focused,
                s,
                x,
                by + 1,
                iw,
                |i| (clip(&ws.allow[i], iw), OK),
            );
            if n == 0 {
                s.put(x, by + 1, "No allow rules.", DIM);
            }
        }
        _ => {
            let n = ws.mounts.len();
            list(app.rule_sel, n, bh as usize, focused, s, x, by, iw, |i| {
                let (host, guest, mode) = &ws.mounts[i];
                (
                    clip(&format!("{host} → {guest} ({mode})"), iw),
                    Style::default(),
                )
            });
            if n == 0 {
                s.put(x, by, "No shared folders.", DIM);
            }
        }
    }
}

fn draw_log(app: &App, s: &mut Screen, x: u16, y: u16, iw: usize, bh: u16, focused: bool) {
    let count = |v: Verdict| -> usize {
        app.log
            .iter()
            .filter(|r| r.verdict == v)
            .map(|r| r.hits)
            .sum()
    };
    let total: usize = app.log.iter().map(|r| r.hits).sum();
    let (ok, bad) = (count(Verdict::Allowed), count(Verdict::Blocked));
    let mut cx = s.put(x, y, &format!("{total} total"), DIM);
    cx = s.put(cx, y, " · ", FAINT);
    cx = s.put(cx, y, &format!("{ok} allowed"), OK);
    cx = s.put(cx, y, " · ", FAINT);
    s.put(cx, y, &format!("{bad} blocked"), BAD);
    let hw = iw.saturating_sub(15 + 6 + 10 + 3);
    s.put(
        x,
        y + 1,
        &format!("{:<15} {:<hw$} {:>5} {}", "Date", "Host", "Hits", "Status"),
        BOLD,
    );
    list(
        app.log_sel,
        app.log.len(),
        (bh as usize).saturating_sub(2),
        focused,
        s,
        x,
        y + 2,
        iw,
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
        s.put(x, y + 2, "No requests yet.", DIM);
    }
}

fn mean_peak(v: &[Option<f64>]) -> (f64, f64) {
    let xs: Vec<f64> = v.iter().flatten().copied().collect();
    if xs.is_empty() {
        return (0.0, 0.0);
    }
    (
        xs.iter().sum::<f64>() / xs.len() as f64,
        xs.iter().cloned().fold(0.0, f64::max),
    )
}

/// The scale of a chart: a little over the peak, between a floor and the cap.
fn scale(peak: f64, floor: f64, cap: f64) -> f64 {
    (peak * 1.15).max(floor).min(cap.max(floor))
}

/// Name, values, capacity, scale floor, unit, current value, is it bytes.
type Metric<'a> = (&'a str, &'a [Option<f64>], f64, f64, f64, Option<f64>, bool);

fn draw_resources(app: &App, s: &mut Screen, ws: &Ws, x: u16, y: u16, iw: usize, bh: u16) {
    let samples = app.hist.get(&ws.id).map(|v| v.as_slice()).unwrap_or(&[]);
    let window = app.window_secs();
    let cols = iw;
    let now = if app.hist_now > 0.0 {
        app.hist_now
    } else {
        samples.last().map_or(0.0, |l| l[0])
    };
    if samples.is_empty() {
        s.put(
            x,
            y,
            "No history yet: the daemon keeps the last hour of a running workspace.",
            DIM,
        );
        if !ws.running() {
            s.put(x, y + 1, "Start the workspace to see its charts.", DIM);
        }
        return;
    }
    let cpu = resample(samples, 2, now, window, cols);
    let ram = resample(samples, 1, now, window, cols);
    let dsk = resample(samples, 3, now, window, cols);
    let cap_cpu = ws.cpus.max(1) as f64 * 100.0;
    let cap_ram = (ws.mem_mib << 20) as f64;
    let cap_dsk = ((ws.root_mib + ws.home_mib) << 20) as f64;
    let st = app.stats.get(&ws.id).filter(|_| ws.running());
    let now_cpu = st.and_then(|t| t.cpu_pct);
    let now_ram = st.map(|t| t.rss_bytes as f64);
    let now_dsk = st.map(|t| t.disk_bytes as f64);
    let info = if bh >= 18 { 2 } else { 0 };
    let body = bh.saturating_sub(1 + info);
    let per = (body / 3).max(2);
    let ch = if per >= 5 { (per - 2).min(6) } else { per - 1 };
    let mut yy = y;
    let metrics: [Metric; 3] = [
        ("CPU", &cpu, cap_cpu, 10.0, 100.0, now_cpu, false),
        ("RAM", &ram, cap_ram, (64 << 20) as f64, 1.0, now_ram, true),
        ("DISK", &dsk, cap_dsk, (16 << 20) as f64, 1.0, now_dsk, true),
    ];
    for (name, vals, cap, floor, _unit, now_v, bytes) in metrics {
        let (avg, peak) = mean_peak(vals);
        let sc = scale(peak.max(now_v.unwrap_or(0.0)), floor, cap);
        let fmt = |v: f64| {
            if bytes {
                short_bytes(v as u64)
            } else {
                format!("{v:.0}%")
            }
        };
        let frac = now_v.map_or(0.0, |v| v / cap.max(1.0));
        let mut cx = s.put(x, yy, name, ACCENT);
        cx += 1;
        match now_v {
            Some(v) => {
                cx = s.put(cx, yy, &fmt(v), Style::fg(level_color(frac)).bold());
                let of = if bytes {
                    format!(" of {} ({:.0}%)", short_bytes(cap as u64), frac * 100.0)
                } else {
                    format!(" of {cap:.0}% ({} vCPU)", ws.cpus)
                };
                cx = s.put(cx, yy, &of, DIM);
            }
            None => {
                cx = s.put(cx, yy, "-", DIM);
            }
        }
        let tail = format!(" · avg {} · peak {}", fmt(avg), fmt(peak));
        let right = format!("scale 0–{}", fmt(sc));
        let room = iw.saturating_sub((cx - x) as usize);
        if room > tail.len() + right.len() + 2 {
            s.put(cx, yy, &tail, DIM);
            s.put(x + (iw - right.len()) as u16, yy, &right, FAINT);
        } else if room > tail.len() {
            s.put(cx, yy, &tail, DIM);
        }
        chart(s, x, yy + 1, ch, vals, sc, &|v| {
            Color::from_frac(v / cap.max(1.0))
        });
        yy += 1 + ch + if per > ch + 1 { 1 } else { 0 };
    }
    let left = format!("-{}", human_secs(window));
    s.put(x, yy, &left, FAINT);
    let mid = "─".repeat(iw.saturating_sub(left.len() + 6));
    s.put(x + left.len() as u16 + 1, yy, &mid, FAINT);
    s.put(x + iw.saturating_sub(3) as u16, yy, "now", FAINT);
    if info > 0 {
        let l1 = format!(
            "{} vCPU · {} RAM · disk {}+{} · up {}",
            ws.cpus,
            short_bytes(ws.mem_mib << 20),
            short_bytes(ws.root_mib << 20),
            short_bytes(ws.home_mib << 20),
            st.map_or("-".into(), |t| human_secs(t.uptime_seconds)),
        );
        s.put(x, yy + 2, &clip(&l1, iw), DIM);
        let l2 = format!(
            "network {} · {} rule(s) · {} shared folder(s)",
            if ws.mode.is_empty() { "-" } else { &ws.mode },
            ws.allow.len(),
            ws.mounts.len()
        );
        s.put(x, yy + 3, &clip(&l2, iw), DIM);
    }
}

impl Color {
    /// Green, yellow or red by how full something is.
    pub fn from_frac(f: f64) -> Color {
        level_color(f)
    }
}

fn fetch_note(s: &mut Screen, x: u16, y: u16, ws: &Ws, loading: bool, err: Option<&str>) {
    if !ws.running() {
        s.put(
            x,
            y,
            "The workspace is stopped: start it to read its guest.",
            DIM,
        );
    } else if let Some(e) = err {
        s.put(
            x,
            y,
            &clip(&format!("Could not read the guest: {e}"), 200),
            BAD,
        );
    } else if loading {
        s.put(x, y, "Reading the guest…", DIM);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_procs(
    app: &App,
    s: &mut Screen,
    ws: &Ws,
    x: u16,
    y: u16,
    iw: usize,
    bh: u16,
    focused: bool,
) {
    let (id, f) = &app.procs;
    let mine = *id == ws.id;
    let procs = match (mine, f) {
        (true, Fetch::Ready(p)) => Some(p),
        _ => None,
    };
    let Some(p) = procs else {
        let (loading, err) = match (mine, f) {
            (true, Fetch::Failed(e)) => (false, Some(e.as_str())),
            (true, Fetch::Loading) | (false, _) => (true, None),
            _ => (true, None),
        };
        fetch_note(s, x, y, ws, loading, err);
        return;
    };
    let mut v: Vec<&Proc> = p.iter().collect();
    if app.by_mem {
        v.sort_by_key(|p| std::cmp::Reverse(p.rss_bytes));
    }
    let tot_cpu: f64 = v.iter().map(|p| p.cpu_pct).sum();
    let tot_ram: u64 = v.iter().map(|p| p.rss_bytes).sum();
    let mut cx = s.put(x, y, &format!("{} processes", v.len()), DIM);
    cx = s.put(cx, y, &format!(" · CPU {tot_cpu:.0}%"), DIM);
    cx = s.put(cx, y, &format!(" · RSS {}", short_bytes(tot_ram)), DIM);
    s.put(
        cx,
        y,
        &format!(" · sorted by {}", if app.by_mem { "memory" } else { "CPU" }),
        FAINT,
    );
    let cw = iw.saturating_sub(7 + 7 + 9 + 10 + 4);
    s.put(x, y + 1, &format!("{:>6} ", "PID"), BOLD);
    s.put(
        x + 7,
        y + 1,
        &format!("{:>6} ", "CPU%"),
        if app.by_mem { BOLD } else { ACCENT.ul() },
    );
    s.put(
        x + 14,
        y + 1,
        &format!("{:>8} ", "MEM"),
        if app.by_mem { ACCENT.ul() } else { BOLD },
    );
    s.put(x + 23, y + 1, "COMMAND", BOLD);
    let ram_cap = (ws.mem_mib << 20).max(1) as f64;
    list(
        app.line_sel,
        v.len(),
        (bh as usize).saturating_sub(2),
        focused,
        s,
        x,
        y + 2,
        iw,
        |i| {
            let p = v[i];
            (
                format!(
                    "{:>6} {:>5.1}% {:>8} {}",
                    p.pid,
                    p.cpu_pct,
                    short_bytes(p.rss_bytes),
                    clip(&p.name, cw + 10)
                ),
                if p.cpu_pct >= 50.0 {
                    BAD
                } else if p.cpu_pct >= 10.0 {
                    WARN
                } else if p.rss_bytes as f64 / ram_cap > 0.2 {
                    Style::fg(Color::MAGENTA)
                } else {
                    Style::default()
                },
            )
        },
    );
    if v.is_empty() {
        s.put(x, y + 2, "No processes.", DIM);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_disk(
    app: &App,
    s: &mut Screen,
    ws: &Ws,
    x: u16,
    y: u16,
    iw: usize,
    bh: u16,
    focused: bool,
) {
    let (id, f) = &app.disk;
    let mine = *id == ws.id;
    let Some(d) = (match (mine, f) {
        (true, Fetch::Ready(d)) => Some(d),
        _ => None,
    }) else {
        let (loading, err) = match (mine, f) {
            (true, Fetch::Failed(e)) => (false, Some(e.as_str())),
            _ => (true, None),
        };
        // the host side is still worth showing from the stats
        draw_disk_host_fallback(app, s, ws, x, y, iw);
        fetch_note(s, x, y + 5, ws, loading, err);
        return;
    };
    let mut yy = y;
    s.put(x, yy, "On your disk", BOLD);
    s.put(x + 13, yy, "(what this workspace takes in the host)", FAINT);
    yy += 1;
    let lab_w = 12usize;
    let bw = iw.saturating_sub(lab_w + 1 + 22).clamp(6, 40) as u16;
    for (label, used, max, shared) in &d.host {
        if *used == 0 && *label == "snapshot" {
            continue;
        }
        s.put(
            x,
            yy,
            &format!("{:<w$}", clip(label, lab_w), w = lab_w),
            DIM,
        );
        let frac = if *max > 0 {
            *used as f64 / *max as f64
        } else {
            0.0
        };
        let col = if *shared {
            Color::GRAY
        } else {
            level_color(frac)
        };
        bar(
            s,
            x + lab_w as u16 + 1,
            yy,
            bw,
            if *max > 0 { frac } else { 0.0 },
            col,
        );
        let txt = if *max > 0 {
            format!(
                "{} / {}{}",
                short_bytes(*used),
                short_bytes(*max),
                if *shared { " shared" } else { "" }
            )
        } else {
            short_bytes(*used)
        };
        s.put(
            x + lab_w as u16 + 2 + bw,
            yy,
            &clip(&txt, iw.saturating_sub(lab_w + 2 + bw as usize)),
            Style::fg(col),
        );
        yy += 1;
    }
    yy += 1;
    if let Some(e) = &d.guest_error {
        s.put(x, yy, &clip(&format!("Guest not readable: {e}"), iw), WARN);
        return;
    }
    s.put(x, yy, "Inside the guest", BOLD);
    yy += 1;
    for (mount, total, used) in &d.fs {
        s.put(
            x,
            yy,
            &format!("{:<w$}", clip(mount, lab_w), w = lab_w),
            DIM,
        );
        let frac = *used as f64 / (*total).max(1) as f64;
        bar(s, x + lab_w as u16 + 1, yy, bw, frac, level_color(frac));
        let txt = format!(
            "{} / {} ({:.0}%)",
            short_bytes(*used),
            short_bytes(*total),
            frac * 100.0
        );
        s.put(
            x + lab_w as u16 + 2 + bw,
            yy,
            &clip(&txt, iw.saturating_sub(lab_w + 2 + bw as usize)),
            Style::fg(level_color(frac)),
        );
        yy += 1;
    }
    yy += 1;
    if yy + 2 >= y + bh {
        return;
    }
    s.put(x, yy, "Largest directories", BOLD);
    s.put(x + 20, yy, "(r rescan)", FAINT);
    yy += 1;
    let rows = (y + bh).saturating_sub(yy) as usize;
    let top = d.dirs.first().map_or(1, |d| d.1.max(1)) as f64;
    let pw = iw.saturating_sub(10 + 1 + 12).max(8);
    list(
        app.line_sel,
        d.dirs.len(),
        rows,
        focused,
        s,
        x,
        yy,
        iw,
        |i| {
            let (p, b) = &d.dirs[i];
            let n = ((*b as f64 / top) * 10.0).round() as usize;
            (
                format!(
                    "{:>8} {}{} {}",
                    short_bytes(*b),
                    "▮".repeat(n),
                    " ".repeat(10 - n.min(10)),
                    clip(p, pw)
                ),
                Style::default(),
            )
        },
    );
    if d.dirs.is_empty() {
        s.put(x, yy, "No data (du missing in the guest?).", DIM);
    }
}

fn draw_disk_host_fallback(app: &App, s: &mut Screen, ws: &Ws, x: u16, y: u16, iw: usize) {
    s.put(x, y, "On your disk", BOLD);
    let cap = ((ws.root_mib + ws.home_mib) << 20).max(1) as f64;
    let used = app.stats.get(&ws.id).map_or(0, |t| t.disk_bytes);
    let bw = iw.saturating_sub(13 + 22).clamp(6, 40) as u16;
    s.put(x, y + 1, "root + home  ", DIM);
    let f = used as f64 / cap;
    bar(s, x + 13, y + 1, bw, f, level_color(f));
    s.put(
        x + 14 + bw,
        y + 1,
        &format!("{} / {}", short_bytes(used), short_bytes(cap as u64)),
        Style::fg(level_color(f)),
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
    width: usize,
    line: impl Fn(usize) -> (String, Style),
) {
    let first = if rows == 0 {
        0
    } else {
        (sel + 1).saturating_sub(rows).min(n.saturating_sub(rows))
    };
    for (k, i) in (first..n).take(rows).enumerate() {
        let (txt, st) = line(i);
        if i == sel && focused {
            let pad = width.saturating_sub(str_width(&txt));
            s.put(
                x,
                y + k as u16,
                &format!("{txt}{}", " ".repeat(pad)),
                st.rev(),
            );
        } else {
            s.put(x, y + k as u16, &txt, st);
        }
    }
}

// ---- footer --------------------------------------------------------------

fn footer_keys(app: &App) -> Vec<(&'static str, &'static str)> {
    match app.mode {
        Mode::Host => vec![
            ("↑↓", "select"),
            ("Tab", "sort"),
            ("c m d", "cpu/ram/disk"),
            ("Enter", "open"),
            ("Esc", "back"),
        ],
        Mode::Normal if app.focus == Focus::Detail => {
            let mut v = vec![("←→", "tab"), ("↑↓", "select")];
            match app.tab {
                T_RES => v.push(("w", "window")),
                T_PROC => v.extend([("s", "sort"), ("r", "refresh")]),
                T_DISK => v.push(("r", "rescan")),
                T_LOG => v.extend([("a", "allow"), ("b", "block")]),
                T_RULES => v.extend([("a", "add"), ("d", "remove")]),
                _ => {}
            }
            v.extend([("Tab", "cards"), ("o", "overview"), ("q", "quit")]);
            v
        }
        Mode::Normal => {
            let mut v = vec![
            ("↑↓", "navigate"),
            ("←→", "button"),
            ("Enter", "run"),
            ("s e r", "start exec remove"),
            ("Tab", "pane"),
            ("c", "create"),
            ("o", "overview"),
            ("n", "network"),
            ("q", "quit"),
            ];
            if !app.operator {
                v.retain(|k| k.0 != "n");
            }
            v
        }
        _ => vec![("Esc", "cancel")],
    }
}

fn draw_footer(app: &App, s: &mut Screen, w: u16, h: u16) {
    let y = h - 1;
    let bar_st = Style::fg(Color::GRAY).on(FOOT_BG);
    s.fill(0, y, w, 1, bar_st);
    let v = format!("v{} ", app.version);
    let vx = w.saturating_sub(v.len() as u16);
    s.put(vx, y, &v, bar_st);
    if !app.msg.is_empty() {
        s.put(
            1,
            y,
            &format!(" {} ", clip(&app.msg, w as usize - 4)),
            Style::fg(Color::BLACK).on(Color::YELLOW).bold(),
        );
        return;
    }
    let mut x = 1u16;
    for (k, d) in footer_keys(app) {
        let need = (str_width(k) + 2 + 1 + str_width(d) + 2) as u16;
        if x + need > vx {
            break;
        }
        x = s.put(
            x,
            y,
            &format!(" {k} "),
            Style::fg(Color::WHITE).on(KEY_BG).bold(),
        );
        x = s.put(x, y, &format!(" {d}"), bar_st) + 2;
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
    popup(
        s,
        "Network rules",
        &lines,
        "a allow · b block · d delete · Esc back",
        SEL,
    );
}

fn popup(s: &mut Screen, title: &str, lines: &[String], hint: &str, edge: Style) {
    let inner = lines
        .iter()
        .map(|l| str_width(l))
        .chain([str_width(hint), str_width(title) + 2])
        .max()
        .unwrap_or(0);
    let w = ((inner + 4) as u16).min(s.w);
    let h = (lines.len() as u16 + 4).min(s.h);
    let x = (s.w - w) / 2;
    let y = (s.h - h) / 2;
    s.fill(x, y, w, h, Style::default().on(Color::Idx(235)));
    s.boxed(x, y, w, h, edge.on(Color::Idx(235)));
    s.put(x + 2, y, &format!(" {title} "), edge.on(Color::Idx(235)));
    for (i, l) in lines.iter().enumerate().take(h as usize - 4) {
        s.put(
            x + 2,
            y + 1 + i as u16,
            &clip(l, w as usize - 4),
            Style::default().on(Color::Idx(235)),
        );
    }
    s.put(
        x + 2,
        y + h - 2,
        &clip(hint, w as usize - 4),
        DIM.on(Color::Idx(235)),
    );
}

// ---- host overview -------------------------------------------------------

fn draw_host(app: &App, s: &mut Screen, w: u16, h: u16) {
    let x = 2u16;
    let iw = w.saturating_sub(4) as usize;
    let vms: u64 = app.stats.values().map(|t| t.rss_bytes).sum();
    let vms_cpu: f64 = app.stats.values().filter_map(|t| t.cpu_pct).sum();
    let vms_disk: u64 = app.stats.values().map(|t| t.disk_bytes).sum();
    let mut y = TOP;
    s.put(x, y, "Host", ACCENT);
    let Some(host) = &app.host else {
        s.put(x + 6, y, "no data from the daemon yet", DIM);
        return;
    };
    s.put(
        x + 6,
        y,
        &format!(
            "{} cores · load {:.2} · {} running",
            host.cpus,
            host.load1,
            app.wss.iter().filter(|w| w.running()).count()
        ),
        DIM,
    );
    y += 2;
    let cpu_now = host.samples.last().map_or(0.0, |l| l[1]);
    let ram_used = host.mem_total.saturating_sub(host.mem_available);
    let disk_used = host.disk_total.saturating_sub(host.disk_free);
    let bw = iw.saturating_sub(8 + 44).clamp(8, 50) as u16;
    let rows = [
        (
            "CPU",
            cpu_now / 100.0,
            format!("{cpu_now:.0}% busy · sandboxes {vms_cpu:.0}% of one core"),
        ),
        (
            "RAM",
            ram_used as f64 / host.mem_total.max(1) as f64,
            format!(
                "{} of {} used · sandboxes {}",
                short_bytes(ram_used),
                short_bytes(host.mem_total),
                short_bytes(vms)
            ),
        ),
        (
            "Disk",
            disk_used as f64 / host.disk_total.max(1) as f64,
            format!(
                "{} free of {} · sandboxes {}",
                short_bytes(host.disk_free),
                short_bytes(host.disk_total),
                short_bytes(vms_disk)
            ),
        ),
    ];
    for (name, f, txt) in rows {
        s.put(x, y, name, BOLD);
        bar(s, x + 6, y, bw, f, level_color(f));
        s.put(
            x + 7 + bw,
            y,
            &clip(&txt, iw.saturating_sub(7 + bw as usize)),
            DIM,
        );
        y += 1;
    }
    y += 1;
    // host charts when there is room for them and the table
    let n = app.wss.len() as u16;
    if h >= 28 + 2 && h > y + 2 * 5 + n + 6 {
        let window = app.window_secs();
        let now = if app.hist_now > 0.0 {
            app.hist_now
        } else {
            host.samples.last().map_or(0.0, |l| l[0])
        };
        let half = (iw / 2).saturating_sub(1);
        for (k, (name, idx, cap, bytes)) in [
            ("CPU", 1usize, 100.0, false),
            ("RAM", 2, host.mem_total as f64, true),
        ]
        .into_iter()
        .enumerate()
        {
            let cx = x + (k * (half + 2)) as u16;
            let vals = resample(&host.samples, idx, now, window, half);
            let (_, peak) = mean_peak(&vals);
            s.put(cx, y, &format!("{name} · last {}", human_secs(window)), DIM);
            let sc = scale(peak, if bytes { (256u64 << 20) as f64 } else { 10.0 }, cap);
            s.put(
                cx + half as u16 - 12,
                y,
                &format!(
                    "0–{}",
                    if bytes {
                        short_bytes(sc as u64)
                    } else {
                        format!("{sc:.0}%")
                    }
                ),
                FAINT,
            );
            chart(s, cx, y + 1, 3, &vals, sc, &|v| {
                level_color(v / cap.max(1.0))
            });
        }
        y += 5;
    }
    // ranking
    let by = |r: Rank| if app.rank == r { ACCENT.ul() } else { BOLD };
    let name_w = (iw / 4).clamp(12, 26);
    let col = iw.saturating_sub(name_w + 10) / 3;
    let bars = col >= 18;
    let bwid = if bars { (col - 10) as u16 } else { 0 };
    s.put(x, y, "Sandboxes, biggest first", DIM);
    y += 1;
    s.put(x, y, &format!("{:<w$}", "NAME", w = name_w), BOLD);
    s.put(x + name_w as u16 + 9, y, "CPU", by(Rank::Cpu));
    s.put(x + (name_w + 9 + col) as u16, y, "RAM", by(Rank::Ram));
    s.put(x + (name_w + 9 + 2 * col) as u16, y, "DISK", by(Rank::Disk));
    s.put(x + name_w as u16 + 1, y, "STATE", BOLD);
    y += 1;
    let order = app.ranking();
    let avail = (h - 1).saturating_sub(y + 1) as usize;
    let first = if avail == 0 {
        0
    } else {
        (app.rank_sel + 1)
            .saturating_sub(avail)
            .min(order.len().saturating_sub(avail))
    };
    for (k, id) in order.iter().enumerate().skip(first).take(avail) {
        let Some(wsr) = app.wss.iter().find(|w| w.id == *id) else {
            continue;
        };
        let yy = y + (k - first) as u16;
        let st = app.stats.get(id).filter(|_| wsr.running());
        let hot = k == app.rank_sel;
        if hot {
            s.fill(
                x - 1,
                yy,
                iw as u16 + 2,
                1,
                Style::default().on(Color::Idx(237)),
            );
        }
        let bgc = if hot { Color::Idx(237) } else { Color::Default };
        s.put(
            x,
            yy,
            &clip(&wsr.name, name_w - 1),
            if hot { SEL.on(bgc) } else { BOLD },
        );
        s.put(
            x + name_w as u16 + 1,
            yy,
            wsr.status_word(),
            state_style(&wsr.status).on(bgc),
        );
        let cells = [
            (
                st.and_then(|t| t.cpu_pct)
                    .map(|p| p / (wsr.cpus.max(1) as f64 * 100.0)),
                st.and_then(|t| t.cpu_pct)
                    .map_or("-".into(), |p| format!("{p:.0}%")),
            ),
            (
                st.map(|t| t.rss_bytes as f64 / ((wsr.mem_mib << 20).max(1)) as f64),
                st.map_or("-".into(), |t| short_bytes(t.rss_bytes)),
            ),
            (
                st.map(|t| {
                    t.disk_bytes as f64 / (((wsr.root_mib + wsr.home_mib) << 20).max(1)) as f64
                }),
                st.map_or("-".into(), |t| short_bytes(t.disk_bytes)),
            ),
        ];
        for (c, (f, txt)) in cells.iter().enumerate() {
            let cx = x + (name_w + 9 + c * col) as u16;
            let fc = f.unwrap_or(0.0);
            if bars {
                bar(s, cx, yy, bwid, fc, level_color(fc));
                s.put(cx + bwid + 1, yy, txt, Style::fg(level_color(fc)).on(bgc));
            } else {
                s.put(cx, yy, txt, Style::fg(level_color(fc)).on(bgc));
            }
        }
    }
    if order.is_empty() {
        s.put(x, y, "No sandboxes.", DIM);
    }
}
