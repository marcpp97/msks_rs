//! Measured listings and framed tables (original: `client/tabular.py`).
//! Cells are data, never markup. `render` turns an API answer into text for
//! the commands; `--json` prints the answer as JSON instead.

use serde_json::Value;

fn greedy_wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = vec![];
    let mut cur = String::new();
    for w in text.split_whitespace() {
        if cur.is_empty() {
            cur = w.to_string();
        } else if cur.chars().count() + 1 + w.chars().count() <= width {
            cur.push(' ');
            cur.push_str(w);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur = w.to_string();
        }
    }
    lines.push(cur);
    lines
}

/// Column widths, with the widest column shrunk to fit `avail` when asked.
fn measure(all: &[Vec<String>], ncols: usize, overhead: usize, width: Option<usize>) -> Vec<usize> {
    let mut w: Vec<usize> = (0..ncols)
        .map(|c| all.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    if let Some(total) = width {
        let used: usize = w.iter().sum::<usize>() + overhead;
        if used > total {
            let (wi, _) = w.iter().enumerate().max_by_key(|(_, v)| **v).unwrap();
            let others = used - w[wi];
            w[wi] = total.saturating_sub(others).max(1);
        }
    }
    w
}

/// Wrap one row into physical lines of cells.
fn row_lines(row: &[String], w: &[usize]) -> Vec<Vec<String>> {
    let cells: Vec<Vec<String>> = row.iter().zip(w).map(|(c, w)| greedy_wrap(c, *w)).collect();
    let n = cells.iter().map(Vec::len).max().unwrap_or(1);
    (0..n)
        .map(|i| {
            cells
                .iter()
                .map(|c| c.get(i).cloned().unwrap_or_default())
                .collect()
        })
        .collect()
}

fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(s.chars().count())))
}

/// Plain columns two spaces apart; no rows prints nothing (no header either).
pub fn listing_text(
    headers: Option<&[&str]>,
    rows: &[Vec<String>],
    width: Option<usize>,
) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut all: Vec<Vec<String>> = vec![];
    if let Some(h) = headers {
        all.push(h.iter().map(|s| s.to_string()).collect());
    }
    all.extend(rows.iter().cloned());
    let ncols = all[0].len();
    let w = measure(&all, ncols, 2 * (ncols - 1), width);
    let mut out = vec![];
    for r in &all {
        for cells in row_lines(r, &w) {
            let line: Vec<String> = cells.iter().zip(&w).map(|(c, w)| pad(c, *w)).collect();
            out.push(line.join("  ").trim_end().to_string());
        }
    }
    out.join("\n")
}

/// One cell of a table: strings as they are, scalars plainly, lists of
/// scalars comma-joined, anything nested as compact JSON, null as `-`.
fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Bool(_) | Value::Number(_) => v.to_string(),
        Value::Array(a) if a.is_empty() => "-".into(),
        Value::Array(a) if a.iter().all(|x| !x.is_array() && !x.is_object()) => {
            a.iter().map(cell).collect::<Vec<_>>().join(", ")
        }
        _ => v.to_string(),
    }
}

/// Keys in display order: `name`, `id`, `status` first (the way the commands
/// have always led), the rest as the JSON map has them (alphabetical).
fn ordered<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut k: Vec<&str> = vec![];
    for x in keys {
        if !k.contains(&x) {
            k.push(x);
        }
    }
    let rank = |x: &str| {
        ["name", "id", "status"]
            .iter()
            .position(|p| *p == x)
            .unwrap_or(3)
    };
    k.sort_by_key(|x| rank(x)); // stable: the rest keep their order
    k
}

/// The text form of an API answer: a list of objects is a table (columns are
/// the keys in order of first appearance, upper-cased), an object is
/// `key  value` lines, a list of scalars is one per line, a lone scalar is
/// itself. An empty list prints nothing, like `ls` always has.
pub fn render(v: &Value, width: Option<usize>) -> String {
    match v {
        Value::Array(rows) if rows.iter().all(Value::is_object) => {
            let keys = ordered(
                rows.iter()
                    .flat_map(|r| r.as_object().unwrap().keys().map(String::as_str)),
            );
            let headers: Vec<String> = keys.iter().map(|k| k.to_uppercase()).collect();
            let hs: Vec<&str> = headers.iter().map(String::as_str).collect();
            let cells: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    keys.iter()
                        .map(|k| r.get(*k).map(cell).unwrap_or_else(|| "-".into()))
                        .collect()
                })
                .collect();
            listing_text(Some(&hs), &cells, width)
        }
        Value::Array(items) => items.iter().map(cell).collect::<Vec<_>>().join("\n"),
        Value::Object(m) => {
            let rows: Vec<Vec<String>> = ordered(m.keys().map(String::as_str))
                .into_iter()
                .map(|k| vec![k.to_string(), cell(&m[k])])
                .collect();
            listing_text(None, &rows, width)
        }
        other => cell(other),
    }
}

/// The terminal width when stdout is one (`COLUMNS`, else none: no wrapping).
pub fn terminal_width() -> Option<usize> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return None;
    }
    std::env::var("COLUMNS")
        .ok()?
        .parse()
        .ok()
        .filter(|w| *w > 20)
}

/// Print an answer the way the user asked for: JSON with `--json`, else a table.
/// `--format yaml` was given.
pub static YAML: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// The value as pretty JSON, or as YAML with `--format yaml`.
pub fn dump(v: &Value) -> anyhow::Result<String> {
    if YAML.get().copied().unwrap_or(false) {
        Ok(serde_yaml_ng::to_string(v)?.trim_end().to_string())
    } else {
        Ok(serde_json::to_string_pretty(v)?)
    }
}

pub fn print(v: &Value, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", dump(v)?);
    } else {
        let t = if color_on() {
            pretty_generic(v, terminal_width())
        } else {
            render(v, terminal_width())
        };
        if !t.is_empty() {
            println!("{t}");
        }
    }
    Ok(())
}

/// Rich's heavy-head box: a rule around and between columns, the header
/// inside the top rule.
#[cfg(test)]
pub fn framed_text(headers: &[&str], rows: &[Vec<String>], width: Option<usize>) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut all: Vec<Vec<String>> = vec![headers.iter().map(|s| s.to_string()).collect()];
    all.extend(rows.iter().cloned());
    let ncols = headers.len();
    let w = measure(&all, ncols, 3 * ncols + 1, width);
    let rule = |l: &str, m: &str, r: &str, f: &str| {
        let segs: Vec<String> = w.iter().map(|w| f.repeat(w + 2)).collect();
        format!("{l}{}{r}", segs.join(m))
    };
    let line = |cells: &[String], bar: &str| {
        let segs: Vec<String> = cells
            .iter()
            .zip(&w)
            .map(|(c, w)| format!(" {} ", pad(c, *w)))
            .collect();
        format!("{bar}{}{bar}", segs.join(bar))
    };
    let mut out = vec![rule("┏", "┳", "┓", "━")];
    for cells in row_lines(&all[0], &w) {
        out.push(line(&cells, "┃"));
    }
    out.push(rule("┡", "╇", "┩", "━"));
    for r in &all[1..] {
        for cells in row_lines(r, &w) {
            out.push(line(&cells, "│"));
        }
    }
    out.push(rule("└", "┴", "┘", "─"));
    out.join("\n")
}

// ---- Terminal-only presentation -------------------------------------------
// Everything below runs only when stdout is a terminal and NO_COLOR is unset;
// pipes, scripts and `--json` keep the plain output above, byte for byte.

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";

pub fn color_on() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
}

fn status_color(status: &str) -> &'static str {
    match status {
        "running" | "ok" | "ready" => "\x1b[32m",
        "starting" | "stopping" | "suspending" | "resuming" | "suspended" | "pending" => "\x1b[33m",
        "failed" | "error" | "dead" => "\x1b[31m",
        _ => "\x1b[90m", // stopped, created, unknown
    }
}

/// `●` in the status colour, then the status.
fn status_cell(status: &str) -> String {
    format!("{}●{RESET} {status}", status_color(status))
}

fn mem_text(mib: u64) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{} GiB", mib / 1024)
    } else {
        format!("{mib} MiB")
    }
}

fn s_of(w: &Value, k: &str) -> Option<String> {
    w.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn display_name(w: &Value) -> String {
    s_of(w, "name")
        .or_else(|| s_of(w, "id"))
        .unwrap_or_else(|| "-".into())
}

/// The `ls` view: one line per workspace, only what you scan for.
pub fn pretty_ls(rows: &[Value]) -> String {
    let heads = ["NAME", "STATUS", "CPUS", "MEMORY", "ID"];
    let body: Vec<[String; 5]> = rows
        .iter()
        .map(|w| {
            [
                display_name(w),
                s_of(w, "status").unwrap_or_else(|| "-".into()),
                w["cpus"]
                    .as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or("-".into()),
                w["mem_mib"].as_u64().map(mem_text).unwrap_or("-".into()),
                s_of(w, "id").unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    let mut wd: [usize; 5] = heads.map(|h| h.len());
    for r in &body {
        for (i, c) in r.iter().enumerate() {
            wd[i] = wd[i].max(c.chars().count());
        }
    }
    let mut out = vec![format!(
        "  {DIM}{}{RESET}",
        heads
            .iter()
            .zip(wd)
            .map(|(h, w)| pad(h, w))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
    )];
    for r in &body {
        let c = status_color(&r[1]);
        out.push(format!(
            "{c}●{RESET} {BOLD}{}{RESET}  {c}{}{RESET}  {}  {}  {DIM}{}{RESET}",
            pad(&r[0], wd[0]),
            pad(&r[1], wd[1]),
            pad(&r[2], wd[2]),
            pad(&r[3], wd[3]),
            r[4]
        ));
    }
    out.join("\n")
}

/// A compact table with a coloured dot in front of each row. `dots[i]` is the
/// colour code of row i (or `None` for a blank); the first column is bold, the
/// last dim.
fn dotted(heads: &[&str], rows: &[Vec<String>], dots: &[Option<&str>]) -> String {
    let mut wd: Vec<usize> = heads.iter().map(|h| h.len()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            wd[i] = wd[i].max(c.chars().count());
        }
    }
    let last = heads.len() - 1;
    let mut out = vec![format!(
        "  {DIM}{}{RESET}",
        heads
            .iter()
            .enumerate()
            .map(|(i, h)| pad(h, wd[i]))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
    )];
    for (r, d) in rows.iter().zip(dots) {
        let dot = d
            .map(|c| format!("{c}●{RESET}"))
            .unwrap_or_else(|| " ".into());
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| match i {
                0 => format!("{BOLD}{}{RESET}", pad(c, wd[i])),
                i if i == last => format!("{DIM}{c}{RESET}"),
                _ => pad(c, wd[i]),
            })
            .collect();
        out.push(format!("{dot} {}", cells.join("  ")));
    }
    out.join("\n")
}

/// `image ls`: reference, short hash, architecture; a green dot marks the default.
pub fn pretty_images(rows: &[Value]) -> String {
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|i| {
            vec![
                format!(
                    "{}:{}",
                    s_of(i, "name").unwrap_or_default(),
                    s_of(i, "version").unwrap_or_default()
                ),
                s_of(i, "arch").unwrap_or_else(|| "-".into()),
                s_of(i, "hash")
                    .unwrap_or_default()
                    .chars()
                    .take(12)
                    .collect(),
            ]
        })
        .collect();
    let dots: Vec<Option<&str>> = rows
        .iter()
        .map(|i| {
            i["default"]
                .as_bool()
                .unwrap_or(false)
                .then_some("\x1b[32m")
        })
        .collect();
    let mut t = dotted(&["IMAGE", "ARCH", "HASH"], &body, &dots);
    if dots.iter().any(Option::is_some) {
        t.push_str(&format!(
            "\n{DIM}  ● default: what `msks create` uses without --image{RESET}"
        ));
    }
    t
}

/// `proxy ls`: state dot, id, workspace, direction, `listen → target`, label.
pub fn pretty_proxies(rows: &[Value]) -> String {
    let host = |r: &Value, k: &str, port: &str| {
        format!(
            "{}:{}",
            s_of(r, k).unwrap_or_else(|| "localhost".into()),
            r[port].as_i64().unwrap_or(0)
        )
    };
    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            vec![
                r["id"].to_string(),
                s_of(r, "workspace_id").unwrap_or_else(|| "-".into()),
                s_of(r, "direction").unwrap_or_default(),
                format!(
                    "{} → {}",
                    host(r, "listen_host", "listen_port"),
                    host(r, "target_host", "target_port")
                ),
                s_of(r, "label").unwrap_or_default(),
            ]
        })
        .collect();
    let dots: Vec<Option<&str>> = rows
        .iter()
        .map(|r| Some(status_color(r["status"].as_str().unwrap_or(""))))
        .collect();
    let mut t = dotted(
        &["ID", "WORKSPACE", "DIRECTION", "LISTEN → TARGET", "LABEL"],
        &body,
        &dots,
    );
    for r in rows {
        if let (Some(st), Some(why)) = (s_of(r, "status"), s_of(r, "reason"))
            && st == "failed"
        {
            t.push_str(&format!("\n  \x1b[31m!{RESET} proxy {}: {why}", r["id"]));
        }
    }
    t
}

/// The `info` view: the essentials in two columns, a hint for the rest.
pub fn pretty_info(w: &Value) -> String {
    let status = s_of(w, "status").unwrap_or_else(|| "-".into());
    let name = display_name(w);
    let mut rows: Vec<(&str, String)> = vec![];
    if let Some(id) = s_of(w, "id") {
        rows.push(("id", id));
    }
    if let (Some(c), Some(m)) = (w["cpus"].as_u64(), w["mem_mib"].as_u64()) {
        rows.push(("resources", format!("{c} CPUs · {}", mem_text(m))));
    }
    if let (Some(r), Some(h)) = (w["root_mib"].as_u64(), w["home_mib"].as_u64()) {
        rows.push((
            "disks",
            format!("root {} · home {}", mem_text(r), mem_text(h)),
        ));
    }
    if let Some(h) = s_of(w, "image_hash") {
        rows.push(("image", h.chars().take(12).collect()));
    }
    if let Some(m) = s_of(w, "egress_mode") {
        let on = w["egress"].as_bool().unwrap_or(false);
        rows.push((
            "network",
            format!("{m}{}", if on { "" } else { " (egress off)" }),
        ));
    }
    if let Some(n) = w["mounts"].as_array().filter(|a| !a.is_empty()) {
        rows.push(("mounts", n.len().to_string()));
    }
    if let Some(c) = s_of(w, "created_at") {
        rows.push(("created", c));
    }
    let kw = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut out = vec![format!(
        "{}●{RESET} {BOLD}{name}{RESET}  {}{status}{RESET}",
        status_color(&status),
        status_color(&status)
    )];
    for (k, v) in rows {
        out.push(format!("  {DIM}{}{RESET}  {v}", pad(k, kw)));
    }
    for line in w["warnings"].as_array().into_iter().flatten() {
        out.push(format!(
            "  \x1b[33m!{RESET} {}",
            line.as_str().unwrap_or("")
        ));
    }
    out.push(format!(
        "{DIM}  everything else: msks --json info {name}{RESET}"
    ));
    out.join("\n")
}

/// Generic answers on a terminal: a `status` field gets its coloured dot.
fn pretty_generic(v: &Value, width: Option<usize>) -> String {
    fn mark(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| match (k.as_str(), x) {
                        ("status", Value::String(s)) => {
                            (k.clone(), Value::String(format!("● {s}")))
                        }
                        _ => (k.clone(), x.clone()),
                    })
                    .collect(),
            ),
            Value::Array(a) if a.iter().all(Value::is_object) => {
                Value::Array(a.iter().map(mark).collect())
            }
            other => other.clone(),
        }
    }
    let mut t = render(&mark(v), width);
    for s in [
        "running",
        "ok",
        "ready",
        "starting",
        "stopping",
        "suspending",
        "resuming",
        "suspended",
        "pending",
        "failed",
        "error",
        "dead",
        "stopped",
        "created",
    ] {
        t = t.replace(&format!("● {s}"), &status_cell(s));
    }
    t
}

/// Same inputs and expected results as the original's `test_client_tabular.py`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_views_show_a_coloured_dot_and_the_essentials() {
        let w = serde_json::json!({"id": "701f0da725", "name": "w1", "status": "running",
            "cpus": 4, "mem_mib": 4096, "root_mib": 8192, "home_mib": 2048});
        let ls = pretty_ls(&[w.clone()]);
        assert!(ls.contains("\x1b[32m●"), "{ls}");
        assert!(ls.contains("4 GiB") && ls.contains("701f0da725"));
        let info = pretty_info(&w);
        assert!(info.contains("4 CPUs · 4 GiB") && info.contains("--json info w1"));
        let g = pretty_generic(&serde_json::json!({"id": "x", "status": "stopped"}), None);
        assert!(g.contains("\x1b[90m●"), "{g}");
        let im = pretty_images(
            &[serde_json::json!({"name": "alpine-base", "version": "3.22",
            "arch": "x86_64", "hash": "0123456789abcdef", "default": true})],
        );
        assert!(
            im.contains("alpine-base:3.22")
                && im.contains("0123456789ab")
                && im.contains("\x1b[32m●")
        );
        let px = pretty_proxies(&[
            serde_json::json!({"id": 3, "workspace_id": "w1", "direction": "forward",
            "listen_port": 2201, "target_port": 22, "status": "failed", "reason": "port busy"}),
        ]);
        assert!(
            px.contains("localhost:2201 → localhost:22") && px.contains("port busy"),
            "{px}"
        );
    }

    fn rows(r: &[&[&str]]) -> Vec<Vec<String>> {
        r.iter()
            .map(|r| r.iter().map(|s| s.to_string()).collect())
            .collect()
    }

    #[test]
    fn listing_fits_columns_to_the_values() {
        let t = listing_text(
            Some(&["ref", "hash"]),
            &rows(&[
                &["debian:13", "98ccf2e1f2db"],
                &["nixos:26.05pre-git-w7r3iyyw", "7ed54d56c63e"],
            ]),
            None,
        );
        let l: Vec<&str> = t.lines().collect();
        assert_eq!(l[0].find("hash"), l[1].find("98ccf2e1f2db"));
        assert_eq!(l[1].find("98ccf2e1f2db"), l[2].find("7ed54d56c63e"));
        assert!(l[1].starts_with("debian:13") && l[2].starts_with("nixos:26.05pre-git-w7r3iyyw"));
    }

    #[test]
    fn listing_without_rows_prints_nothing_and_without_headers_is_rows_alone() {
        assert_eq!(listing_text(Some(&["ref"]), &[], None), "");
        let t = listing_text(
            None,
            &rows(&[&["ref", "debian:13"], &["hash", "aaaaaaaa"]]),
            None,
        );
        assert_eq!(
            t.lines().collect::<Vec<_>>(),
            ["ref   debian:13", "hash  aaaaaaaa"]
        );
    }

    #[test]
    fn markup_is_verbatim() {
        let t = listing_text(
            Some(&["id", "destination"]),
            &rows(&[&["a1", "x[/]y:443"], &["b2", "x[bold]y.z (all ports)"]]),
            None,
        );
        assert!(t.contains("x[/]y:443") && t.contains("x[bold]y.z (all ports)"));
    }

    #[test]
    fn framed_looks_like_richs_table() {
        let t = framed_text(
            &["ref", "cost"],
            &rows(&[&["debian:13", "3G"], &["nixos:26.05", "x[/]1G"]]),
            None,
        );
        assert_eq!(
            t.lines().collect::<Vec<_>>(),
            [
                "┏━━━━━━━━━━━━━┳━━━━━━━━┓",
                "┃ ref         ┃ cost   ┃",
                "┡━━━━━━━━━━━━━╇━━━━━━━━┩",
                "│ debian:13   │ 3G     │",
                "│ nixos:26.05 │ x[/]1G │",
                "└─────────────┴────────┘",
            ]
        );
        assert_eq!(framed_text(&["ref"], &[], None), "");
    }

    #[test]
    fn framed_folds_at_a_bounded_width() {
        let t = framed_text(
            &["cmd", "help"],
            &rows(&[&["run", "one two three four five six seven eight"]]),
            Some(26),
        );
        assert_eq!(
            t.lines().collect::<Vec<_>>(),
            [
                "┏━━━━━┳━━━━━━━━━━━━━━━━━━┓",
                "┃ cmd ┃ help             ┃",
                "┡━━━━━╇━━━━━━━━━━━━━━━━━━┩",
                "│ run │ one two three    │",
                "│     │ four five six    │",
                "│     │ seven eight      │",
                "└─────┴──────────────────┘",
            ]
        );
    }

    #[test]
    fn listing_folds_at_a_bounded_width() {
        let t = listing_text(
            Some(&["cmd", "help"]),
            &rows(&[&["run", "one two three four five six seven eight"]]),
            Some(18),
        );
        let l: Vec<&str> = t.lines().collect();
        assert_eq!(l[0], "cmd  help");
        assert_eq!(l[1], "run  one two three");
        assert!(l[2..].iter().all(|x| x.starts_with("     ")));
        assert_eq!(l[2].trim(), "four five six");
    }

    #[test]
    fn render_tables_objects_and_lists() {
        let v = serde_json::json!([
            {"id": "a1", "name": "web", "status": "running", "dests": ["x.com", "y.com"], "ttl": null},
            {"id": "b2", "name": "db", "status": "stopped", "dests": [], "ttl": 5}
        ]);
        let t = render(&v, None);
        let lines: Vec<&str> = t.lines().collect();
        fn words(l: &str) -> Vec<&str> {
            l.split("  ")
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .collect()
        }
        assert_eq!(words(lines[0]), ["NAME", "ID", "STATUS", "DESTS", "TTL"]);
        assert_eq!(
            words(lines[1]),
            ["web", "a1", "running", "x.com, y.com", "-"]
        );
        assert_eq!(words(lines[2]), ["db", "b2", "stopped", "-", "5"]);
        assert_eq!(render(&serde_json::json!([]), None), "");
        let o = render(&serde_json::json!({"status": "stopped", "id": "a1"}), None);
        assert_eq!(o, "id      a1\nstatus  stopped");
        let o2 = render(&serde_json::json!({"zzz": 1, "name": "n", "aaa": 2}), None);
        assert_eq!(o2.lines().next().unwrap(), "name  n");
        assert_eq!(render(&serde_json::json!(["a", "b"]), None), "a\nb");
        assert_eq!(render(&serde_json::json!("x"), None), "x");
    }
}

/// Bytes as `812 B`, `1.5 KB`, `20 MB`, `1.6 GB`, `2.0 TB` (1024 steps).
pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 || v >= 100.0 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// `msks df`: one section per kind (images, workspaces), a total for each,
/// the host disk, and a grand total of what msks itself holds.
pub fn pretty_df(v: &Value) -> String {
    let n = |x: &Value, k: &str| x[k].as_u64().unwrap_or(0);
    let section = |title: &str, items: Vec<(String, u64)>| -> (String, u64) {
        let total: u64 = items.iter().map(|i| i.1).sum();
        let w = items.iter().map(|i| i.0.chars().count()).max().unwrap_or(0);
        let mut out = format!(
            "{BOLD}{title}{RESET}  {DIM}{} · {}{RESET}",
            items.len(),
            human_bytes(total)
        );
        for (name, b) in &items {
            out.push_str(&format!("\n  {}  {:>9}", pad(name, w), human_bytes(*b)));
        }
        if items.is_empty() {
            out.push_str(&format!("\n  {DIM}none{RESET}"));
        }
        (out, total)
    };
    let images = v["images"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|i| {
                    (
                        format!(
                            "{}:{}",
                            i["name"].as_str().unwrap_or("?"),
                            i["version"].as_str().unwrap_or("?")
                        ),
                        n(i, "bytes"),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let works = v["workspaces"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|w| {
                    (
                        w["name"]
                            .as_str()
                            .or(w["id"].as_str())
                            .unwrap_or("?")
                            .to_string(),
                        n(w, "home_bytes") + n(w, "root_bytes"),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let (a, ta) = section("Images", images);
    let (b, tb) = section("Workspaces", works);
    let st = &v["state"];
    let pressure = st["pressure"].as_str().unwrap_or("?");
    let mut out = format!("{a}\n\n{b}\n\n{BOLD}Host disk{RESET}  {DIM}{pressure}{RESET}\n");
    out.push_str(&format!(
        "  used {} of {} · {} free",
        human_bytes(n(st, "used")),
        human_bytes(n(st, "total")),
        human_bytes(n(st, "free"))
    ));
    out.push_str(&format!(
        "\n\n{BOLD}Total msks{RESET}  {}",
        human_bytes(ta + tb)
    ));
    if !color_on() {
        out = plain_ansi(&out);
    }
    out
}

fn plain_ansi(s: &str) -> String {
    let mut o = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for d in it.by_ref() {
                if d == 'm' {
                    break;
                }
            }
        } else {
            o.push(c);
        }
    }
    o
}

#[cfg(test)]
mod df_tests {
    use super::*;
    #[test]
    fn units_scale() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(20 * 1024 * 1024), "20.0 MB");
        assert_eq!(human_bytes(1_677_492_224), "1.6 GB");
    }
    #[test]
    fn df_has_sections_and_total() {
        let v = serde_json::json!({"images":[{"name":"a","version":"1","bytes":1048576}],
          "state":{"pressure":"ok","used":2048,"total":4096,"free":2048},
          "workspaces":[{"name":"w","home_bytes":1048576,"root_bytes":1048576}]});
        let t = plain_ansi(&pretty_df(&v));
        assert!(t.contains("Images  1 · 1.0 MB") && t.contains("Workspaces  1 · 2.0 MB"));
        assert!(t.contains("Total msks  3.0 MB"));
    }
}
