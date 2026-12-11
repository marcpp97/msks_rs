//! Client config file (`~/.config/msks/msks.yaml`, `/etc/msks/msks.yaml`).
//!
//! Precedence, as the original: `--daemon` > `MSKSC_*` env > the active
//! alias entry > top-level keys (user file over system file) > default.
//! The result is applied by setting the `MSKSC_*` variables that the rest
//! of the client already reads, before any thread starts.

use anyhow::{Context, Result, bail};
use serde_yaml_ng::{Mapping, Value};
use std::path::{Path, PathBuf};

const ENTRY_KEYS: &[&str] = &[
    "url",
    "socket",
    "token_file",
    "cafile",
    "expected_image",
    "cache_dir",
    "state_dir",
    "identity_file",
    "pubkey_file",
    "ssh_options",
];

fn load(path: &Path) -> Result<Option<Mapping>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let v: Value = serde_yaml_ng::from_str(&text)
        .with_context(|| format!("{}: invalid YAML", path.display()))?;
    let Value::Mapping(m) = v else {
        bail!("{}: expected a mapping at the top level", path.display());
    };
    for (k, v) in &m {
        let k = k.as_str().unwrap_or_default();
        match k {
            "daemons" => {
                let Value::Mapping(d) = v else {
                    bail!("{}: daemons must be a mapping", path.display());
                };
                for (alias, entry) in d {
                    let Value::Mapping(e) = entry else {
                        bail!("{}: daemons.{:?} must be a mapping", path.display(), alias);
                    };
                    for ek in e.keys() {
                        let ek = ek.as_str().unwrap_or_default();
                        if !ENTRY_KEYS.contains(&ek) {
                            bail!("{}: unknown key {ek:?} in daemons entry", path.display());
                        }
                    }
                }
            }
            "active_daemon" => {}
            k if ENTRY_KEYS.contains(&k) => {}
            other => bail!("{}: unknown key {other:?}", path.display()),
        }
    }
    Ok(Some(m))
}

fn user_path(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return if p == "none" { None } else { Some(p.into()) };
    }
    let dir = if let Ok(d) = std::env::var("MSKSC_CONFIG_DIR")
        && !d.is_empty()
    {
        PathBuf::from(d)
    } else if let Ok(x) = std::env::var("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        PathBuf::from(x).join("msks")
    } else {
        PathBuf::from(std::env::var("HOME").ok()?).join(".config/msks")
    };
    Some(dir.join("msks.yaml"))
}

fn expand(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(h)) => format!("{h}/{rest}"),
        _ => p.to_string(),
    }
}

fn str_of(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Sequence(items) => Some(
            items
                .iter()
                .filter_map(|i| i.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

/// Merge: later layers override earlier ones key by key.
fn layer(into: &mut Mapping, from: &Mapping) {
    // `url` and `socket` name the same thing: a layer that sets one replaces both.
    if from.contains_key("url") || from.contains_key("socket") {
        into.remove("url");
        into.remove("socket");
    }
    for k in ENTRY_KEYS {
        if let Some(v) = from.get(*k) {
            into.insert(Value::String((*k).into()), v.clone());
        }
    }
}

/// Resolve the effective settings. Pure: returns `(ENV_NAME, value)` pairs
/// for the variables that are not already set.
pub fn resolve(
    daemon: Option<&str>,
    config: Option<&str>,
    system: Option<&Path>,
    is_set: &dyn Fn(&str) -> bool,
) -> Result<Vec<(&'static str, String)>> {
    let sys = match system {
        Some(p) => load(p)?,
        None => None,
    };
    let usr = match user_path(config) {
        Some(p) => load(&p)?,
        None => None,
    };
    let mut eff = Mapping::new();
    let mut active = None;
    let mut aliases: Vec<&Mapping> = Vec::new();
    for m in [sys.as_ref(), usr.as_ref()].into_iter().flatten() {
        layer(&mut eff, m);
        if let Some(a) = m.get("active_daemon").and_then(|v| v.as_str()) {
            active = Some(a.to_string());
        }
        aliases.push(m);
    }
    let alias = daemon.map(str::to_string).or(active);
    if let Some(name) = alias {
        let mut found = false;
        for m in &aliases {
            if let Some(Value::Mapping(d)) = m.get("daemons")
                && let Some(Value::Mapping(e)) = d.get(name.as_str())
            {
                layer(&mut eff, e);
                found = true;
            }
        }
        if !found {
            bail!("unknown daemon alias {name:?}");
        }
    }
    let get = |k: &str| eff.get(k).and_then(str_of);
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let mut put = |env: &'static str, v: Option<String>| {
        if let Some(v) = v
            && (daemon.is_some() && env == "MSKSC_URL" || !is_set(env))
        {
            out.push((env, v));
        }
    };
    let url = get("url").or_else(|| get("socket").map(|s| format!("unix://{}", expand(&s))));
    // `--daemon` beats MSKSC_URL; otherwise the environment wins.
    put("MSKSC_URL", url);
    if let Some(tf) = get("token_file") {
        let t = std::fs::read_to_string(expand(&tf)).with_context(|| format!("token_file {tf}"))?;
        put("MSKSC_TOKEN", Some(t.trim().to_string()));
    }
    put("MSKSC_CAFILE", get("cafile").map(|s| expand(&s)));
    put(
        "MSKSC_IDENTITY_FILE",
        get("identity_file").map(|s| expand(&s)),
    );
    put("MSKSC_STATE_DIR", get("state_dir").map(|s| expand(&s)));
    put("MSKSC_PUBKEY_FILE", get("pubkey_file").map(|s| expand(&s)));
    put("MSKSC_CACHE_DIR", get("cache_dir").map(|s| expand(&s)));
    put("MSKSC_EXPECTED_IMAGE", get("expected_image"));
    put("MSKSC_SSH_OPTIONS", get("ssh_options"));
    Ok(out)
}

/// Apply before the runtime and any thread exists.
pub fn apply(daemon: Option<&str>, config: Option<&str>) -> Result<()> {
    let sys = std::env::var("MSKSC_SYSTEM_CONFIG")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/msks/msks.yaml".into());
    let vars = resolve(daemon, config, Some(Path::new(&sys)), &|n| {
        std::env::var(n).is_ok_and(|v| !v.is_empty())
    })?;
    for (k, v) in vars {
        // Single-threaded here: nothing else reads the environment.
        unsafe { std::env::set_var(k, v) };
    }
    Ok(())
}

/// `ssh_options` from the config, split on whitespace.
pub fn ssh_options() -> Vec<String> {
    std::env::var("MSKSC_SSH_OPTIONS")
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn alias_beats_globals_and_env_beats_alias() {
        let d = tempfile::tempdir().unwrap();
        let sys = write(
            d.path(),
            "sys.yaml",
            "cafile: /sys/ca\nurl: unix:///sys.sock\n",
        );
        let usr = write(
            d.path(),
            "usr.yaml",
            "url: unix:///usr.sock\nactive_daemon: a\ndaemons:\n  a:\n    url: https://h:1\n  b:\n    socket: /b.sock\n",
        );
        let u = usr.to_str().unwrap();
        let r = resolve(None, Some(u), Some(&sys), &|_| false).unwrap();
        assert!(r.contains(&("MSKSC_URL", "https://h:1".into())));
        assert!(r.contains(&("MSKSC_CAFILE", "/sys/ca".into())));
        let r = resolve(Some("b"), Some(u), Some(&sys), &|_| true).unwrap();
        assert_eq!(r, vec![("MSKSC_URL", "unix:///b.sock".to_string())]);
        let r = resolve(None, Some(u), Some(&sys), &|n| n == "MSKSC_URL").unwrap();
        assert!(!r.iter().any(|(k, _)| *k == "MSKSC_URL"));
    }

    #[test]
    fn unknown_keys_and_aliases_are_rejected() {
        let d = tempfile::tempdir().unwrap();
        let bad = write(d.path(), "bad.yaml", "bogus: 1\n");
        let e = resolve(None, bad.to_str(), None, &|_| false).unwrap_err();
        assert!(format!("{e:#}").contains("bogus"));
        let ok = write(d.path(), "ok.yaml", "url: unix:///x\n");
        assert!(resolve(Some("nope"), ok.to_str(), None, &|_| false).is_err());
        assert!(
            resolve(None, Some("none"), None, &|_| false)
                .unwrap()
                .is_empty()
        );
    }
}
