//! `msks cp`: copy a file or directory between the host and a workspace over
//! the guest agent. The tar stream is built and unpacked by msks itself on
//! both ends (`msks-agent-proto::copy`), as `docker cp` does: nothing but the
//! agent has to exist in the guest, and no rsync, tar or ssh on either side.

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use msks_agent_proto::{Exec, Frame, Kind};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use crate::client::Client;

/// `[user@]workspace:path`; local paths (`./a:b`, `/a:b`, `dir/a:b`) are not.
pub fn remote_spec(a: &str) -> Option<(Option<&str>, &str, &str)> {
    if a.starts_with('-') || a.starts_with('/') || a.starts_with('.') {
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

/// A `Write` that hands its bytes to the async side in chunks.
struct ChanWriter(mpsc::Sender<Vec<u8>>);

impl Write for ChanWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = b.len().min(64 * 1024);
        self.0
            .blocking_send(b[..n].to_vec())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the transfer ended"))?;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A `Read` fed by the async side.
struct ChanReader {
    rx: mpsc::Receiver<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.cur.len() {
            match self.rx.blocking_recv() {
                Some(v) => {
                    self.cur = v;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.cur.len() - self.pos);
        out[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Run `exec` in the guest, feeding `input` to its stdin and its stdout to
/// `output`; returns the exit code and what it wrote on stderr.
async fn stream(
    c: &Client,
    workspace: &str,
    exec: Exec,
    input: Option<mpsc::Receiver<Vec<u8>>>,
    output: Option<mpsc::Sender<Vec<u8>>>,
) -> Result<(i32, String)> {
    let ws = c.websocket(&format!("/api/v1/workspaces/{workspace}/exec")).await?;
    let (mut tx, mut rx) = ws.split();
    tx.send(Message::Binary(Frame::json(Kind::Exec, &exec).encode().into())).await?;
    let up = async {
        if let Some(mut input) = input {
            while let Some(chunk) = input.recv().await {
                tx.send(Message::Binary(Frame::new(Kind::Stdin, chunk).encode().into())).await?;
            }
        }
        tx.send(Message::Binary(Frame::new(Kind::Eof, "").encode().into())).await?;
        std::future::pending::<()>().await;
        anyhow::Ok(())
    };
    let down = async {
        let mut err = Vec::new();
        let mut buf = Vec::new();
        while let Some(m) = rx.next().await {
            match m? {
                Message::Binary(b) => {
                    buf.extend_from_slice(&b);
                    while let Some(f) = Frame::decode(&mut buf).map_err(|e| anyhow::anyhow!("{e}"))? {
                        match f.kind {
                            Kind::Stdout => {
                                if let Some(o) = &output {
                                    // A closed reader means the unpacker failed: its error is reported after.
                                    let _ = o.send(f.payload).await;
                                }
                            }
                            Kind::Stderr | Kind::Error => err.extend_from_slice(&f.payload),
                            Kind::Exit => {
                                let code = f.parse::<msks_agent_proto::Exit>()?.code;
                                return Ok((code, String::from_utf8_lossy(&err).trim().to_string()));
                            }
                            _ => {}
                        }
                    }
                }
                Message::Close(Some(f)) if u16::from(f.code) >= 4000 => bail!("{}", f.reason),
                Message::Close(_) => break,
                _ => {}
            }
        }
        bail!("the guest agent closed the connection before the copy ended")
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => r,
        e = &mut up => { e?; down.await }
    }
}

fn exec_for(user: Option<&str>, args: Vec<String>) -> Exec {
    let mut argv = vec!["msks-guestd".to_string()];
    argv.extend(args);
    Exec {
        argv,
        user: Some(user.unwrap_or(crate::session::DEFAULT_USER).to_string()),
        ..Default::default()
    }
}

/// `msks cp SRC DST`: exactly one side is `workspace:path`.
pub async fn run(c: &Client, src: &str, dst: &str, follow: bool) -> Result<()> {
    match (remote_spec(src), remote_spec(dst)) {
        (Some(_), Some(_)) => bail!("copy between two sandboxes is not supported; go through the host"),
        (None, None) => bail!("one side must be `sandbox:/path`"),
        (None, Some((user, ws, path))) => put(c, workspace_user(c, user, ws).await?.as_deref(), ws, src, path).await,
        (Some((user, ws, path)), None) => get(c, workspace_user(c, user, ws).await?.as_deref(), ws, path, dst, follow).await,
    }
}

/// `user@` if given, else the workspace's login user (as `msks ssh`).
async fn workspace_user(c: &Client, user: Option<&str>, ws: &str) -> Result<Option<String>> {
    if user.is_some() {
        return Ok(user.map(str::to_string));
    }
    let row = crate::call(c, hyper::Method::GET, &format!("/api/v1/workspaces/{ws}"), None).await?;
    Ok(crate::session::login_user(None, &row))
}

fn nonempty(p: &str) -> Result<()> {
    if p.is_empty() {
        bail!("an empty path (name it after the colon: workspace:/path)");
    }
    Ok(())
}

pub async fn put(c: &Client, user: Option<&str>, ws: &str, src: &str, dst: &str) -> Result<()> {
    nonempty(dst)?;
    let contents = src.ends_with('/') && src.len() > 1;
    let local: PathBuf = if contents { src.trim_end_matches('/').into() } else { src.into() };
    let local = if local.as_os_str().is_empty() { PathBuf::from("/") } else { local };
    std::fs::symlink_metadata(&local).with_context(|| format!("{src}: cannot read"))?;
    let mut args = vec!["--tar-put".to_string(), dst.to_string()];
    if dst.ends_with('/') {
        args.push("--slash".into());
    }
    if contents {
        args.push("--contents".into());
    }
    crate::session::wait_agent(c, ws, user).await?;
    let (tx, rx) = mpsc::channel(8);
    let packer = std::thread::spawn(move || msks_agent_proto::copy::pack(&local, contents, false, ChanWriter(tx)));
    let (code, err) = stream(c, ws, exec_for(user, args), Some(rx), None).await?;
    let packed = packer.join().map_err(|_| anyhow::anyhow!("the packer panicked"))?;
    if code != 0 {
        bail!("{}", if err.is_empty() { format!("the copy failed (exit {code})") } else { err });
    }
    packed.with_context(|| format!("{src}: cannot read"))
}

async fn get(c: &Client, user: Option<&str>, ws: &str, src: &str, dst: &str, follow: bool) -> Result<()> {
    nonempty(src)?;
    let contents = src.ends_with('/') && src.len() > 1;
    let remote = if contents { src.trim_end_matches('/') } else { src };
    let mut args = vec!["--tar-get".to_string(), remote.to_string()];
    if contents {
        args.push("--contents".into());
    }
    if follow {
        args.push("--follow".into());
    }
    let target = PathBuf::from(dst);
    let slash = dst.ends_with('/');
    crate::session::wait_agent(c, ws, user).await?;
    let (tx, rx) = mpsc::channel(8);
    let unpacker = std::thread::spawn(move || {
        msks_agent_proto::copy::unpack(Path::new(&target), slash, contents, ChanReader { rx, cur: Vec::new(), pos: 0 })
    });
    let res = stream(c, ws, exec_for(user, args), None, Some(tx.clone())).await;
    drop(tx);
    let unpacked = unpacker.join().map_err(|_| anyhow::anyhow!("the unpacker panicked"))?;
    let (code, err) = res?;
    if code != 0 {
        bail!("{}", if err.is_empty() { format!("the copy failed (exit {code})") } else { err });
    }
    unpacked.with_context(|| format!("{dst}: cannot write"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_specs() {
        assert_eq!(remote_spec("alpha:/dst"), Some((None, "alpha", "/dst")));
        assert_eq!(remote_spec("root@alpha:/x"), Some((Some("root"), "alpha", "/x")));
        assert_eq!(remote_spec("./a:b"), None);
        assert_eq!(remote_spec("/a:b"), None);
        assert_eq!(remote_spec("dir/a:b"), None);
        assert_eq!(remote_spec("-avz"), None);
        assert_eq!(remote_spec("file"), None);
    }
}
