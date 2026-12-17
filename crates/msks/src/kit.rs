//! `msks kit`: reusable workspace recipes (sbx kits). A kit is a small YAML
//! file kept in `~/.config/msks/kits/<name>.yaml` (`MSKSC_KITS_DIR`):
//!
//! ```yaml
//! name: rust-dev
//! description: Rust toolchain and a cargo cache
//! image: alpine-dev            # default image for create
//! cpus: 4
//! mem_mib: 4096
//! packages: [rust, cargo]      # installed once as root (apk, apt-get or dnf)
//! setup: ["rustup default stable"]   # shell lines, once, as root
//! env: {RUST_BACKTRACE: "1"}   # exported in login shells (/etc/profile.d)
//! allow: [static.rust-lang.org]      # hosts added to the egress allow-list
//! presets: [packages, github]        # egress presets added as well
//! volumes: ["cargo-cache:/root/.cargo"]   # named volumes (msks volume)
//! skills: readonly             # off | readonly | readwrite
//! ttl: 8h
//! ```
//!
//! `msks create|run --kit NAME` (repeatable; later kits win for single values,
//! lists add up) applies it when the workspace is created. Nothing else
//! changes: flags on the command line beat the kit.

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::client::Client;
use crate::sbx::quote;
use crate::session::{self, Opts};

#[derive(Subcommand)]
pub enum KitCmd {
    /// Store a kit from a YAML file (or a directory with a kit.yaml).
    Add {
        source: String,
        /// Replace a kit of the same name.
        #[arg(short, long)]
        force: bool,
    },
    /// List the kits.
    #[command(alias = "list")]
    Ls {
        #[arg(short, long)]
        quiet: bool,
    },
    /// Show a kit: what it sets and which hosts it opens.
    Inspect { name: String },
    /// Remove kits.
    #[command(alias = "remove", alias = "delete")]
    Rm {
        #[arg(required = true)]
        names: Vec<String>,
    },
}

#[derive(Deserialize, Serialize, Debug, Default, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Kit {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub image: Option<String>,
    pub cpus: Option<i64>,
    pub mem_mib: Option<i64>,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub setup: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
    pub skills: Option<String>,
    pub ttl: Option<String>,
}

pub fn kits_dir() -> Result<PathBuf> {
    if let Ok(d) = std::env::var("MSKSC_KITS_DIR")
        && !d.is_empty()
    {
        return Ok(d.into());
    }
    Ok(crate::identity::config_dir().context("no config directory (HOME is not set)")?.join("kits"))
}

pub fn parse(text: &str) -> Result<Kit> {
    let k: Kit = serde_yaml_ng::from_str(text).map_err(|e| anyhow::anyhow!("{e}"))?;
    if !crate::volume::valid_name(&k.name) {
        bail!("a kit needs a name (letters, digits, . _ -): got {:?}", k.name);
    }
    for p in &k.packages {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || "+-._:=<>~@/".contains(c)) {
            bail!("package name {p:?} has characters a package manager would not take");
        }
    }
    for e in k.env.keys() {
        if e.is_empty() || e.starts_with(|c: char| c.is_ascii_digit()) || !e.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("env name {e:?} is not a shell variable name");
        }
    }
    for p in &k.presets {
        if msks_core::egress::preset_hosts(p).is_none() {
            bail!("unknown egress preset {p:?} (llm, agents, packages, github, docker, balanced)");
        }
    }
    if let Some(s) = &k.skills
        && !matches!(s.as_str(), "off" | "readonly" | "readwrite")
    {
        bail!("skills is off, readonly or readwrite, not {s:?}");
    }
    if let Some(t) = &k.ttl {
        msks_core::sched::parse_duration(t).map_err(anyhow::Error::msg)?;
    }
    Ok(k)
}

fn path_of(dir: &Path, name: &str) -> Result<PathBuf> {
    if !crate::volume::valid_name(name) {
        bail!("{name:?} is not a kit name");
    }
    Ok(dir.join(format!("{name}.yaml")))
}

pub(crate) fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".yaml").map(String::from))
        .filter(|n| crate::volume::valid_name(n))
        .collect();
    v.sort();
    v
}

pub fn load(dir: &Path, name: &str) -> Result<Kit> {
    let p = path_of(dir, name)?;
    let text = std::fs::read_to_string(&p).with_context(|| format!("no kit {name} (msks kit ls)"))?;
    parse(&text).with_context(|| p.display().to_string())
}

/// Several kits as one: single values from the last kit that sets them, lists
/// and maps added up in order.
pub fn merge(kits: &[Kit]) -> Kit {
    let mut m = Kit { name: kits.iter().map(|k| k.name.as_str()).collect::<Vec<_>>().join("+"), ..Default::default() };
    for k in kits {
        m.image = k.image.clone().or(m.image);
        m.cpus = k.cpus.or(m.cpus);
        m.mem_mib = k.mem_mib.or(m.mem_mib);
        m.skills = k.skills.clone().or(m.skills);
        m.ttl = k.ttl.clone().or(m.ttl);
        for (src, dst) in [
            (&k.packages, &mut m.packages),
            (&k.setup, &mut m.setup),
            (&k.allow, &mut m.allow),
            (&k.presets, &mut m.presets),
            (&k.volumes, &mut m.volumes),
        ] {
            for x in src {
                if !dst.contains(x) {
                    dst.push(x.clone());
                }
            }
        }
        m.env.extend(k.env.clone());
    }
    m
}

pub fn load_all(names: &[String]) -> Result<Kit> {
    let dir = kits_dir()?;
    let kits: Vec<Kit> = names.iter().map(|n| load(&dir, n)).collect::<Result<_>>()?;
    Ok(merge(&kits))
}

/// Every host the kit opens: its own and its presets'.
pub fn hosts(k: &Kit) -> Vec<String> {
    let mut v: Vec<String> = k.allow.clone();
    for p in &k.presets {
        for h in msks_core::egress::preset_hosts(p).unwrap_or_default() {
            if !v.iter().any(|x| x == h) {
                v.push(h.to_string());
            }
        }
    }
    v
}

/// The root script that installs packages, writes the environment and runs the
/// setup lines; it marks itself done (a changed kit runs again). `None` when
/// the kit has nothing to do inside the guest.
pub fn guest_script(k: &Kit) -> Option<String> {
    if k.packages.is_empty() && k.setup.is_empty() && k.env.is_empty() {
        return None;
    }
    let mut body = String::from("set -e\n");
    if !k.packages.is_empty() {
        let p = k.packages.iter().map(|x| quote(x)).collect::<Vec<_>>().join(" ");
        body += &format!(
            "if command -v apk >/dev/null 2>&1; then apk add --no-cache {p}\n\
             elif command -v apt-get >/dev/null 2>&1; then apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y {p}\n\
             elif command -v dnf >/dev/null 2>&1; then dnf install -y {p}\n\
             else echo 'msks kit: no package manager (apk, apt-get, dnf) in this image' >&2; exit 1; fi\n"
        );
    }
    if !k.env.is_empty() {
        body += "cat > /etc/profile.d/msks-kit.sh <<'MSKS_KIT_ENV'\n";
        for (n, v) in &k.env {
            body += &format!("export {n}={}\n", quote(v));
        }
        body += "MSKS_KIT_ENV\n";
    }
    for line in &k.setup {
        body += line;
        body += "\n";
    }
    let id = format!("{:x}", body.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64));
    Some(format!("m=/var/lib/msks-kit-{id}; [ -e \"$m\" ] && exit 0\n{body}touch \"$m\"\n"))
}

/// Run the kit's guest script once, as root, in a running workspace.
pub async fn apply_in_guest(c: &Client, ws: &str, k: &Kit) -> Result<()> {
    let Some(script) = guest_script(k) else { return Ok(()) };
    session::wait_agent(c, ws, Some("root")).await?;
    let o = Opts { user: Some("root".into()), tty: Some(false), command: vec![script], session: None, attach_only: false, detach: None };
    match session::run(c, ws, &o).await? {
        0 => Ok(()),
        n => bail!("kit {}: its setup failed in the guest (exit {n})", k.name),
    }
}

pub fn run_host(cmd: KitCmd, json_out: bool) -> Result<()> {
    let dir = kits_dir()?;
    match cmd {
        KitCmd::Add { source, force } => {
            let mut p = PathBuf::from(&source);
            if p.is_dir() {
                p = ["kit.yaml", "kit.yml"].iter().map(|f| p.join(f)).find(|f| f.is_file()).with_context(|| format!("no kit.yaml in {source}"))?;
            }
            let text = std::fs::read_to_string(&p).with_context(|| p.display().to_string())?;
            let k = parse(&text).with_context(|| p.display().to_string())?;
            let dest = path_of(&dir, &k.name)?;
            if dest.exists() && !force {
                bail!("kit {} already exists (-f replaces it)", k.name);
            }
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&dest, &text)?;
            let hosts = hosts(&k);
            if json_out {
                println!("{}", json!({"added": k.name, "opens": hosts}));
            } else {
                println!("Added kit {}", k.name);
                if !hosts.is_empty() {
                    println!("It opens network access to: {}", hosts.join(", "));
                }
            }
        }
        KitCmd::Ls { quiet } => {
            let ns = names(&dir);
            let kits: Vec<Kit> = ns.iter().filter_map(|n| load(&dir, n).ok()).collect();
            if json_out {
                println!("{}", serde_json::to_string_pretty(&kits)?);
            } else if quiet {
                ns.iter().for_each(|n| println!("{n}"));
            } else if kits.is_empty() {
                println!("No kits in {}", dir.display());
            } else {
                let w = ns.iter().map(String::len).max().unwrap_or(4).max(4);
                println!("{:w$}  DESCRIPTION", "NAME");
                for k in &kits {
                    println!("{:w$}  {}", k.name, k.description.as_deref().unwrap_or(""));
                }
            }
        }
        KitCmd::Inspect { name } => {
            let k = load(&dir, &name)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&json!({"kit": k, "opens": hosts(&k)}))?);
            } else {
                print!("{}", serde_yaml_ng::to_string(&k)?);
                println!("# opens network access to: {}", hosts(&k).join(", "));
            }
        }
        KitCmd::Rm { names } => {
            for n in &names {
                let p = path_of(&dir, n)?;
                if !p.is_file() {
                    bail!("no kit {n}");
                }
            }
            for n in &names {
                std::fs::remove_file(path_of(&dir, n)?)?;
                println!("Removed kit {n}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST: &str = "name: rust\nimage: alpine-dev\npackages: [rust, cargo]\nenv: {A: \"x y\"}\npresets: [github]\nallow: [static.rust-lang.org]\nvolumes: ['cargo:/root/.cargo']\nttl: 8h\nskills: readonly\n";

    #[test]
    fn parses_and_refuses() {
        let k = parse(RUST).unwrap();
        assert_eq!((k.name.as_str(), k.cpus, k.packages.len()), ("rust", None, 2));
        for bad in [
            "name: x\nbogus: 1\n",
            "image: a\n",
            "name: x\npackages: ['a; rm -rf /']\n",
            "name: x\nenv: {'1A': b}\n",
            "name: x\npresets: [nope]\n",
            "name: x\nskills: maybe\n",
            "name: x\nttl: soon\n",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn kits_merge_in_order() {
        let a = parse(RUST).unwrap();
        let b = parse("name: b\ncpus: 2\nimage: other\npackages: [cargo, git]\nenv: {A: z}\nsetup: ['echo hi']\n").unwrap();
        let m = merge(&[a, b]);
        assert_eq!((m.name.as_str(), m.image.as_deref(), m.cpus), ("rust+b", Some("other"), Some(2)));
        assert_eq!(m.packages, ["rust", "cargo", "git"]);
        assert_eq!(m.env["A"], "z");
        assert_eq!(m.ttl.as_deref(), Some("8h"));
        let h = hosts(&m);
        assert!(h.contains(&"static.rust-lang.org".to_string()) && h.contains(&"github.com".to_string()));
    }

    #[test]
    fn guest_script_is_valid_shell_and_idempotent() {
        assert!(guest_script(&parse("name: x\n").unwrap()).is_none());
        let k = parse(RUST).unwrap();
        let s = guest_script(&k).unwrap();
        assert!(s.contains("apk add --no-cache rust cargo") && s.contains("export A='x y'"), "{s}");
        let ok = |t: &str| std::process::Command::new("sh").args(["-n", "-c", t]).status().unwrap().success();
        assert!(ok(&s), "{s}");
        // Same kit, same marker; another kit, another marker.
        assert_eq!(s, guest_script(&k).unwrap());
        let mut k2 = k.clone();
        k2.setup.push("true".into());
        assert_ne!(s.lines().next(), guest_script(&k2).unwrap().lines().next());
    }

    #[test]
    fn add_ls_inspect_rm_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("k.yaml");
        std::fs::write(&f, RUST).unwrap();
        // SAFETY: only this test sets the variable in this module.
        unsafe { std::env::set_var("MSKSC_KITS_DIR", t.path().join("store")) };
        run_host(KitCmd::Add { source: f.display().to_string(), force: false }, true).unwrap();
        assert!(run_host(KitCmd::Add { source: f.display().to_string(), force: false }, true).is_err());
        run_host(KitCmd::Add { source: f.display().to_string(), force: true }, true).unwrap();
        assert_eq!(names(&t.path().join("store")), ["rust"]);
        assert_eq!(load_all(&["rust".into()]).unwrap().name, "rust");
        assert!(load_all(&["nope".into()]).is_err());
        run_host(KitCmd::Rm { names: vec!["rust".into()] }, true).unwrap();
        assert!(names(&t.path().join("store")).is_empty());
    }
}
