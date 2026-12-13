//! `msks forward`: raw bytes between stdio (or a local listener) and a guest
//! TCP port over the daemon's forward websocket.

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

use crate::client::Client;

/// Pump one websocket against a byte stream until either side ends.
/// A daemon close with 45xx/44xx is an error naming its reason.
async fn pump<R, W>(c: &Client, path: &str, mut rd: R, mut wr: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let ws = c.websocket(path).await?;
    let (mut tx, mut rx) = ws.split();
    let up = async {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = rd.read(&mut buf).await?;
            if n == 0 {
                let _ = tx.send(Message::Close(None)).await;
                return anyhow::Ok(());
            }
            tx.send(Message::Binary(buf[..n].to_vec().into())).await?;
        }
    };
    let down = async {
        while let Some(m) = rx.next().await {
            match m? {
                Message::Binary(b) => wr.write_all(&b).await?,
                Message::Text(t) => wr.write_all(t.as_bytes()).await?,
                Message::Close(f) => {
                    if let Some(f) = f {
                        let code = u16::from(f.code);
                        if code >= 4000 {
                            bail!("forward refused ({code}): {}", f.reason);
                        }
                    }
                    break;
                }
                _ => {}
            }
            wr.flush().await?;
        }
        anyhow::Ok(())
    };
    tokio::pin!(up, down);
    // The guest closing ends the session; our stdin EOF alone does not cut
    // the guest's remaining output short, so wait for `down` after `up`.
    tokio::select! {
        r = &mut down => r,
        r = &mut up => { r?; down.await }
    }
}

pub async fn run(c: Client, path: String, listen: Option<String>) -> Result<()> {
    let Some(spec) = listen else {
        return pump(&c, &path, tokio::io::stdin(), tokio::io::stdout()).await;
    };
    let addr = if spec.contains(':') {
        spec
    } else {
        format!("127.0.0.1:{spec}")
    };
    let l = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    eprintln!("forwarding {addr} -> {path}");
    let c = Arc::new(c);
    loop {
        let (s, _) = l.accept().await?;
        let (c, path) = (c.clone(), path.clone());
        tokio::spawn(async move {
            let (r, w) = s.into_split();
            if let Err(e) = pump(&c, &path, r, w).await {
                eprintln!("msks: forward: {e:#}");
            }
        });
    }
}

/// Interactive console: stdin in raw mode, escape `Ctrl-]` then `q`.
pub async fn console(c: Client, path: String) -> Result<()> {
    let raw = RawTty::enter();
    let (mut tx, mut rx) = c.websocket(&path).await?.split();
    let mut out = tokio::io::stdout();
    let mut inp = tokio::io::stdin();
    let up = async {
        let mut buf = [0u8; 1024];
        let mut armed = false;
        loop {
            let n = inp.read(&mut buf).await?;
            if n == 0 {
                return anyhow::Ok(());
            }
            let mut send = Vec::with_capacity(n);
            for &b in &buf[..n] {
                if armed {
                    armed = false;
                    if b == b'q' {
                        return Ok(());
                    }
                    send.push(0x1d);
                }
                if b == 0x1d {
                    armed = true;
                } else {
                    send.push(b);
                }
            }
            if !send.is_empty() {
                tx.send(Message::Binary(send.into())).await?;
            }
        }
    };
    let down = async {
        while let Some(m) = rx.next().await {
            match m? {
                Message::Binary(b) => {
                    out.write_all(&b).await?;
                    out.flush().await?;
                }
                Message::Close(Some(f)) if u16::from(f.code) >= 4000 => {
                    bail!("console refused ({}): {}", u16::from(f.code), f.reason)
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    let r = tokio::select! { r = up => r, r = down => r };
    drop(raw);
    r
}

/// Puts the terminal on stdin in raw mode (no echo) and restores it on drop.
/// Nothing happens when stdin is not a terminal.
pub(crate) struct RawTty(Option<libc::termios>);

impl RawTty {
    pub(crate) fn enter() -> Self {
        // SAFETY: termios calls on fd 0 with a zeroed, correctly sized struct.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return RawTty(None);
            }
            let saved = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            RawTty(Some(saved))
        }
    }
}

impl Drop for RawTty {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            // SAFETY: restores what `enter` read from the same descriptor.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
        }
    }
}

/// Rows and columns of the terminal on stdin, if it is one.
pub(crate) fn terminal_size() -> Option<(u16, u16)> {
    // SAFETY: TIOCGWINSZ fills a winsize.
    let ws = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        (libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) == 0).then_some(ws)
    }?;
    (ws.ws_row > 0 && ws.ws_col > 0).then_some((ws.ws_row, ws.ws_col))
}

