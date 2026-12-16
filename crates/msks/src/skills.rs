//! `msks skills` (sbx skills): one global store of agent skills (directories
//! with a `SKILL.md`) on the host, filled from git repositories (`add`), from
//! the agents' own directories (`import`) or from a local directory, and
//! delivered to a running workspace by copying over the guest agent (`load`)
//! into the skills directory of the agent the image names in
//! `/etc/msks/agent`, as the user the agent runs as (`root`;
//! `MSKSC_AGENT_USER=msks` for the other). Unlike sbx the workspace gets a
//! copy, not a read-only share, so `load` again after a change.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Map, Value, json};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use crate::client::Client;
use crate::sbx::quote;
use crate::session::{self, Opts};

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Add skills to the store from a git repository (URL or owner/repo) or a local directory.
    #[command(alias = "a")]
    Add {
        repository: String,
        /// Replace skills already in the store without asking.
        #[arg(short, long)]
        force: bool,
        /// Only these skills (repeatable or comma-separated).
        #[arg(short, long = "skill", value_delimiter = ',')]
        skill: Vec<String>,
    },
    /// Import the skills of the agents' directories on this host into the store.
    Import {
        #[arg(long)]
        dry_run: bool,
        #[arg(short, long)]
        force: bool,
        #[arg(short, long)]
        verbose: bool,
    },
    /// List the skills in the store.
    #[command(alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
    },
    /// Remove skills from the store.
    #[command(alias = "remove", alias = "delete")]
    Rm {
        #[arg(required = true)]
        skills: Vec<String>,
        #[arg(short, long)]
        force: bool,
    },
    /// Fetch the latest version of skills added from a repository (all if none named).
    #[command(alias = "upgrade")]
    Update { skills: Vec<String> },
    /// Copy skills from the store (all if none named) into a running workspace.
    Load {
        workspace: String,
        skills: Vec<String>,
        /// Install for this agent instead of the one the image names.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Remove skills (all in the store if none named) from a running workspace.
    Unload {
        workspace: String,
        skills: Vec<String>,
        #[arg(long)]
        agent: Option<String>,
    },
}

/// Skills directory per agent, relative to the agent user's home. Claude's and
/// Codex's (`~/.agents/skills`) were measured in an sbx sandbox; the others
/// are what the CLIs read as far as known, not checked against a running agent.
const DIRS: [(&str, &str); 5] = [
    ("claude", ".claude/skills"),
    ("codex", ".agents/skills"),
    ("gemini", ".gemini/skills"),
    ("opencode", ".config/opencode/skills"),
    ("copilot", ".copilot/skills"),
];

const STAGE: &str = "/tmp/.msks-skill-stage";

/// Shell prefix: sets `d` to the agent's skills directory (`$agent`, or the
/// image's `/etc/msks/agent`), or prints why not and exits 1.
pub fn dir_prefix(agent: Option<&str>) -> Result<String> {
    let mut s = match agent {
        Some(a) if DIRS.iter().any(|(n, _)| n == &a) => format!("a={}; ", quote(a)),
        Some(a) => bail!("no skills directory known for the agent {a:?} (claude, codex, gemini, opencode, copilot)"),
        None => "a=$(cat /etc/msks/agent 2>/dev/null); ".to_string(),
    };
    s.push_str("case \"$a\" in ");
    for (n, d) in DIRS {
        s.push_str(&format!("{n}) d=\"$HOME/{d}\";; "));
    }
    s.push_str("*) echo \"this image names no agent with skills (/etc/msks/agent: '$a'); use --agent\" >&2; exit 1;; esac; ");
    Ok(s)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with('.')
        && n.len() <= 64
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}


// ---- the host store ----

/// `MSKSC_SKILLS_STORE`, else `$XDG_STATE_HOME/msks/agent-skills`
/// (`~/.local/state/msks/agent-skills`).
pub fn store_dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("MSKSC_SKILLS_STORE")
        && !d.is_empty()
    {
        return Ok(d.into());
    }
    let base = match std::env::var("XDG_STATE_HOME") {
        Ok(x) if !x.is_empty() => PathBuf::from(x),
        _ => PathBuf::from(std::env::var("HOME").context("HOME is not set")?).join(".local/state"),
    };
    Ok(base.join("msks/agent-skills"))
}

fn sources_file(store: &Path) -> PathBuf {
    store.with_file_name("skills-sources.json")
}

fn load_sources(store: &Path) -> Map<String, Value> {
    std::fs::read_to_string(sources_file(store))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save_sources(store: &Path, m: &Map<String, Value>) -> Result<()> {
    let f = sources_file(store);
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(&f, serde_json::to_string_pretty(&Value::Object(m.clone()))?)?;
    Ok(())
}

/// Store entries, sorted (directories with a `SKILL.md`).
pub fn store_names(store: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("SKILL.md").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| valid_name(n))
        .collect();
    v.sort();
    v
}

/// A directory tree copy: symlinks and `.git` are left out.
fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let t = e.file_type()?;
        if e.file_name() == ".git" || t.is_symlink() {
            continue;
        }
        if t.is_dir() {
            copy_dir(&from, &to)?;
        } else if t.is_file() {
            std::fs::copy(&from, &to).with_context(|| format!("{}: cannot copy", from.display()))?;
        }
    }
    Ok(())
}

/// Replace `store/name` with a copy of `src` (stale files go).
fn put_in_store(store: &Path, name: &str, src: &Path) -> Result<()> {
    let to = store.join(name);
    if to.exists() {
        std::fs::remove_dir_all(&to)?;
    }
    copy_dir(src, &to)
}

fn confirm(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("{question} — no terminal to ask on; pass --force");
    }
    eprint!("{question} [y/N] ");
    std::io::stderr().flush().ok();
    let mut l = String::new();
    std::io::stdin().read_line(&mut l)?;
    Ok(matches!(l.trim(), "y" | "Y" | "yes"))
}

/// `owner/repo` -> GitHub; an https/ssh/git@ URL as is; anything else is refused.
pub fn repo_url(r: &str) -> Result<String> {
    let short = r.split('/').count() == 2
        && r.split('/').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
    if short && !r.starts_with('-') {
        return Ok(format!("https://github.com/{r}"));
    }
    if ["https://", "ssh://", "git@"].iter().any(|p| r.starts_with(p)) && !r.contains(char::is_whitespace) {
        return Ok(r.to_string());
    }
    bail!("{r:?}: give a git URL (https://…, ssh://…, git@…), owner/repo, or a local directory")
}

/// The skills under `root` (a directory holding a `SKILL.md` is a skill and is
/// not searched further; depth ≤ 4, no symlinks, no dot directories).
/// `root_name` names a skill found at the root itself.
pub fn discover(root: &Path, root_name: &str) -> Vec<(String, PathBuf)> {
    fn walk(d: &Path, name: &str, depth: u32, out: &mut Vec<(String, PathBuf)>) {
        if d.join("SKILL.md").is_file() {
            if valid_name(name) {
                out.push((name.to_string(), d.to_path_buf()));
            } else {
                eprintln!("warning: skipping {}: {name:?} is not a valid skill name", d.display());
            }
            return;
        }
        if depth == 0 {
            return;
        }
        let mut subs: Vec<_> = std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        subs.sort_by_key(|e| e.file_name());
        for e in subs {
            walk(&e.path(), &e.file_name().to_string_lossy(), depth - 1, out);
        }
    }
    let mut out = vec![];
    walk(root, root_name, 4, &mut out);
    out
}

/// Fetch `repository` (a directory, or a git repository cloned into a temp
/// dir) and hand its skills to `f`; the clone is removed afterwards.
fn with_checkout<T>(repository: &str, f: impl FnOnce(&[(String, PathBuf)]) -> Result<T>) -> Result<T> {
    let local = Path::new(repository);
    if local.is_dir() {
        let root = std::fs::canonicalize(local)?;
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return f(&discover(&root, &name));
    }
    let url = repo_url(repository)?;
    let tmp = std::env::temp_dir().join(format!(
        "msks-skills-clone-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0)
    ));
    let out = std::process::Command::new("git")
        .args(["clone", "--quiet", "--depth", "1", "--", &url])
        .arg(&tmp)
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("could not run git (needed to fetch a repository; a local directory works without it)")?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        bail!("git clone {url} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let base = url.trim_end_matches('/').rsplit('/').next().unwrap_or("").trim_end_matches(".git").to_string();
    let r = f(&discover(&tmp, &base));
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

pub fn add(store: &Path, repository: &str, only: &[String], force: bool) -> Result<Vec<String>> {
    let mut added = vec![];
    with_checkout(repository, |found| {
        if found.is_empty() {
            bail!("{repository}: no SKILL.md found");
        }
        if let Some(missing) = only.iter().find(|n| !found.iter().any(|(f, _)| f == *n)) {
            bail!("{repository}: no skill {missing:?} (found: {})", found.iter().map(|f| f.0.as_str()).collect::<Vec<_>>().join(", "));
        }
        let mut src = load_sources(store);
        let origin = if Path::new(repository).is_dir() {
            std::fs::canonicalize(repository)?.to_string_lossy().into_owned()
        } else {
            repository.to_string()
        };
        for (name, dir) in found.iter().filter(|(n, _)| only.is_empty() || only.contains(n)) {
            if store.join(name).exists() && !force && !confirm(&format!("Skill {name} is already in the store. Replace it?"))? {
                eprintln!("skipped {name}");
                continue;
            }
            std::fs::create_dir_all(store)?;
            put_in_store(store, name, dir)?;
            src.insert(name.clone(), json!({"repo": origin}));
            added.push(name.clone());
        }
        save_sources(store, &src)
    })?;
    Ok(added)
}

/// The agents' skills directories on this host, in the order sbx imports them.
const IMPORT_DIRS: [&str; 6] = [".agents/skills", ".claude/skills", ".config/opencode/skills", ".copilot/skills", ".cursor/skills", ".factory/skills"];

type Imported = (Vec<(String, PathBuf)>, Vec<String>);

/// Returns (imported or, with `dry_run`, would-be imported, notes).
pub fn import(store: &Path, home: &Path, dry_run: bool, force: bool) -> Result<Imported> {
    let (mut done, mut notes): (Vec<(String, PathBuf)>, Vec<String>) = (vec![], vec![]);
    let mut src = load_sources(store);
    for d in IMPORT_DIRS {
        let dir = home.join(d);
        let mut entries: Vec<_> = std::fs::read_dir(&dir).into_iter().flatten().filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = e.file_name().to_string_lossy().into_owned();
            // metadata() follows a top-level symlink to a directory.
            if name.starts_with('.') || !valid_name(&name) || !std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()) || !e.path().join("SKILL.md").is_file() {
                continue;
            }
            if done.iter().any(|(n, _)| *n == name) {
                notes.push(format!("warning: skipping skill \"{name}\" from {}: already imported from an earlier source", dir.display()));
                continue;
            }
            if store.join(&name).exists() && !force {
                notes.push(format!("warning: skipping skill \"{name}\" from {}: already in the store (--force replaces it)", dir.display()));
                continue;
            }
            if !dry_run {
                std::fs::create_dir_all(store)?;
                put_in_store(store, &name, &e.path())?;
                src.remove(&name);
            }
            done.push((name, dir.clone()));
        }
    }
    if !dry_run {
        save_sources(store, &src)?;
    }
    Ok((done, notes))
}

pub fn remove(store: &Path, names: &[String], force: bool) -> Result<Vec<String>> {
    for n in names {
        if !valid_name(n) || !store.join(n).join("SKILL.md").is_file() {
            bail!("no skill {n:?} in {}", store.display());
        }
    }
    let mut src = load_sources(store);
    let mut gone = vec![];
    for n in names {
        if !force && !confirm(&format!("Remove skill {n}?"))? {
            continue;
        }
        std::fs::remove_dir_all(store.join(n))?;
        src.remove(n);
        gone.push(n.clone());
    }
    save_sources(store, &src)?;
    Ok(gone)
}

pub fn update(store: &Path, names: &[String]) -> Result<Vec<String>> {
    let src = load_sources(store);
    let wanted: Vec<String> = if names.is_empty() { src.keys().cloned().collect() } else { names.to_vec() };
    let mut by_repo: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for n in &wanted {
        match src.get(n).and_then(|e| e["repo"].as_str()) {
            Some(r) => by_repo.entry(r.to_string()).or_default().push(n.clone()),
            None if names.is_empty() => {}
            None => bail!("skill {n:?} was not added from a repository: `msks skills add` it first"),
        }
    }
    let mut updated = vec![];
    for (repo, want) in by_repo {
        with_checkout(&repo, |found| {
            for n in &want {
                match found.iter().find(|(f, _)| f == n) {
                    Some((_, dir)) => {
                        put_in_store(store, n, dir)?;
                        updated.push(n.clone());
                    }
                    None => eprintln!("warning: {n} is no longer in {repo}"),
                }
            }
            Ok(())
        })?;
    }
    Ok(updated)
}

pub fn run_host(cmd: SkillsCmd, json_out: bool) -> Result<()> {
    let store = store_dir()?;
    match cmd {
        SkillsCmd::Add { repository, force, skill } => {
            let added = add(&store, &repository, &skill, force)?;
            if json_out {
                println!("{}", json!({"added": added, "store": store}));
            } else {
                for n in &added {
                    println!("Added skill {n}");
                }
                if added.len() != 1 {
                    println!("Added {} skills into {}", added.len(), store.display());
                }
            }
        }
        SkillsCmd::Import { dry_run, force, verbose } => {
            let home = PathBuf::from(std::env::var("HOME").context("HOME is not set")?);
            let (done, notes) = import(&store, &home, dry_run, force)?;
            for n in &notes {
                eprintln!("{n}");
            }
            if json_out {
                println!("{}", json!({"imported": done.iter().map(|d| &d.0).collect::<Vec<_>>(), "dry_run": dry_run}));
            } else {
                for (n, d) in &done {
                    let from = if verbose { format!(" from {}", d.display()) } else { String::new() };
                    println!("{} skill \"{n}\"{from}", if dry_run { "Would import" } else { "Imported" });
                }
                if done.is_empty() {
                    println!("nothing to import");
                }
            }
        }
        SkillsCmd::Ls { quiet } => {
            let names = store_names(&store);
            if json_out {
                let rows: Vec<Value> = names.iter().map(|n| json!({"skill": n, "store": store})).collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if quiet {
                names.iter().for_each(|n| println!("{n}"));
            } else if names.is_empty() {
                println!("No skills found in {}", store.display());
            } else {
                let w = names.iter().map(|n| n.len()).max().unwrap_or(5).max(5);
                println!("{:w$}  STORE", "SKILL");
                names.iter().for_each(|n| println!("{n:w$}  {}", store.display()));
            }
        }
        SkillsCmd::Rm { skills, force } => {
            for n in remove(&store, &skills, force)? {
                println!("Removed skill {n}");
            }
        }
        SkillsCmd::Update { skills } => {
            let u = update(&store, &skills)?;
            if u.is_empty() {
                println!("nothing to update (only skills added from a repository can be)");
            }
            u.iter().for_each(|n| println!("Updated skill {n}"));
        }
        SkillsCmd::Load { .. } | SkillsCmd::Unload { .. } => unreachable!("handled with a client"),
    }
    Ok(())
}

/// Guest script that moves the staged skill `name` into the agent's directory.
pub fn install_script(agent: Option<&str>, name: &str) -> Result<String> {
    let n = quote(name);
    Ok(format!(
        "{}mkdir -p \"$d\" && rm -rf \"$d/\"{n} && mv {STAGE}/{n} \"$d/\"{n} && echo \"installed $d/\"{n}",
        dir_prefix(agent)?
    ))
}

pub fn rm_script(agent: Option<&str>, name: &str) -> Result<String> {
    if !valid_name(name) {
        bail!("skill name {name:?} must be letters, digits, '.', '_' or '-'");
    }
    let n = quote(name);
    Ok(format!(
        "{}[ -d \"$d/\"{n} ] || {{ echo \"no skill {name} in $d\" >&2; exit 1; }}; rm -rf \"$d/\"{n}",
        dir_prefix(agent)?
    ))
}

fn user() -> String {
    std::env::var("MSKSC_AGENT_USER").unwrap_or_else(|_| "root".into())
}

/// The share that puts the host store on an agent's skills directory
/// (`sbx create --skills off|readonly|readwrite`). `None` for `off`.
pub fn skills_mount(mode: &str, agent: &str) -> Result<Option<Value>> {
    let m = match mode {
        "off" => return Ok(None),
        "readonly" | "ro" => "ro",
        "readwrite" | "rw" => "rw",
        o => bail!("--skills is off, readonly or readwrite, not {o:?}"),
    };
    let rel = DIRS
        .iter()
        .find(|(n, _)| *n == agent)
        .map(|(_, d)| *d)
        .with_context(|| format!("no skills directory known for the agent {agent:?}"))?;
    let home = if user() == "root" { "/root".to_string() } else { format!("/home/{}", user()) };
    let store = store_dir()?;
    std::fs::create_dir_all(&store).with_context(|| format!("cannot create {}", store.display()))?;
    Ok(Some(json!({"host": store.to_string_lossy(), "guest": format!("{home}/{rel}"), "mode": m})))
}

async fn sh(c: &Client, ws: &str, script: String) -> Result<i32> {
    let o = Opts {
        user: Some(user()),
        tty: Some(false),
        command: vec![script],
        session: None,
        attach_only: false,
        detach: None,
    };
    session::run(c, ws, &o).await
}

pub async fn run_client(c: &Client, cmd: SkillsCmd) -> Result<Value> {
    let store = store_dir()?;
    let pick = |names: &[String]| -> Result<Vec<String>> {
        let all = store_names(&store);
        if names.is_empty() {
            return Ok(all);
        }
        match names.iter().find(|n| !all.contains(n)) {
            Some(m) => bail!("no skill {m:?} in {}", store.display()),
            None => Ok(names.to_vec()),
        }
    };
    match cmd {
        SkillsCmd::Load { workspace, skills, agent } => {
            let names = pick(&skills)?;
            if names.is_empty() {
                bail!("the store is empty: `msks skills add` or `msks skills import` first");
            }
            // Build every script first: a bad --agent fails before anything is copied.
            let scripts: Vec<String> = names.iter().map(|n| install_script(agent.as_deref(), n)).collect::<Result<_>>()?;
            session::wait_agent(c, &workspace, Some(&user())).await?;
            for (name, script) in names.iter().zip(scripts) {
                let src = format!("{}/", store.join(name).display());
                crate::cp::put(c, Some(&user()), &workspace, &src, &format!("{STAGE}/{name}")).await?;
                if sh(c, &workspace, script).await? != 0 {
                    bail!("could not install {name} in {workspace}");
                }
            }
            Ok(json!({"workspace": workspace, "loaded": names}))
        }
        SkillsCmd::Unload { workspace, skills, agent } => {
            let names = pick(&skills)?;
            for n in &names {
                // A skill that is not there is fine for an unload of "all".
                let script = rm_script(agent.as_deref(), n)?;
                if sh(c, &workspace, script).await? != 0 && !skills.is_empty() {
                    bail!("could not remove {n} from {workspace}");
                }
            }
            Ok(json!({"workspace": workspace, "unloaded": names}))
        }
        _ => unreachable!("handled without a client"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("msks-skills-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn skill(dir: &Path, name: &str, desc: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\n")).unwrap();
        std::fs::write(dir.join(name).join("extra.txt"), desc).unwrap();
    }

    #[test]
    fn skills_share_shape() {
        assert!(skills_mount("off", "claude").unwrap().is_none());
        assert!(skills_mount("bogus", "claude").is_err());
        assert!(skills_mount("ro", "nope").is_err());
        let st = std::env::temp_dir().join(format!("msks-sk-{}", std::process::id()));
        // SAFETY: tests of this module do not read the variable concurrently.
        unsafe { std::env::set_var("MSKSC_SKILLS_STORE", &st) };
        let m = skills_mount("readonly", "opencode").unwrap().unwrap();
        assert_eq!(m["mode"], "ro");
        assert_eq!(m["host"], st.to_string_lossy().as_ref());
        assert!(m["guest"].as_str().unwrap().ends_with("/.config/opencode/skills"));
        assert_eq!(skills_mount("readwrite", "claude").unwrap().unwrap()["mode"], "rw");
        let _ = std::fs::remove_dir_all(&st);
    }

    #[test]
    fn repo_arguments() {
        assert_eq!(repo_url("anthropics/skills").unwrap(), "https://github.com/anthropics/skills");
        assert_eq!(repo_url("https://github.com/a/b.git").unwrap(), "https://github.com/a/b.git");
        assert!(repo_url("git@github.com:a/b.git").is_ok());
        for bad in ["--upload-pack=x", "ext::sh -c id", "file:///etc", "a/b/c", "-x/y", ""] {
            assert!(repo_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn discover_nested_and_root_skills() {
        let d = tmp("disc");
        skill(&d.join("repo/skills"), "pdf", "p");
        skill(&d.join("repo/skills"), "docx", "d");
        std::fs::create_dir_all(d.join("repo/.git/x")).unwrap();
        std::fs::write(d.join("repo/.git/x/SKILL.md"), "x").unwrap();
        let f = discover(&d.join("repo"), "repo");
        assert_eq!(f.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["docx", "pdf"]);
        let one = d.join("solo");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("SKILL.md"), "x").unwrap();
        assert_eq!(discover(&one, "solo")[0].0, "solo");
        assert!(discover(&d.join("nothing"), "n").is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn add_ls_update_rm_with_a_local_source() {
        let d = tmp("store");
        let store = d.join("state/agent-skills");
        let src = d.join("src");
        skill(&src, "pdf", "v1");
        skill(&src, "docx", "v1");
        assert_eq!(add(&store, src.to_str().unwrap(), &["pdf".into()], true).unwrap(), ["pdf"]);
        assert_eq!(store_names(&store), ["pdf"]);
        assert!(add(&store, src.to_str().unwrap(), &["nope".into()], true).unwrap_err().to_string().contains("no skill"));
        assert_eq!(add(&store, src.to_str().unwrap(), &[], true).unwrap().len(), 2);
        // Not forced and not on a terminal: the replacement is refused.
        assert!(add(&store, src.to_str().unwrap(), &["pdf".into()], false).is_err());
        // Update fetches the new version and drops files that went away.
        std::fs::write(src.join("pdf/SKILL.md"), "---\ndescription: v2\n---\n").unwrap();
        std::fs::remove_file(src.join("pdf/extra.txt")).unwrap();
        assert_eq!(update(&store, &["pdf".into()]).unwrap(), ["pdf"]);
        assert!(std::fs::read_to_string(store.join("pdf/SKILL.md")).unwrap().contains("v2"));
        assert!(!store.join("pdf/extra.txt").exists());
        assert!(update(&store, &["ghost".into()]).is_err());
        assert!(remove(&store, &["ghost".into()], true).is_err());
        assert_eq!(remove(&store, &["pdf".into()], true).unwrap(), ["pdf"]);
        assert_eq!(store_names(&store), ["docx"]);
        assert!(!load_sources(&store).contains_key("pdf"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn import_orders_sources_and_skips_dots_and_links() {
        let d = tmp("imp");
        let (home, store) = (d.join("home"), d.join("state/agent-skills"));
        skill(&home.join(".agents/skills"), "first", "from-agents");
        skill(&home.join(".claude/skills"), "first", "from-claude");
        skill(&home.join(".claude/skills"), "second", "c");
        skill(&home.join(".claude/skills"), ".hidden", "h");
        std::fs::create_dir_all(home.join("real")).unwrap();
        skill(&home.join("real"), "linked", "l");
        std::fs::create_dir_all(home.join(".copilot/skills")).unwrap();
        std::os::unix::fs::symlink(home.join("real/linked"), home.join(".copilot/skills/linked")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", home.join(".claude/skills/second/link")).unwrap();
        std::fs::write(home.join(".claude/skills/notadir"), "x").unwrap();
        let (would, notes) = import(&store, &home, true, false).unwrap();
        assert_eq!(would.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["first", "second", "linked"]);
        assert!(notes[0].contains("earlier source"), "{notes:?}");
        assert!(!store.exists(), "dry run wrote nothing");
        import(&store, &home, false, false).unwrap();
        assert_eq!(store_names(&store), ["first", "linked", "second"]);
        assert_eq!(std::fs::read_to_string(store.join("first/extra.txt")).unwrap(), "from-agents");
        assert!(!store.join("second/link").exists(), "links inside a skill are skipped");
        // Again: everything is already there, nothing replaced without --force.
        let (again, notes) = import(&store, &home, false, false).unwrap();
        assert!(again.is_empty() && notes.iter().all(|n| n.contains("already in the store")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn scripts_are_valid_sh_and_pick_the_agent_dir() {
        for a in [None, Some("claude"), Some("codex")] {
            for s in [install_script(a, "my-skill").unwrap(), rm_script(a, "my-skill").unwrap()] {
                let o = std::process::Command::new("sh").args(["-n", "-c", &s]).output().unwrap();
                assert!(o.status.success(), "{s}: {:?}", o);
            }
        }
        assert!(install_script(Some("nope"), "x").unwrap_err().to_string().contains("no skills directory"));
        assert!(rm_script(None, "../x").is_err());
        assert!(install_script(Some("claude"), "s").unwrap().contains("$HOME/.claude/skills"));
        assert!(dir_prefix(Some("opencode")).unwrap().contains(".config/opencode/skills"));
    }

    #[test]
    fn scripts_work_in_a_fake_home() {
        let d = tmp("run");
        let home = d.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let stage = d.join("stage");
        std::fs::create_dir_all(stage.join("s1")).unwrap();
        std::fs::write(stage.join("s1/SKILL.md"), "---\ndescription: does things\n---\n").unwrap();
        let run = |s: &str| {
            let s = s.replace(STAGE, stage.to_str().unwrap());
            std::process::Command::new("sh").args(["-c", &s]).env("HOME", &home).output().unwrap()
        };
        let o = run(&install_script(Some("claude"), "s1").unwrap());
        assert!(o.status.success(), "{:?}", o);
        assert!(home.join(".claude/skills/s1/SKILL.md").is_file());
        assert!(run(&rm_script(Some("claude"), "s1").unwrap()).status.success());
        assert!(!home.join(".claude/skills/s1").exists());
        assert!(!run(&rm_script(Some("claude"), "s1").unwrap()).status.success());
        let _ = std::fs::remove_dir_all(&d);
    }
}
