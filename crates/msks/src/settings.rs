//! `msks settings` (sbx settings): a few client preferences in
//! `~/.config/msks/settings.json`. Each key maps to the `MSKSC_*` variable
//! the client already reads; a variable set in the environment wins.

use anyhow::{Result, bail};
use clap::Subcommand;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

/// `(key, variable, what it does)`.
pub const KEYS: &[(&str, &str, &str)] = &[
    ("agent.image", "MSKSC_AGENT_IMAGE", "image `run` creates workspaces from (default alpine-dev)"),
    ("agent.ask", "MSKSC_AGENT_ASK", "1: agents ask for permissions instead of running automatic"),
    ("agent.user", "MSKSC_AGENT_USER", "guest user the agents run as (default msks)"),
    ("data.dir", "MSKSC_STATE_DIR", "your volumes, skills and sessions, absolute (default: your folder in the daemon's data dir, else ~/.local/state/msks); old data stays"),
];

#[derive(Subcommand)]
pub enum SettingsCmd {
    /// Print one setting.
    Get { key: String },
    /// List every setting with its value.
    Ls,
    /// Set a value.
    Set { key: String, value: String },
    /// Remove a value (back to the default).
    Unset { key: String },
}

fn path() -> Option<PathBuf> {
    Some(crate::identity::config_dir()?.join("settings.json"))
}

fn load() -> Map<String, Value> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(m: &Map<String, Value>) -> Result<()> {
    let p = path().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&p, serde_json::to_string_pretty(m)? + "\n")?;
    Ok(())
}

fn known(key: &str) -> Result<&'static (&'static str, &'static str, &'static str)> {
    KEYS.iter().find(|k| k.0 == key).ok_or_else(|| {
        let all: Vec<&str> = KEYS.iter().map(|k| k.0).collect();
        anyhow::anyhow!("unknown setting {key:?}; known: {}", all.join(", "))
    })
}

/// Export the stored values as `MSKSC_*` unless the environment has them.
/// Call before any thread starts.
pub fn apply() {
    for (k, v) in load() {
        if let (Some(&(_, var, _)), Some(v)) = (KEYS.iter().find(|x| x.0 == k), v.as_str())
            && std::env::var(var).is_err()
        {
            unsafe { std::env::set_var(var, v) };
        }
    }
}

pub fn run(c: SettingsCmd, json_out: bool) -> Result<()> {
    let mut m = load();
    match c {
        SettingsCmd::Get { key } => {
            known(&key)?;
            match m.get(&key).and_then(Value::as_str) {
                Some(v) => println!("{v}"),
                None => bail!("{key} is not set"),
            }
        }
        SettingsCmd::Ls => {
            if json_out {
                let rows: Vec<Value> = KEYS
                    .iter()
                    .map(|(k, _, d)| json!({"key": k, "value": m.get(*k), "description": d}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                let val = |k: &str| match m.get(k).and_then(Value::as_str) {
                    Some(v) => v.to_string(),
                    None if k == "data.dir" => format!("{} (default)", crate::sshsessions::state_dir().display()),
                    None => "-".to_string(),
                };
                let kw = KEYS.iter().map(|x| x.0.len()).max().unwrap_or(0);
                let vw = KEYS.iter().map(|x| val(x.0).len()).max().unwrap_or(0);
                for (k, _, d) in KEYS {
                    println!("{k:<kw$}  {:<vw$}  {d}", val(k));
                }
            }
        }
        SettingsCmd::Set { key, value } => {
            known(&key)?;
            if key == "data.dir" && !value.starts_with('/') {
                bail!("{key} wants an absolute path (got {value:?})");
            }
            m.insert(key, Value::String(value));
            save(&m)?;
        }
        SettingsCmd::Unset { key } => {
            known(&key)?;
            m.remove(&key);
            save(&m)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn unknown_keys_are_refused_with_the_list() {
        let e = super::known("nope").unwrap_err().to_string();
        assert!(e.contains("agent.image"), "{e}");
        assert!(super::known("agent.user").is_ok());
    }
}
