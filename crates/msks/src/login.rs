//! `msks login claude`: one login for every workspace.
//!
//! The token (from `claude setup-token`, long lived) is kept on the host
//! (0600). Workspaces never see it: `run`/`agent` mint a placeholder for it
//! and the interceptor swaps it for the real one on its way to
//! `api.anthropic.com`. The guest also gets a seeded `~/.claude.json` so
//! onboarding, the trust dialog and the bypass warning do not appear.

use anyhow::{Context, Result, bail};
use hyper::Method;
use serde_json::{Value, json};
use std::path::PathBuf;

use crate::client::Client;
use crate::{call, session};

/// Environment variable Claude Code reads its OAuth token from.
pub const TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// The token is valid about a year; warn after this many days.
const WARN_DAYS: u64 = 330;

#[derive(clap::Args, Debug)]
pub struct LoginArgs {
    /// Agent to log in.
    pub agent: Option<String>,
    /// Show whether a login is stored.
    #[arg(long)]
    pub status: bool,
    /// Store this token instead of running the login (`-` reads stdin).
    #[arg(long)]
    pub token: Option<String>,
    /// Do not open the browser; only print the link.
    #[arg(long)]
    pub no_browser: bool,
}

fn dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let base = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| format!("{home}/.config"));
    PathBuf::from(std::env::var("MSKSC_LOGIN_DIR").unwrap_or_else(|_| format!("{base}/msks/login")))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn save(d: &std::path::Path, token: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(d)?;
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    let f = d.join("claude.json");
    std::fs::write(
        &f,
        serde_json::to_string_pretty(&json!({"token": token, "created": now()}))?,
    )?;
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// The stored token and the day it was stored.
pub fn load(d: &std::path::Path) -> Option<(String, u64)> {
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(d.join("claude.json")).ok()?).ok()?;
    Some((
        v["token"].as_str()?.to_string(),
        v["created"].as_u64().unwrap_or(0),
    ))
}

/// The token workspaces use: the host variable, else the stored login.
pub fn claude_token() -> Option<String> {
    std::env::var(TOKEN_VAR)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| load(&dir()).map(|(t, _)| t))
}

fn valid_token(t: &str) -> bool {
    t.starts_with("sk-ant-")
        && t.len() > 20
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Remove escape sequences (CSI, OSC) and CR; keep `\n`.
pub fn strip_ansi(b: &[u8]) -> String {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            0x1b if b.get(i + 1) == Some(&b'[') => {
                i += 2;
                while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                    i += 1;
                }
                i += 1;
            }
            0x1b if b.get(i + 1) == Some(&b']') => {
                i += 2;
                while i < b.len() && b[i] != 0x07 && !(b[i] == 0x1b && b.get(i + 1) == Some(&b'\\'))
                {
                    i += 1;
                }
                i += if b.get(i) == Some(&0x07) { 1 } else { 2 };
            }
            0x1b => i += 2,
            b'\r' => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// From `start`, the run of `ok` characters, continuing across a line break
/// only when the line was as wide as the terminal (a wrapped line).
fn grab(
    text: &str,
    start: usize,
    cols: usize,
    ok: impl Fn(char) -> bool,
) -> Option<(String, bool)> {
    let mut s = String::new();
    let mut line = 0usize;
    let mut chars = text[start..].chars().peekable();
    while let Some(ch) = chars.next() {
        if ok(ch) {
            s.push(ch);
            line += 1;
        } else if ch == '\n' && line + 2 >= cols && chars.peek().is_some() {
            line = 0;
        } else {
            return Some((s, true));
        }
    }
    Some((s, false))
}

/// The OAuth link in the output, and whether it is complete (followed by
/// something that is not part of it).
pub fn find_url(text: &str, cols: usize) -> Option<(String, bool)> {
    let at = text
        .find("https://claude.ai/oauth/authorize")
        .or_else(|| text.find("https://claude.com/cai/oauth/authorize"))
        .or_else(|| text.find("https://platform.claude.com/oauth/authorize"))?;
    grab(text, at, cols, |c| {
        c.is_ascii_graphic() && c != '"' && c != '\''
    })
}

/// The token printed by `claude setup-token`.
pub fn find_token(text: &str, cols: usize) -> Option<String> {
    let at = text.find("sk-ant-o")?;
    let (t, done) = grab(text, at, cols, |c| {
        c.is_ascii_alphanumeric() || c == '-' || c == '_'
    })?;
    (done && valid_token(&t)).then_some(t)
}

fn open_browser(url: &str) {
    for opener in ["xdg-open", "open"] {
        if std::process::Command::new(opener)
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

fn status() -> Value {
    let d = dir();
    match load(&d) {
        Some((_, created)) => {
            let days = now().saturating_sub(created) / 86400;
            let mut v = json!({"agent": "claude", "logged_in": true, "stored_days_ago": days, "file": d.join("claude.json")});
            if days >= WARN_DAYS {
                v["warning"] = json!("the token is about to expire: run `msks login claude` again");
            }
            v
        }
        None if std::env::var(TOKEN_VAR).is_ok() => {
            json!({"agent": "claude", "logged_in": true, "source": TOKEN_VAR})
        }
        None => json!({"agent": "claude", "logged_in": false}),
    }
}

pub async fn run_login(c: &Client, a: LoginArgs) -> Result<()> {
    if let Some(ag) = a.agent.as_deref()
        && ag != "claude"
    {
        bail!("only claude has a login here; for other services use `msks secret set`");
    }
    if a.status {
        return crate::tabular::print(&status(), crate::as_json());
    }
    let token = match a.token.as_deref() {
        Some("-") => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s.trim().to_string()
        }
        Some(t) => t.trim().to_string(),
        None => interactive(c, !a.no_browser).await?,
    };
    if !valid_token(&token) {
        bail!("that is not a Claude token (it starts with sk-ant-)");
    }
    save(&dir(), &token)?;
    eprintln!(
        "Logged in. New `msks run claude` and `msks agent` sessions use this token; it never enters the VM."
    );
    Ok(())
}

pub fn run_logout() -> Result<()> {
    let f = dir().join("claude.json");
    match std::fs::remove_file(&f) {
        Ok(()) => eprintln!("Logged out of claude."),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("No stored login."),
        Err(e) => return Err(e).context("removing the stored login"),
    }
    Ok(())
}

/// Runs `claude setup-token` in a throwaway workspace and reads the token off
/// its screen. The workspace is removed afterwards.
async fn interactive(c: &Client, browser: bool) -> Result<String> {
    let name = format!("login-claude-{}", std::process::id());
    let spin = crate::sbx::Spinner::start("Preparing a temporary sandbox for the login…");
    if !spin.active() {
        eprintln!("== creating a temporary workspace ({name})");
    }
    let o = std::process::Command::new(std::env::current_exe()?)
        .args(["create", &name, "--image", "alpine-dev"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    spin.stop();
    if !o.status.success() {
        eprint!("{}", String::from_utf8_lossy(&o.stderr));
        bail!("could not create {name}");
    }
    let r = login_in(c, &name, browser).await;
    let _ = call(
        c,
        Method::POST,
        &format!("/api/v1/workspaces/{name}/stop"),
        None,
    )
    .await;
    let _ = call(
        c,
        Method::DELETE,
        &format!("/api/v1/workspaces/{name}"),
        None,
    )
    .await;
    r
}

async fn login_in(c: &Client, name: &str, browser: bool) -> Result<String> {
    let spin = crate::sbx::Spinner::start("Starting the sandbox…");
    let up = async {
        call(
            c,
            Method::POST,
            &format!("/api/v1/workspaces/{name}/start"),
            None,
        )
        .await?;
        session::wait_agent(c, name, None).await
    }
    .await;
    spin.stop();
    up?;
    let cols = crate::forward::terminal_size()
        .map(|(_, c)| c as usize)
        .unwrap_or(80);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let (s2, mut opened) = (seen.clone(), false);
    *session::TAP.lock().unwrap() = Some(Box::new(move |b: &[u8]| {
        let mut g = s2.lock().unwrap();
        if g.len() < 1 << 20 {
            g.extend_from_slice(b);
        }
        if !opened && let Some((u, true)) = find_url(&strip_ansi(&g), cols) {
            opened = true;
            if browser {
                open_browser(&u);
            }
            eprint!(
                "\r\x1b[K{}\r\n{u}\r\n\r\nThen copy the code the page shows, paste it here and press Enter.\r\n\r\n",
                if browser {
                    "Your browser should have opened. If not, open this link:"
                } else {
                    "Open this link in your browser:"
                }
            );
        }
    }));
    let o = session::Opts {
        tty: Some(true),
        command: vec!["claude".into(), "setup-token".into()],
        ..Default::default()
    };
    session::HIDE.store(true, std::sync::atomic::Ordering::Relaxed);
    let code = session::run(c, name, &o).await;
    session::HIDE.store(false, std::sync::atomic::Ordering::Relaxed);
    *session::TAP.lock().unwrap() = None;
    let code = code?;
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprintln!("\r\x1b[K");
    }
    let text = strip_ansi(&seen.lock().unwrap());
    match find_token(&text, cols) {
        Some(t) => Ok(t),
        None if code != 0 => bail!("the login did not finish (exit {code})"),
        None => bail!("no token in the output; paste it with `msks login claude --token -`"),
    }
}

/// Shell for the guest, before Claude starts: marks onboarding done, trusts
/// the directory (a shell word), accepts the bypass-permissions notice, and silences the updater.
/// `host` carries a few cosmetic settings (theme…) from the host.
pub fn seed_line(dir_sh: &str, host: &Value) -> String {
    let host = serde_json::to_string(host).unwrap_or_else(|_| "{}".into());
    let q = crate::sbx::quote;
    let json_patch = "jq --arg d \"$D\" --argjson h \"$H\" '$h + . + {hasCompletedOnboarding:true, bypassPermissionsModeAccepted:true, \
        projects:((.projects//{}) + {($d):(((.projects//{})[$d]//{}) + {hasTrustDialogAccepted:true, hasCompletedProjectOnboarding:true})})}'";
    format!(
        "export DISABLE_AUTOUPDATER=1 CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1; \
         if command -v jq >/dev/null 2>&1; then D={d}; H={h}; mkdir -p \"$HOME/.claude\"; \
         f=\"$HOME/.claude.json\"; [ -s \"$f\" ] || echo '{{}}' > \"$f\"; {p} \"$f\" > \"$f.tmp\" && mv \"$f.tmp\" \"$f\"; \
         s=\"$HOME/.claude/settings.json\"; [ -s \"$s\" ] || echo '{{}}' > \"$s\"; \
         jq '. + {{skipDangerousModePermissionPrompt:true}}' \"$s\" > \"$s.tmp\" && mv \"$s.tmp\" \"$s\"; fi; ",
        d = dir_sh,
        h = q(&host),
        p = json_patch,
    )
}

/// Cosmetic settings copied from the host's `~/.claude.json` (never the
/// account, projects or servers).
pub fn host_settings() -> Value {
    let home = std::env::var("HOME").unwrap_or_default();
    let v: Value = std::fs::read_to_string(format!("{home}/.claude.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    pick(&v)
}

pub fn pick(v: &Value) -> Value {
    let mut o = serde_json::Map::new();
    for k in [
        "theme",
        "editorMode",
        "verbose",
        "diffTool",
        "preferredNotifChannel",
    ] {
        if let Some(x) = v.get(k) {
            o.insert(k.into(), x.clone());
        }
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escapes_and_finds_a_wrapped_url() {
        let raw = "\x1b[2Jvisit:\r\n\x1b]8;;x\x07https://claude.ai/oauth/authorize?code=true&client_id=a\r\nbcd&scope=x\x1b]8;;\x07\r\n\r\nPaste";
        let t = strip_ansi(raw.as_bytes());
        // Lines of 56 and 12 chars: wrapped when the terminal is 57 wide.
        let (u, done) = find_url(&t, 57).unwrap();
        assert!(done);
        assert_eq!(
            u,
            "https://claude.ai/oauth/authorize?code=true&client_id=abcd&scope=x"
        );
        let (u, _) = find_url(&t, 200).unwrap();
        assert_eq!(u, "https://claude.ai/oauth/authorize?code=true&client_id=a");
    }

    #[test]
    fn an_unfinished_url_is_not_complete() {
        let (_, done) = find_url("https://claude.ai/oauth/authorize?x=1", 80).unwrap();
        assert!(!done);
    }

    #[test]
    fn token_is_taken_whole_and_only_when_finished() {
        let t = "Your token:\nsk-ant-oat01-AbC_d-123456789012345\n\nStore it";
        assert_eq!(
            find_token(t, 80).unwrap(),
            "sk-ant-oat01-AbC_d-123456789012345"
        );
        assert!(find_token("sk-ant-oat01-AbC_d-123456789012345", 80).is_none());
        let w = "sk-ant-oat01-AbC_d-\n123456789012345\nnext";
        assert_eq!(
            find_token(w, 20).unwrap(),
            "sk-ant-oat01-AbC_d-123456789012345"
        );
        assert!(find_token("no token here\n", 80).is_none());
    }

    #[test]
    fn store_is_private_and_round_trips() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("msks-login-{}", std::process::id()));
        save(&d, "sk-ant-oat01-abcdefghijklmnopqrstuv").unwrap();
        assert_eq!(load(&d).unwrap().0, "sk-ant-oat01-abcdefghijklmnopqrstuv");
        assert_eq!(
            std::fs::metadata(d.join("claude.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::remove_file(d.join("claude.json")).unwrap();
        std::fs::remove_dir(&d).unwrap();
        assert!(!valid_token("hello"));
    }

    #[test]
    fn only_cosmetic_host_settings_are_taken() {
        let v = json!({"theme":"light","oauthAccount":{"x":1},"projects":{"/a":{}},"userID":"u","verbose":true});
        assert_eq!(pick(&v), json!({"theme":"light","verbose":true}));
    }

    #[test]
    fn seed_is_valid_shell_and_edits_the_files() {
        let l = seed_line(&crate::sbx::quote("/work/x y"), &json!({"theme":"light"}));
        assert!(
            std::process::Command::new("sh")
                .args(["-n", "-c", &l])
                .status()
                .unwrap()
                .success()
        );
        if std::process::Command::new("jq")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let home = std::env::temp_dir().join(format!("msks-seed-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            r#"{"userID":"keep","projects":{"/other":{"a":1}}}"#,
        )
        .unwrap();
        let st = std::process::Command::new("sh")
            .args(["-c", &l])
            .env("HOME", &home)
            .status()
            .unwrap();
        assert!(st.success());
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(v["userID"], "keep");
        assert_eq!(v["theme"], "light");
        assert_eq!(v["hasCompletedOnboarding"], true);
        assert_eq!(v["bypassPermissionsModeAccepted"], true);
        assert_eq!(v["projects"]["/work/x y"]["hasTrustDialogAccepted"], true);
        assert_eq!(v["projects"]["/other"]["a"], 1);
        let s: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(s["skipDangerousModePermissionPrompt"], true);
        std::fs::remove_file(home.join(".claude.json")).unwrap();
        std::fs::remove_file(home.join(".claude/settings.json")).unwrap();
        std::fs::remove_dir(home.join(".claude")).unwrap();
        std::fs::remove_dir(&home).unwrap();
    }
}
