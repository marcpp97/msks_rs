//! `msks rsync`: the system `rsync` with `msks __rsh` as its remote shell, so
//! the transfer goes through the daemon and the guest agent (no ssh).
//! Original © Chris McDonough, MIT.

use anyhow::{Context, Result, bail};
use std::process::Command;

fn safe(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_/.:=@%+,-".contains(c))
}


/// One word for rsync's `-e`: it groups on `'` or `"` and has no escapes.
fn rsync_word(s: &str) -> Result<String> {
    if safe(s) {
        Ok(s.to_string())
    } else if !s.contains('\'') {
        Ok(format!("'{s}'"))
    } else if !s.contains('"') {
        Ok(format!("\"{s}\""))
    } else {
        bail!("msks rsync: cannot pass {s:?} through rsync -e (mixed quotes)")
    }
}


pub fn remote_spec(a: &str) -> Option<(Option<&str>, &str, &str)> {
    if a.starts_with('-') || a.starts_with('/') || a.starts_with('.') || a.starts_with("rsync://") {
        return None;
    }
    let colon = a.find(':')?;
    if a[..colon].contains('/') {
        return None;
    }
    let (userhost, path) = (&a[..colon], &a[colon + 1..]);
    match userhost.split_once('@') {
        Some((u, h)) if !h.is_empty() => Some((Some(u), h, path)),
        Some(_) => None,
        None => Some((None, userhost, path)),
    }
}

/// Workspace names/ids named by remote paths, in order, deduplicated.
pub fn remote_hosts(args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in args {
        if let Some((_, h, _)) = remote_spec(a)
            && !out.iter().any(|x| x == h)
        {
            out.push(h.to_string());
        }
    }
    out
}

/// Rewrite remote paths to the pinned alias; remote paths without a user get

/// rsync over the guest agent: its remote shell is `msks __rsh`, which runs
/// the remote command through the daemon (no ssh anywhere).
pub fn rsync_argv(exe: &str, args: &[String]) -> Result<Vec<String>> {
    let e = format!("{} __rsh", rsync_word(exe)?);
    let mut argv = vec!["rsync".to_string(), "-e".into(), e];
    argv.extend(args.iter().cloned());
    Ok(argv)
}

/// Run argv as a child and return its exit code.
pub fn exec(argv: &[String]) -> Result<i32> {
    let st = Command::new(&argv[0])
        .args(&argv[1..])
        .status()
        .with_context(|| format!("msks: {} not found on PATH", argv[0]))?;
    Ok(st.code().unwrap_or(255))
}

pub fn single_workspace(hosts: &[String]) -> Result<&str> {
    match hosts {
        [h] => Ok(h),
        [] => bail!("msks rsync: no remote path (name the workspace as alpha:/dst)"),
        _ => bail!(
            "msks rsync: one workspace per run, got {}",
            hosts.join(", ")
        ),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn remote_specs() {
        assert_eq!(remote_spec("alpha:/dst"), Some((None, "alpha", "/dst")));
        assert_eq!(
            remote_spec("root@alpha:/x"),
            Some((Some("root"), "alpha", "/x"))
        );
        assert_eq!(remote_spec("./a:b"), None);
        assert_eq!(remote_spec("/a:b"), None);
        assert_eq!(remote_spec("dir/a:b"), None);
        assert_eq!(remote_spec("-avz"), None);
        assert_eq!(remote_spec("file"), None);
        assert_eq!(
            remote_hosts(&v(&["-a", "x", "alpha:/d", "alpha:/e"])),
            ["alpha"]
        );
    }

    fn rsync_split(e: &str) -> Vec<String> {
        let (mut out, mut cur, mut q, mut any) = (vec![], String::new(), None, false);
        for c in e.chars() {
            match (q, c) {
                (Some(x), c) if c == x => q = None,
                (Some(_), c) => cur.push(c),
                (None, '\'' | '"') => {
                    q = Some(c);
                    any = true;
                }
                (None, ' ') => {
                    if any || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        any = false;
                    }
                }
                (None, c) => cur.push(c),
            }
        }
        if any || !cur.is_empty() {
            out.push(cur);
        }
        out
    }


    #[test]
    fn rsync_e_is_one_word_for_the_remote_shell() {
        for exe in ["/bin/msks", "/tmp/a b/msks"] {
            let a = rsync_argv(exe, &v(&["-a", "x", "w:/d"])).unwrap();
            assert_eq!(a[..2], ["rsync", "-e"]);
            let words = rsync_split(&a[2]);
            assert_eq!(words, [exe, "__rsh"], "{exe}");
            assert_eq!(a[3..], ["-a", "x", "w:/d"]);
        }
    }
}
