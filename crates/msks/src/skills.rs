//! `msks skills`: agent skills (a directory with a `SKILL.md`) installed in a
//! running workspace, in the skills directory of the agent the image names in
//! `/etc/msks/agent`. The files go over the guest agent (vsock), staged in
//! `/tmp` and moved into place by a small script, as the user the agent runs
//! as (`root`; `MSKSC_AGENT_USER=msks` for the unprivileged one).

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::client::Client;
use crate::sbx::quote;
use crate::session::{self, Opts};

#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Install skills: a directory with a SKILL.md, or a directory of them.
    Add {
        workspace: String,
        #[arg(required = true)]
        paths: Vec<String>,
        /// Install for this agent instead of the one the image names.
        #[arg(long)]
        agent: Option<String>,
    },
    /// List the skills installed in a workspace.
    Ls {
        workspace: String,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Remove an installed skill.
    Rm {
        workspace: String,
        name: String,
        #[arg(long)]
        agent: Option<String>,
    },
}

/// Skills directory per agent, relative to the agent user's home. Claude's
/// and Codex's are documented; the others are what the CLIs read as far as
/// known and were not checked against a running agent.
const DIRS: [(&str, &str); 5] = [
    ("claude", ".claude/skills"),
    ("codex", ".codex/skills"),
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

/// The skills under `p`: `p` itself if it holds a `SKILL.md`, else each of its
/// subdirectories that does. Name = directory name.
pub fn find(p: &Path) -> Result<Vec<(String, PathBuf)>> {
    let p = std::fs::canonicalize(p).with_context(|| format!("{}: cannot read", p.display()))?;
    if !p.is_dir() {
        bail!("{}: not a directory", p.display());
    }
    let name_of = |d: &Path| d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out = vec![];
    if p.join("SKILL.md").is_file() {
        out.push((name_of(&p), p.clone()));
    } else {
        let mut subs: Vec<PathBuf> = std::fs::read_dir(&p)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        subs.sort();
        out.extend(subs.into_iter().filter(|d| d.join("SKILL.md").is_file()).map(|d| (name_of(&d), d)));
    }
    if out.is_empty() {
        bail!("{}: no SKILL.md here or in its subdirectories", p.display());
    }
    for (n, _) in &out {
        if !valid_name(n) {
            bail!("skill directory name {n:?} must be letters, digits, '.', '_' or '-'");
        }
    }
    Ok(out)
}

/// Guest script that moves the staged skill `name` into the agent's directory.
pub fn install_script(agent: Option<&str>, name: &str) -> Result<String> {
    let n = quote(name);
    Ok(format!(
        "{}mkdir -p \"$d\" && rm -rf \"$d/\"{n} && mv {STAGE}/{n} \"$d/\"{n} && echo \"installed $d/\"{n}",
        dir_prefix(agent)?
    ))
}

pub fn ls_script(agent: Option<&str>) -> Result<String> {
    Ok(format!(
        "{}for f in \"$d\"/*/SKILL.md; do [ -r \"$f\" ] || continue; n=$(basename \"$(dirname \"$f\")\"); \
         t=$(sed -n 's/^description:[[:space:]]*//p' \"$f\" | head -n1); printf '%s\\t%s\\n' \"$n\" \"$t\"; done; true",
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

pub async fn run(c: &Client, cmd: SkillsCmd) -> Result<Value> {
    match cmd {
        SkillsCmd::Add { workspace, paths, agent } => {
            let agent = agent.as_deref();
            let mut skills = vec![];
            for p in &paths {
                skills.extend(find(Path::new(p))?);
            }
            // Build every script first: a bad --agent fails before anything is copied.
            let scripts: Vec<String> = skills.iter().map(|(n, _)| install_script(agent, n)).collect::<Result<_>>()?;
            session::wait_agent(c, &workspace, Some(&user())).await?;
            let mut names = vec![];
            for ((name, dir), script) in skills.iter().zip(scripts) {
                let src = format!("{}/", dir.display());
                crate::cp::put(c, Some(&user()), &workspace, &src, &format!("{STAGE}/{name}")).await?;
                if sh(c, &workspace, script).await? != 0 {
                    bail!("could not install {name} in {workspace}");
                }
                names.push(name.clone());
            }
            Ok(json!({"workspace": workspace, "installed": names}))
        }
        SkillsCmd::Ls { workspace, agent } => {
            if sh(c, &workspace, ls_script(agent.as_deref())?).await? != 0 {
                bail!("could not list the skills in {workspace}");
            }
            Ok(Value::Null)
        }
        SkillsCmd::Rm { workspace, name, agent } => {
            if sh(c, &workspace, rm_script(agent.as_deref(), &name)?).await? != 0 {
                bail!("could not remove {name} from {workspace}");
            }
            Ok(json!({"workspace": workspace, "removed": name}))
        }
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

    #[test]
    fn finds_one_or_many_and_rejects_empty() {
        let d = tmp("find");
        let one = d.join("one");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("SKILL.md"), "---\nname: one\n---\n").unwrap();
        assert_eq!(find(&one).unwrap().len(), 1);
        for n in ["b", "a"] {
            std::fs::create_dir_all(d.join("many").join(n)).unwrap();
            std::fs::write(d.join("many").join(n).join("SKILL.md"), "x").unwrap();
        }
        std::fs::create_dir_all(d.join("many").join("c")).unwrap(); // no SKILL.md
        let m = find(&d.join("many")).unwrap();
        assert_eq!(m.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(find(&d.join("many").join("c")).unwrap_err().to_string().contains("no SKILL.md"));
        assert!(find(&d.join("missing")).is_err());
        let bad = d.join("bad name");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("SKILL.md"), "x").unwrap();
        assert!(find(&bad).unwrap_err().to_string().contains("must be letters"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn scripts_are_valid_sh_and_pick_the_agent_dir() {
        for a in [None, Some("claude"), Some("codex")] {
            for s in [install_script(a, "my-skill").unwrap(), ls_script(a).unwrap(), rm_script(a, "my-skill").unwrap()] {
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
        std::fs::create_dir_all(home.join("stage-src")).unwrap();
        // The staged copy lives where the script expects it.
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
        let o = run(&ls_script(Some("claude")).unwrap());
        assert_eq!(String::from_utf8_lossy(&o.stdout), "s1\tdoes things\n");
        assert!(run(&rm_script(Some("claude"), "s1").unwrap()).status.success());
        assert!(!home.join(".claude/skills/s1").exists());
        assert!(!run(&rm_script(Some("claude"), "s1").unwrap()).status.success());
        let _ = std::fs::remove_dir_all(&d);
    }
}
