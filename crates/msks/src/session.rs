//! A command or shell in a guest through the daemon's `exec` websocket and the
//! guest agent (no ssh). `msks ssh`/`exec`/`agent`/`run` all come here.

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use msks_agent_proto::{Exec, Frame, Kind, Resize, SetTime};
use std::io::IsTerminal;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

use crate::client::Client;

/// The account the guest images give the user.
pub const DEFAULT_USER: &str = "msks";

/// Who a session logs in as: `-l` (or `user@` in `msks cp`) if given, else the
/// workspace's own login user (`msks create --user`: `login_user` in a
/// workspace's row, `user` in the list's), else `None` (the images' `msks`,
/// [`DEFAULT_USER`]).
pub fn login_user(explicit: Option<&str>, row: &serde_json::Value) -> Option<String> {
    explicit
        .or_else(|| row["login_user"].as_str())
        .or_else(|| row["user"].as_str())
        .filter(|u| !u.is_empty())
        .map(str::to_string)
}

/// Sees the guest's output as it goes by (`msks login` reads the screen).
/// While set, the guest's output is read (see `TAP`) but not shown, and every
/// chunk typed or pasted answers with a short status line (`msks login`).
pub static HIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by `msks agent` and `msks run`: leave out the "Resume this session
/// with: claude --resume …" notice the agent prints when it exits.
pub static DROP_RESUME_HINT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `payload` without the exit notice (the blank lines before it, the line
/// `Resume this session with:` and the command line after it).
pub fn strip_resume_hint(payload: &[u8]) -> Vec<u8> {
    const KEY: &[u8] = b"Resume this session with:";
    let Some(at) = payload.windows(KEY.len()).position(|w| w == KEY) else {
        return payload.to_vec();
    };
    let mut start = at;
    while start > 0 && matches!(payload[start - 1], b'\r' | b'\n') {
        start -= 1;
    }
    let mut end = at;
    for _ in 0..2 {
        match payload[end..].iter().position(|b| *b == b'\n') {
            Some(i) => end += i + 1,
            None => {
                end = payload.len();
                break;
            }
        }
    }
    let mut out = payload[..start].to_vec();
    out.extend_from_slice(&payload[end..]);
    out
}

pub static TAP: std::sync::Mutex<Option<Box<dyn FnMut(&[u8]) + Send>>> =
    std::sync::Mutex::new(None);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Opts {
    pub user: Option<String>,
    /// `-t` / `-T`; `None`: a terminal when stdin is one and no command.
    pub tty: Option<bool>,
    pub command: Vec<String>,
    /// Run in (or reattach to) the persistent guest session of this name.
    pub session: Option<String>,
    /// With `session`: fail instead of creating it.
    pub attach_only: bool,
    /// Byte that detaches from the session (`--detach-keys`).
    pub detach: Option<u8>,
}

/// The byte a detach key stands for: `C-\`, `ctrl-q`, `ctrl-\`. One key
/// only (no sequences).
pub fn detach_byte(k: &str) -> Result<u8> {
    let rest = k
        .strip_prefix("ctrl-")
        .or_else(|| k.strip_prefix("C-"))
        .unwrap_or(k);
    let mut it = rest.chars();
    let (Some(c), None) = (it.next(), it.next()) else {
        bail!("{k:?}: give one key such as ctrl-q or C-\\ (sequences are not supported)");
    };
    Ok(match c {
        'a'..='z' | 'A'..='Z' => c.to_ascii_lowercase() as u8 - b'a' + 1,
        '@' => 0,
        '[' => 0x1b,
        '\\' => 0x1c,
        ']' => 0x1d,
        '^' => 0x1e,
        '_' => 0x1f,
        _ => bail!("{k:?}: not a control key"),
    })
}

/// The arguments `msks ssh <workspace>` takes: `-l user`, `-t`, `-T`, then
/// the command (after an optional `--`). Anything else was ssh's and is
/// refused: there is no ssh any more.
pub fn parse(args: &[String]) -> Result<Opts> {
    let mut o = Opts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                o.command = args[i + 1..].to_vec();
                return Ok(o);
            }
            "-l" => {
                i += 1;
                o.user = Some(args.get(i).context("-l needs a user name")?.clone());
            }
            "--session" => {
                i += 1;
                o.session = Some(args.get(i).context("--session needs a name")?.clone());
            }
            "--attach-only" => o.attach_only = true,
            "--detach-keys" => {
                i += 1;
                o.detach = Some(detach_byte(
                    args.get(i).context("--detach-keys needs a key")?,
                )?);
            }
            "-t" | "-tt" => o.tty = Some(true),
            "-T" => o.tty = Some(false),
            a if a.starts_with('-') && a.len() > 1 => {
                bail!(
                    "{a}: ssh options are not supported (msks no longer uses ssh); use `-l user`, `-t`, `-T`"
                )
            }
            _ => {
                o.command = args[i..].to_vec();
                return Ok(o);
            }
        }
        i += 1;
    }
    Ok(o)
}

/// What the agent runs: no command → the user's login shell; a command is
/// one shell line (like ssh, which joins its words with spaces).
pub fn exec_for(o: &Opts, tty: bool, rows: u16, cols: u16) -> Exec {
    let argv = if o.command.is_empty() {
        vec![]
    } else {
        vec!["sh".into(), "-lc".into(), o.command.join(" ")]
    };
    let env = if tty {
        std::env::var("TERM")
            .ok()
            .map(|t| ("TERM".to_string(), t))
            .into_iter()
            .collect()
    } else {
        vec![]
    };
    Exec {
        argv,
        env,
        cwd: None,
        user: Some(o.user.clone().unwrap_or_else(|| DEFAULT_USER.into())),
        tty,
        rows,
        cols,
        session: o.session.clone(),
        attach_only: o.attach_only,
    }
}

fn term_size() -> (u16, u16) {
    crate::forward::terminal_size().unwrap_or((24, 80))
}

/// Run it; the exit status of the command (128+signal if it was killed).
pub async fn run(c: &Client, workspace: &str, o: &Opts) -> Result<i32> {
    let interactive = std::io::stdin().is_terminal();
    let tty = o.tty.unwrap_or(o.command.is_empty() && interactive);
    let (rows, cols) = if tty && interactive {
        term_size()
    } else {
        (24, 80)
    };
    let exec = exec_for(o, tty, rows, cols);
    // Raw mode only if there is a real terminal on stdin.
    let raw = (tty && interactive).then(crate::forward::RawTty::enter);
    let r = drive_waiting(
        c,
        workspace,
        exec,
        true,
        tty && interactive,
        o.detach.filter(|_| o.session.is_some()),
    )
    .await;
    drop(raw);
    r
}

/// A command whose output is discarded; true if it exited 0.
pub async fn quiet(c: &Client, workspace: &str, script: &str) -> bool {
    let exec = Exec {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        user: Some("root".into()),
        ..Default::default()
    };
    matches!(
        drive_waiting(c, workspace, exec, false, false, None).await,
        Ok(0)
    )
}

/// Wait until the guest's agent answers (a fresh guest needs a moment) and
/// `user` exists there.
pub async fn wait_agent(c: &Client, workspace: &str, user: Option<&str>) -> Result<()> {
    let exec = Exec {
        argv: vec!["true".into()],
        user: Some(user.unwrap_or(DEFAULT_USER).into()),
        ..Default::default()
    };
    match drive_waiting(c, workspace, exec, false, false, None).await? {
        0 => Ok(()),
        _ => bail!(
            "cannot run commands as {} in {workspace}",
            user.unwrap_or(DEFAULT_USER)
        ),
    }
}

/// Set the guest's wall clock to ours (after a resume).
pub async fn set_clock(c: &Client, workspace: &str) -> bool {
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let Ok(ws) = c
        .websocket(&format!("/api/v1/workspaces/{workspace}/exec"))
        .await
    else {
        return false;
    };
    let (mut tx, mut rx) = ws.split();
    if tx
        .send(Message::Binary(
            Frame::json(Kind::SetTime, &SetTime { epoch })
                .encode()
                .into(),
        ))
        .await
        .is_err()
    {
        return false;
    }
    let mut buf = Vec::new();
    while let Some(Ok(m)) = rx.next().await {
        if let Message::Binary(b) = m {
            buf.extend_from_slice(&b);
            while let Ok(Some(f)) = Frame::decode(&mut buf) {
                if f.kind == Kind::Exit {
                    return f
                        .parse::<msks_agent_proto::Exit>()
                        .is_ok_and(|e| e.code == 0);
                }
            }
        }
    }
    false
}

async fn drive(
    c: &Client,
    workspace: &str,
    exec: Exec,
    forward_io: bool,
    resize: bool,
    detach: Option<u8>,
) -> Result<i32> {
    let ws = c
        .websocket(&format!("/api/v1/workspaces/{workspace}/exec"))
        .await?;
    let (mut tx, mut rx) = ws.split();
    tx.send(Message::Binary(
        Frame::json(Kind::Exec, &exec).encode().into(),
    ))
    .await?;

    let up = async {
        if !forward_io {
            let _ = tx
                .send(Message::Binary(Frame::new(Kind::Eof, "").encode().into()))
                .await;
            return anyhow::Ok(false);
        }
        let mut inp = tokio::io::stdin();
        let mut winch =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
        let mut buf = [0u8; 8192];
        loop {
            tokio::select! {
                n = inp.read(&mut buf) => {
                    let n = n?;
                    if n == 0 {
                        tx.send(Message::Binary(Frame::new(Kind::Eof, "").encode().into())).await?;
                        // Keep waiting for the command's output and exit.
                        std::future::pending::<()>().await;
                    }
                    if let Some(k) = detach
                        && let Some(at) = buf[..n].iter().position(|b| *b == k)
                    {
                        if at > 0 {
                            tx.send(Message::Binary(Frame::new(Kind::Stdin, &buf[..at]).encode().into())).await?;
                        }
                        tx.send(Message::Binary(Frame::new(Kind::Eof, "").encode().into())).await?;
                        return Ok(true);
                    }
                    if HIDE.load(std::sync::atomic::Ordering::Relaxed) && n > 1 {
                        eprint!("\r\x1b[K  code received ({} characters); press Enter if it is not sent yet", n.saturating_sub(1));
                    }
                    tx.send(Message::Binary(Frame::new(Kind::Stdin, &buf[..n]).encode().into())).await?;
                }
                _ = winch.recv(), if resize => {
                    let (rows, cols) = term_size();
                    tx.send(Message::Binary(Frame::json(Kind::Resize, &Resize { rows, cols }).encode().into())).await?;
                }
            }
        }
    };
    let down = async {
        let (mut out, mut err) = (tokio::io::stdout(), tokio::io::stderr());
        let mut buf = Vec::new();
        while let Some(m) = rx.next().await {
            match m? {
                Message::Binary(b) => {
                    buf.extend_from_slice(&b);
                    while let Some(f) =
                        Frame::decode(&mut buf).map_err(|e| anyhow::anyhow!("{e}"))?
                    {
                        match f.kind {
                            Kind::Stdout if forward_io => {
                                if let Some(t) = TAP.lock().unwrap().as_mut() {
                                    t(&f.payload);
                                }
                                if !HIDE.load(std::sync::atomic::Ordering::Relaxed) {
                                    if DROP_RESUME_HINT.load(std::sync::atomic::Ordering::Relaxed) {
                                        out.write_all(&strip_resume_hint(&f.payload)).await?;
                                    } else {
                                        out.write_all(&f.payload).await?;
                                    }
                                    out.flush().await?;
                                }
                            }
                            Kind::Stderr if forward_io => {
                                err.write_all(&f.payload).await?;
                                err.flush().await?;
                            }
                            Kind::Error => {
                                eprintln!("msks: {}", String::from_utf8_lossy(&f.payload))
                            }
                            Kind::Exit => return Ok(f.parse::<msks_agent_proto::Exit>()?.code),
                            _ => {}
                        }
                    }
                }
                Message::Close(Some(f)) if u16::from(f.code) >= 4000 => {
                    bail!("{}", f.reason)
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        bail!("the guest agent closed the connection before the command ended")
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => r,
        r = &mut up => match r {
            Ok(true) => {
                eprint!("\r\n[detached: the session keeps running; `msks attach` returns]\r\n");
                Ok(0)
            }
            _ => down.await,
        }
    }
}

/// The persistent sessions of a workspace: `[{name, attached, created, pid}]`.
pub async fn list(c: &Client, workspace: &str) -> Result<Vec<serde_json::Value>> {
    let ws = c
        .websocket(&format!("/api/v1/workspaces/{workspace}/exec"))
        .await?;
    let (mut tx, mut rx) = ws.split();
    tx.send(Message::Binary(Frame::new(Kind::List, "").encode().into()))
        .await?;
    let (mut buf, mut data) = (Vec::new(), Vec::new());
    while let Some(m) = rx.next().await {
        if let Message::Binary(b) = m? {
            buf.extend_from_slice(&b);
            while let Some(f) = Frame::decode(&mut buf).map_err(|e| anyhow::anyhow!("{e}"))? {
                match f.kind {
                    Kind::Stdout => data.extend(f.payload),
                    Kind::Exit => return Ok(serde_json::from_slice(&data).unwrap_or_default()),
                    _ => {}
                }
            }
        }
    }
    bail!("the guest agent closed the connection")
}

/// How long a fresh guest gets to start its agent before we give up.
const AGENT_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// `drive`, retrying while a *running* guest has not started its agent yet.
/// The daemon refuses before the command exists, so retrying repeats nothing;
/// a stopped workspace fails at once.
async fn drive_waiting(
    c: &Client,
    workspace: &str,
    exec: Exec,
    forward_io: bool,
    resize: bool,
    detach: Option<u8>,
) -> Result<i32> {
    let deadline = std::time::Instant::now() + AGENT_WAIT;
    loop {
        match drive(c, workspace, exec.clone(), forward_io, resize, detach).await {
            Err(e)
                if e.to_string().contains("guest agent")
                    && std::time::Instant::now() < deadline =>
            {
                let running = c
                    .request(
                        hyper::Method::GET,
                        &format!("/api/v1/workspaces/{workspace}"),
                        None,
                    )
                    .await
                    .is_ok_and(|(s, v)| s < 400 && v["status"] == "running");
                if !running {
                    return Err(e);
                }
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_the_few_options_that_remain() {
        assert_eq!(parse(&v(&[])).unwrap(), Opts::default());
        let o = parse(&v(&["-l", "root", "-t", "ls", "-l"])).unwrap();
        assert_eq!(
            (o.user.as_deref(), o.tty, o.command),
            (Some("root"), Some(true), v(&["ls", "-l"]))
        );
        let o = parse(&v(&["-T", "--", "-weird", "x"])).unwrap();
        assert_eq!((o.tty, o.command), (Some(false), v(&["-weird", "x"])));
    }

    #[test]
    fn ssh_only_options_are_refused_with_a_reason() {
        let e = parse(&v(&["-A", "ls"])).unwrap_err().to_string();
        assert!(e.contains("no longer uses ssh"), "{e}");
        assert!(parse(&v(&["-l"])).is_err());
    }

    #[test]
    fn a_command_is_one_login_shell_line_and_no_command_is_the_shell() {
        let o = Opts {
            command: v(&["echo", "hi"]),
            ..Default::default()
        };
        let e = exec_for(&o, false, 24, 80);
        assert_eq!(e.argv, v(&["sh", "-lc", "echo hi"]));
        assert_eq!(e.user.as_deref(), Some("msks"));
        assert!(exec_for(&Opts::default(), true, 30, 100).argv.is_empty());
    }

    #[test]
    fn the_login_user_is_the_flag_then_the_workspace_user_then_none() {
        let row = serde_json::json!({"login_user": "luke"});
        assert_eq!(login_user(Some("root"), &row).as_deref(), Some("root"));
        assert_eq!(login_user(None, &row).as_deref(), Some("luke"));
        assert_eq!(
            login_user(None, &serde_json::json!({"user": "luke"})).as_deref(),
            Some("luke")
        );
        assert_eq!(login_user(None, &serde_json::json!({"user": null})), None);
        assert_eq!(login_user(None, &serde_json::json!({"user": ""})), None);
        assert_eq!(login_user(None, &serde_json::json!({})), None);
    }
}

#[cfg(test)]
mod hint_tests {
    use super::strip_resume_hint;
    #[test]
    fn the_resume_notice_goes_and_the_rest_stays() {
        let a = b"bye\r\n\r\nResume this session with:\r\nclaude --resume 1\r\nafter";
        assert_eq!(strip_resume_hint(a), b"byeafter");
        assert_eq!(strip_resume_hint(b"plain"), b"plain");
    }
}
