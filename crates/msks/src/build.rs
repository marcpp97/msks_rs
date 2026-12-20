//! `msks template build`: an image from a `Msksfile`.
//!
//! ```text
//! FROM alpine-base:3.22
//! RUN apk add --no-cache git ripgrep
//! COPY ./dotfiles/ /home/msks/
//! ENV EDITOR=nano
//! AGENT claude
//! ```
//!
//! No Docker: the build boots a throwaway workspace from the `FROM` image,
//! runs each step in it as root through the guest agent, stops it and saves
//! its root disk with the same call as `template save`. No layer cache: every
//! build starts from the `FROM` image.

use anyhow::{Context, Result, bail};
use hyper::Method;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::client::Client;
use crate::{call, cp, sbx, session};

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Run(String),
    Copy { src: String, dst: String },
    Env(String, String),
    /// `AGENT name [key=value …]`: the definition, empty when the base image has it.
    Agent(String, Vec<(String, String)>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub from: String,
    pub steps: Vec<Step>,
}

/// Parse a Msksfile: one instruction per line, `#` comments, a trailing `\`
/// continues the line. `FROM` comes first and only once.
pub fn parse(text: &str) -> Result<Plan> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut cur: Option<(usize, String)> = None;
    for (i, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if cur.is_none() && (t.is_empty() || t.starts_with('#')) {
            continue;
        }
        let (n, mut acc) = cur.take().unwrap_or((i + 1, String::new()));
        match t.strip_suffix('\\') {
            Some(head) => {
                acc.push_str(head.trim_end());
                acc.push(' ');
                cur = Some((n, acc));
            }
            None => {
                acc.push_str(t);
                lines.push((n, acc));
            }
        }
    }
    if let Some((n, acc)) = cur {
        lines.push((n, acc));
    }
    let mut from = None;
    let mut steps = Vec::new();
    for (n, l) in lines {
        let (word, rest) = l.split_once(char::is_whitespace).unwrap_or((l.as_str(), ""));
        let rest = rest.trim();
        let need = |what: &str| -> Result<()> {
            if rest.is_empty() {
                bail!("line {n}: {word} needs {what}");
            }
            Ok(())
        };
        match word.to_ascii_uppercase().as_str() {
            "FROM" => {
                need("an image (name[:version])")?;
                if from.is_some() {
                    bail!("line {n}: only one FROM");
                }
                if rest.contains(char::is_whitespace) {
                    bail!("line {n}: FROM takes one image reference");
                }
                from = Some(rest.to_string());
            }
            _ if from.is_none() => bail!("line {n}: the file must start with FROM"),
            "RUN" => {
                need("a command")?;
                steps.push(Step::Run(rest.to_string()));
            }
            "COPY" => {
                let p: Vec<&str> = rest.split_whitespace().collect();
                if p.len() != 2 {
                    bail!("line {n}: COPY wants SRC DST (SRC under the file's folder, DST an absolute guest path)");
                }
                if !p[1].starts_with('/') {
                    bail!("line {n}: COPY destination must be an absolute path");
                }
                steps.push(Step::Copy {
                    src: p[0].into(),
                    dst: p[1].into(),
                });
            }
            "ENV" => {
                let (k, v) = rest
                    .split_once('=')
                    .or_else(|| rest.split_once(char::is_whitespace))
                    .with_context(|| format!("line {n}: ENV wants KEY=VALUE"))?;
                let k = k.trim();
                if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    bail!("line {n}: {k:?} is not a variable name");
                }
                steps.push(Step::Env(k.into(), v.trim().into()));
            }
            "AGENT" => {
                need("an agent name")?;
                let words = split_words(rest).with_context(|| format!("line {n}"))?;
                let name = &words[0];
                if name == "shell"
                    || name.is_empty()
                    || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    bail!("line {n}: {name:?} is not an agent name (letters, digits, - and _; not shell)");
                }
                let mut def = Vec::new();
                for w in &words[1..] {
                    let (k, v) = w.split_once('=').with_context(|| {
                        format!("line {n}: AGENT wants key=value after the name, not {w:?}")
                    })?;
                    if !sbx::DEF_KEYS.contains(&k) {
                        bail!("line {n}: unknown agent key {k:?} ({})", sbx::DEF_KEYS.join(", "));
                    }
                    let ok = match k {
                        "mcp" => ["claude", "codex", "gemini", "none"].contains(&v),
                        "seed" => ["claude", "none"].contains(&v),
                        _ => true,
                    };
                    if !ok {
                        bail!("line {n}: bad value {v:?} for {k}");
                    }
                    def.push((k.to_string(), v.to_string()));
                }
                if !def.is_empty() && !def.iter().any(|(k, v)| k == "command" && !v.is_empty()) {
                    bail!("line {n}: the definition of {name} needs command=…");
                }
                steps.push(Step::Agent(name.clone(), def));
            }
            other => bail!("line {n}: unknown instruction {other} (FROM, RUN, COPY, ENV, AGENT)"),
        }
    }
    let from = from.context("the file has no FROM")?;
    Ok(Plan { from, steps })
}

/// Splits a line into words, honouring single and double quotes.
fn split_words(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut inw = false;
    let mut q: Option<char> = None;
    for c in s.chars() {
        match (q, c) {
            (Some(x), c) if c == x => q = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                q = Some(c);
                inw = true;
            }
            (None, c) if c.is_whitespace() => {
                if inw {
                    out.push(std::mem::take(&mut cur));
                    inw = false;
                }
            }
            (None, c) => {
                cur.push(c);
                inw = true;
            }
        }
    }
    if q.is_some() {
        bail!("an unclosed quote");
    }
    if inw {
        out.push(cur);
    }
    Ok(out)
}

/// The host path a `COPY` source names: inside the folder of the file.
fn resolve_src(ctx: &Path, src: &str) -> Result<String> {
    let full = ctx.join(src);
    let canon = full
        .canonicalize()
        .with_context(|| format!("COPY {src}: not found next to the Msksfile"))?;
    let root = ctx.canonicalize()?;
    if !canon.starts_with(&root) {
        bail!("COPY {src}: it is outside the Msksfile's folder");
    }
    let mut s = canon.display().to_string();
    if src.ends_with('/') && !s.ends_with('/') {
        s.push('/');
    }
    Ok(s)
}

/// The shell text that runs one `RUN` step: the `ENV`s so far, stdin closed.
fn run_script(env: &[(String, String)], cmd: &str) -> String {
    let mut s = String::new();
    for (k, v) in env {
        s.push_str(&format!("export {k}={}; ", sbx::quote(v)));
    }
    s.push_str("exec </dev/null; set -e; ");
    s.push_str(cmd);
    s
}

fn describe(s: &Step) -> String {
    let cut = |t: &str| {
        let one = t.replace('\n', " ");
        if one.chars().count() > 60 {
            format!("{}…", one.chars().take(59).collect::<String>())
        } else {
            one
        }
    };
    match s {
        Step::Run(c) => format!("RUN {}", cut(c)),
        Step::Copy { src, dst } => format!("COPY {src} {dst}"),
        Step::Env(k, _) => format!("ENV {k}"),
        Step::Agent(a, _) => format!("AGENT {a}"),
    }
}

pub struct Args {
    pub file: PathBuf,
    pub tag: String,
    pub open_network: bool,
    pub verbose: bool,
}

pub async fn run(c: &Client, a: Args) -> Result<Value> {
    let text = std::fs::read_to_string(&a.file)
        .with_context(|| format!("cannot read {}", a.file.display()))?;
    let plan = parse(&text)?;
    let ctx = a
        .file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    // Fail before booting anything when a COPY source is missing.
    let mut copies = Vec::new();
    for s in &plan.steps {
        if let Step::Copy { src, .. } = s {
            copies.push(resolve_src(&ctx, src)?);
        }
    }
    let (name, version) = match a.tag.split_once(':') {
        Some((n, v)) => (n.to_string(), Some(v.to_string())),
        None => (a.tag.clone(), None),
    };
    let ws = format!("build-{}", std::process::id());
    let total = plan.steps.len();
    eprintln!("Building {} from {} ({total} step{})", a.tag, plan.from, if total == 1 { "" } else { "s" });

    let spin = sbx::Spinner::start("Starting the build sandbox…");
    let made = std::process::Command::new(std::env::current_exe()?)
        .args(["create", &ws, "--image", &plan.from])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    spin.stop();
    if !made.status.success() {
        eprint!("{}", String::from_utf8_lossy(&made.stderr));
        bail!("could not create the build sandbox from {}", plan.from);
    }
    let r = build_in(c, &ws, &plan, &copies, &a, &name, version.as_deref()).await;
    let path = format!("/api/v1/workspaces/{ws}");
    let _ = call(c, Method::POST, &format!("{path}/stop"), None).await;
    let _ = call(c, Method::DELETE, &path, None).await;
    r?;
    eprintln!("Built {}. Use it with: msks create NAME --image {}", a.tag, a.tag);
    Ok(json!({"image": a.tag, "from": plan.from, "steps": total}))
}

async fn build_in(
    c: &Client,
    ws: &str,
    plan: &Plan,
    copies: &[String],
    a: &Args,
    name: &str,
    version: Option<&str>,
) -> Result<()> {
    let base = format!("/api/v1/workspaces/{ws}");
    if a.open_network {
        call(c, Method::PUT, &format!("{base}/egress/policy"), Some(json!({"mode": "allow"}))).await?;
    }
    let spin = sbx::Spinner::start("Starting the build sandbox…");
    let up = async {
        call(c, Method::POST, &format!("{base}/start"), None).await?;
        session::wait_agent(c, ws, Some("root")).await
    }
    .await;
    spin.stop();
    up.with_context(|| {
        format!(
            "the guest of {} did not answer: its image has no msks agent (an image from before msks-guestd, e.g. an imported original alpine-base). Rebuild it with scripts/publish-images.sh and import it again",
            plan.from
        )
    })?;
    let mut env: Vec<(String, String)> = Vec::new();
    let mut copy_i = 0;
    let total = plan.steps.len();
    for (i, step) in plan.steps.iter().enumerate() {
        let label = format!("[{}/{total}] {}", i + 1, describe(step));
        let spin = sbx::Spinner::start(&label);
        if !spin.active() {
            eprintln!("{label}");
        }
        let r = match step {
            Step::Run(cmd) => exec(c, ws, &run_script(&env, cmd), a.verbose).await,
            Step::Copy { dst, .. } => {
                let src = &copies[copy_i];
                copy_i += 1;
                cp::put(c, Some("root"), ws, src, dst).await
            }
            Step::Env(k, v) => {
                env.push((k.clone(), v.clone()));
                let line = format!("export {k}={}", sbx::quote(v));
                let cmd = format!(
                    "mkdir -p /etc/profile.d && printf '%s\\n' {} >> /etc/profile.d/99-msks-env.sh",
                    sbx::quote(&line)
                );
                exec(c, ws, &cmd, a.verbose).await
            }
            Step::Agent(n, def) => {
                let file = format!("{}/{n}", sbx::AGENTS_DIR);
                let mut cmd = format!("mkdir -p {} /etc/msks && ", sbx::AGENTS_DIR);
                if def.is_empty() {
                    cmd += &format!(
                        "[ -r {file} ] || {{ echo 'the base image has no definition for the agent {n}: give it as AGENT {n} command=… ' >&2; exit 1; }}; "
                    );
                } else {
                    let text: String = def.iter().map(|(k, v)| format!("{k}={}\n", sbx::quote(v))).collect();
                    cmd += &format!("printf %s {} > {file} && ", sbx::quote(&text));
                }
                cmd += &format!("printf '%s\\n' {} > /etc/msks/agent", sbx::quote(n));
                exec(c, ws, &cmd, a.verbose).await
            }
        };
        let tty = spin.active();
        spin.stop();
        match r {
            Ok(()) if tty => eprintln!("✔ {label}"),
            Ok(()) => {}
            Err(e) => {
                if tty {
                    eprintln!("✘ {label}");
                }
                return Err(e.context(format!("step {} failed: {}", i + 1, describe(step))));
            }
        }
    }
    let _ = exec(c, ws, "sync", false).await;
    let spin = sbx::Spinner::start("Saving the image…");
    call(c, Method::POST, &format!("{base}/stop"), None).await?;
    let mut body = json!({"workspace": ws, "name": name});
    if let Some(v) = version {
        body["version"] = json!(v);
    }
    let saved = call(c, Method::POST, "/api/v1/images/save", Some(body)).await;
    spin.stop();
    saved?;
    Ok(())
}

/// One command as root. The guest's output is kept and shown (its last lines)
/// only when the command fails, or always with `--verbose`.
async fn exec(c: &Client, ws: &str, script: &str, verbose: bool) -> Result<()> {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    if !verbose {
        let s2 = seen.clone();
        *session::TAP.lock().unwrap() = Some(Box::new(move |b: &[u8]| {
            let mut g = s2.lock().unwrap();
            if g.len() < 1 << 20 {
                g.extend_from_slice(b);
            }
        }));
        session::HIDE.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let o = session::Opts {
        user: Some("root".into()),
        tty: Some(false),
        // `session` already wraps one command line in `sh -lc`.
        command: vec![script.into()],
        ..Default::default()
    };
    let code = session::run(c, ws, &o).await;
    session::HIDE.store(false, std::sync::atomic::Ordering::Relaxed);
    *session::TAP.lock().unwrap() = None;
    let code = code?;
    if code != 0 {
        let out = String::from_utf8_lossy(&seen.lock().unwrap()).to_string();
        let lines: Vec<&str> = out.lines().collect();
        let tail = lines[lines.len().saturating_sub(30)..].join("\n");
        let shown = if verbose { format!("\ncommand: {script}") } else { String::new() };
        bail!("exit {code}{}{shown}", if tail.is_empty() { String::new() } else { format!("\n{tail}") });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_instruction() {
        let p = parse(
            "# base\nFROM alpine-base:3.22\n\nRUN apk add --no-cache \\\n  git ripgrep\nCOPY ./dots/ /home/msks/\nENV EDITOR=nano\nenv A b c\nAGENT claude\n",
        )
        .unwrap();
        assert_eq!(p.from, "alpine-base:3.22");
        assert_eq!(
            p.steps,
            vec![
                Step::Run("apk add --no-cache git ripgrep".into()),
                Step::Copy { src: "./dots/".into(), dst: "/home/msks/".into() },
                Step::Env("EDITOR".into(), "nano".into()),
                Step::Env("A".into(), "b c".into()),
                Step::Agent("claude".into(), vec![]),
            ]
        );
    }

    #[test]
    fn agent_definitions_keep_their_quotes() {
        let p = parse("FROM a\nAGENT codex command=codex auto=\"--yolo --x\" install='msks_node && sudo npm i -g @openai/codex' mcp=codex\n").unwrap();
        assert_eq!(
            p.steps,
            vec![Step::Agent(
                "codex".into(),
                vec![
                    ("command".into(), "codex".into()),
                    ("auto".into(), "--yolo --x".into()),
                    ("install".into(), "msks_node && sudo npm i -g @openai/codex".into()),
                    ("mcp".into(), "codex".into()),
                ]
            )]
        );
    }

    #[test]
    fn bad_files_say_the_line() {
        assert!(parse("RUN x\n").unwrap_err().to_string().contains("start with FROM"));
        assert!(parse("").unwrap_err().to_string().contains("no FROM"));
        assert!(parse("FROM a\nFROM b\n").unwrap_err().to_string().contains("line 2"));
        assert!(parse("FROM a\nCOPY x y\n").unwrap_err().to_string().contains("absolute"));
        assert!(parse("FROM a\nCOPY x\n").unwrap_err().to_string().contains("SRC DST"));
        assert!(parse("FROM a\nENV =v\n").is_err());
        assert!(parse("FROM a\nAGENT nope foo=1\n").unwrap_err().to_string().contains("unknown agent key"));
        assert!(parse("FROM a\nAGENT nope auto=--x\n").unwrap_err().to_string().contains("command"));
        assert!(parse("FROM a\nAGENT shell\n").is_err());
        assert!(parse("FROM a\nAGENT x command='y\n").is_err());
        assert!(parse("FROM a\nWORKDIR /x\n").unwrap_err().to_string().contains("unknown instruction"));
    }

    #[test]
    fn run_scripts_carry_the_env_and_close_stdin() {
        let s = run_script(&[("K".into(), "v w".into())], "echo $K");
        assert_eq!(s, "export K='v w'; exec </dev/null; set -e; echo $K");
    }

    #[test]
    fn copy_sources_stay_inside_the_folder() {
        let d = std::env::temp_dir().join(format!("msks-build-test-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
        assert!(resolve_src(&d, "f").unwrap().ends_with("/f"));
        assert!(resolve_src(&d, "sub/").unwrap().ends_with("/sub/"));
        assert!(resolve_src(&d, "../x").is_err());
        assert!(resolve_src(&d, "missing").unwrap_err().to_string().contains("not found"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
