//! Measured listings and framed tables (original: `client/tabular.py`).
//! Cells are data, never markup. `render` turns an API answer into text for
//! the commands; `--json` prints the answer as JSON instead.
#![allow(dead_code)]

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
pub fn print(v: &Value, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(v)?);
    } else {
        let t = render(v, terminal_width());
        if !t.is_empty() {
            println!("{t}");
        }
    }
    Ok(())
}

/// Rich's heavy-head box: a rule around and between columns, the header
/// inside the top rule.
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

/// Same inputs and expected results as the original's `test_client_tabular.py`.
#[cfg(test)]
mod tests {
    use super::*;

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
