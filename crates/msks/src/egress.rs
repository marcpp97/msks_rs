//! `msks egress`: the consent rules, the posture switch, the request trail
//! and a decider (original: `client/egress.py`).

use anyhow::{Result, bail};
use clap::Subcommand;
use futures_util::{SinkExt, StreamExt};
use hyper::Method;
use serde_json::{Value, json};
use std::collections::VecDeque;

use futures_util::Stream;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader, Lines};
use tokio_tungstenite::tungstenite::Message;

use crate::call;
use crate::client::Client;

#[derive(Subcommand)]
pub enum EgressCmd {
    /// The workspace's mode, allow list and in-effect verdicts.
    Show { workspace: String },
    /// Add hosts to the allow-list (keeps the rest): `msks egress allow WS
    /// host [host…]`; `*.example.com` covers subdomains, `host:port` one port.
    Allow {
        workspace: String,
        #[arg(required = true)]
        hosts: Vec<String>,
    },
    /// Switch the egress posture: allow, static or interactive.
    Mode {
        workspace: String,
        mode: String,
        /// An allow-list entry (repeatable). Omit to keep the current list.
        #[arg(long = "allow")]
        allow: Vec<String>,
        /// Replace the list with an empty one.
        #[arg(long, conflicts_with = "allow")]
        clear_allow: bool,
        /// Switch to static even though nothing would be allowed.
        #[arg(long)]
        confirm_empty: bool,
    },
    /// The request trail, newest first.
    Ls {
        workspace: String,
        #[arg(long)]
        decision: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Decide one held request.
    Decide {
        workspace: String,
        request: String,
        /// `allow` or `deny`.
        decision: String,
        #[arg(long, default_value = "tilrestart")]
        duration: String,
    },
    /// Revoke an in-effect verdict.
    Revoke { workspace: String, request: String },
    /// Act as the workspace's decider: print held requests and answer them
    /// (y allow, n deny, o once, 5m, 15m, f forever, x deny once).
    Watch {
        workspace: String,
        /// Answer every request the same way instead of asking.
        #[arg(long, value_parser = ["allow", "deny"])]
        auto: Option<String>,
        #[arg(long, default_value = "tilrestart")]
        duration: String,
        /// Stop after answering this many requests.
        #[arg(long)]
        count: Option<usize>,
    },
}

fn path(w: &str, tail: &str) -> String {
    format!("/api/v1/workspaces/{w}/egress{tail}")
}

/// Add `hosts` to a workspace's allow-list and keep its mode.
pub async fn allow_hosts(c: &Client, workspace: &str, hosts: &[String]) -> Result<Value> {
    let cur = call(c, Method::GET, &path(workspace, ""), None).await?;
    let mode = cur["mode"].as_str().unwrap_or("allow").to_string();
    let mut list: Vec<String> = cur["allow_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    for h in hosts {
        if !list.contains(h) {
            list.push(h.clone());
        }
    }
    if mode == "allow" {
        eprintln!("note: {workspace} is open (mode allow); the list applies after `msks egress mode {workspace} static`");
    }
    call(c, Method::PUT, &path(workspace, "/policy"), Some(json!({"mode": mode, "allow_list": list}))).await
}

pub async fn run(c: &Client, cmd: EgressCmd) -> Result<()> {
    let out = match cmd {
        EgressCmd::Allow { workspace, hosts } => allow_hosts(c, &workspace, &hosts).await?,
        EgressCmd::Show { workspace } => call(c, Method::GET, &path(&workspace, ""), None).await?,
        EgressCmd::Mode {
            workspace,
            mode,
            allow,
            clear_allow,
            confirm_empty,
        } => {
            let mut body = json!({"mode": mode, "confirm_empty": confirm_empty});
            if clear_allow {
                body["allow_list"] = json!([]);
            } else if !allow.is_empty() {
                body["allow_list"] = json!(allow);
            }
            call(c, Method::PUT, &path(&workspace, "/policy"), Some(body)).await?
        }
        EgressCmd::Ls {
            workspace,
            decision,
            limit,
        } => {
            let mut p = path(&workspace, &format!("/requests?limit={limit}"));
            if let Some(d) = decision {
                p.push_str(&format!("&decision={d}"));
            }
            call(c, Method::GET, &p, None).await?
        }
        EgressCmd::Decide {
            workspace,
            request,
            decision,
            duration,
        } => {
            call(
                c,
                Method::POST,
                &path(&workspace, &format!("/requests/{request}")),
                Some(json!({"decision": decision, "duration": duration})),
            )
            .await?
        }
        EgressCmd::Revoke { workspace, request } => {
            call(
                c,
                Method::DELETE,
                &path(&workspace, &format!("/requests/{request}")),
                None,
            )
            .await?
        }
        EgressCmd::Watch {
            workspace,
            auto,
            duration,
            count,
        } => return watch(c, &workspace, auto, &duration, count).await,
    };
    crate::tabular::print(&out, crate::as_json())?;
    Ok(())
}

/// A prompt answer as `(decision, duration)`.
fn answer(line: &str, default: &str) -> Option<(&'static str, String)> {
    Some(match line.trim() {
        "y" | "yes" | "" => ("allow", default.to_string()),
        "n" | "no" => ("deny", default.to_string()),
        "o" => ("allow", "once".into()),
        "x" => ("deny", "once".into()),
        "5m" => ("allow", "5m".into()),
        "15m" => ("allow", "15m".into()),
        "f" => ("allow", "forever".into()),
        _ => return None,
    })
}

/// The next prompt answer, reading the socket meanwhile: the daemon pings
/// every 20 s and drops a decider that stops answering, and tungstenite
/// answers a ping only while the stream is read. Frames that arrive while
/// the prompt waits are kept in `backlog`. `None`: stdin or the socket ended.
async fn next_line<R, S, E>(
    stdin: &mut Lines<R>,
    sock: &mut S,
    backlog: &mut VecDeque<Message>,
) -> Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
    S: Stream<Item = std::result::Result<Message, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    loop {
        tokio::select! {
            line = stdin.next_line() => return Ok(line?),
            m = sock.next() => match m {
                Some(m) => backlog.push_back(m?),
                None => return Ok(None),
            },
        }
    }
}

async fn watch(
    c: &Client,
    workspace: &str,
    auto: Option<String>,
    duration: &str,
    count: Option<usize>,
) -> Result<()> {
    let mut sock = c.websocket("/api/v1/events").await?;
    let hello = json!({"type": "egress.decider", "workspace": workspace});
    sock.send(Message::Text(hello.to_string().into())).await?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut answered = 0usize;
    let mut backlog = VecDeque::new();
    loop {
        let m = match backlog.pop_front() {
            Some(m) => m,
            None => match sock.next().await {
                Some(m) => m?,
                None => break,
            },
        };
        let Message::Text(t) = m else { continue };
        let Ok(frame) = serde_json::from_str::<Value>(&t) else {
            continue;
        };
        let data = &frame["data"];
        match frame["event"].as_str() {
            Some("egress.decider_rejected") => {
                bail!(
                    "not accepted as a decider: {}",
                    data["reason"].as_str().unwrap_or("?")
                )
            }
            Some("egress.request") => {
                let r = &data["request"];
                let (id, host, port) = (
                    r["id"].as_str().unwrap_or_default(),
                    r["dest_host"].as_str().unwrap_or_default(),
                    r["dest_port"].as_u64().unwrap_or(0),
                );
                let (decision, dur) = match &auto {
                    Some(a) => (a.as_str(), duration.to_string()),
                    None => loop {
                        eprint!("{host}:{port} wants out [y/n/o/5m/15m/f/x]? ");
                        let Some(line) = next_line(&mut stdin, &mut sock, &mut backlog).await? else {
                            return Ok(());
                        };
                        if let Some((d, u)) = answer(&line, duration) {
                            break (d, u);
                        }
                    },
                };
                let p = path(workspace, &format!("/requests/{id}"));
                match call(
                    c,
                    Method::POST,
                    &p,
                    Some(json!({"decision": decision, "duration": dur})),
                )
                .await
                {
                    Ok(v) => println!("{}", v),
                    Err(e) => eprintln!("msks: {e:#}"),
                }
                answered += 1;
                if count.is_some_and(|n| answered >= n) {
                    return Ok(());
                }
            }
            Some("egress.resolved") => println!("{}", frame),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// While the prompt waits, frames keep being read (and kept), so the
    /// stream is polled and pings get their pongs.
    #[tokio::test]
    async fn the_prompt_keeps_reading_the_socket() {
        use futures_util::stream;
        type Item = std::result::Result<Message, std::io::Error>;
        let frames: Vec<Item> = vec![
            Ok(Message::Ping(Vec::new().into())),
            Ok(Message::Text("later".into())),
        ];
        // Two frames, then a socket that stays open.
        let mut sock = stream::iter(frames).chain(stream::pending());
        let (mut w, r) = tokio::io::duplex(64);
        let mut stdin = BufReader::new(r).lines();
        let mut backlog = VecDeque::new();
        let typist = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            tokio::io::AsyncWriteExt::write_all(&mut w, b"y\n").await.unwrap();
            w
        });
        let line = next_line(&mut stdin, &mut sock, &mut backlog).await.unwrap();
        assert_eq!(line.as_deref(), Some("y"));
        assert_eq!(backlog.len(), 2, "{backlog:?}");
        assert!(matches!(backlog[1], Message::Text(_)));
        let _w = typist.await.unwrap();
        // A socket that closes ends the prompt.
        let mut closed = stream::empty::<Item>();
        assert!(next_line(&mut stdin, &mut closed, &mut backlog).await.unwrap().is_none());
    }

    #[test]
    fn prompt_answers() {
        assert_eq!(
            answer("y", "tilrestart"),
            Some(("allow", "tilrestart".into()))
        );
        assert_eq!(answer("x", "tilrestart"), Some(("deny", "once".into())));
        assert_eq!(answer("f", "5m"), Some(("allow", "forever".into())));
        assert!(answer("huh", "5m").is_none());
    }
}
