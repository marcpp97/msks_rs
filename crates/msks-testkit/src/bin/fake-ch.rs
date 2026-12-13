//! A fake cloud-hypervisor for tests: serves the REST routes the driver
//! uses on `--api-socket`, and an echo serial console when vm.create asks
//! for socket mode. `an `ignore-power` file beside the API socket makes it ignore the power
//! button (a guest that refuses to power off).

use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

struct State {
    state: &'static str,
    ignore_power: bool,
    stats_calls: u32,
    cfg: String,
}

/// The guest agent runs inside this process, and `msks cp` execs the agent
/// binary as `msks-guestd --tar-*`: this binary answers those too.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = msks_guestd::tar_main(&args) {
        std::process::exit(code);
    }
    if let Ok(me) = std::env::current_exe() {
        // SAFETY: still single-threaded, before the runtime starts.
        unsafe { std::env::set_var("MSKS_GUESTD_PATH", me) };
    }
    run();
}

#[tokio::main]
async fn run() {
    let args: Vec<String> = std::env::args().collect();
    let sock = args
        .iter()
        .position(|a| a == "--api-socket")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .expect("--api-socket required");
    let listener = UnixListener::bind(&sock).expect("bind api socket");
    let ignore_power = std::path::Path::new(&sock)
        .with_file_name("ignore-power")
        .exists();
    let st = Arc::new(Mutex::new(State {
        state: "Created",
        ignore_power,
        stats_calls: 0,
        cfg: String::new(),
    }));
    loop {
        let Ok((conn, _)) = listener.accept().await else {
            continue;
        };
        let st = st.clone();
        tokio::spawn(async move { serve(conn, st).await });
    }
}

async fn serve(mut conn: UnixStream, st: Arc<Mutex<State>>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let (head_end, len) = loop {
        let n = match conn.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..p]).to_lowercase();
            let len = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0usize);
            break (p + 4, len);
        }
    };
    while buf.len() < head_end + len {
        match conn.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let line = head.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let body = &buf[head_end..head_end + len];
    let (code, reply) = route(method, path, body, &st);
    let reason = if code == 200 {
        "OK"
    } else if code == 204 {
        "No Content"
    } else {
        "Error"
    };
    let resp = if code == 204 {
        "HTTP/1.1 204 No Content\r\nServer: Cloud Hypervisor API\r\nConnection: keep-alive\r\n\r\n"
            .to_string()
    } else {
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        )
    };
    let _ = conn.write_all(resp.as_bytes()).await;
    // Like the real server: keep the connection open after replying (and
    // send no Content-Length on 204), so a client that reads to EOF hangs.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
}

fn route(method: &str, path: &str, body: &[u8], st: &Arc<Mutex<State>>) -> (u16, String) {
    match (method, path) {
        ("PUT", "/api/v1/vm.create") => {
            st.lock().unwrap().cfg = String::from_utf8_lossy(body).into_owned();
            if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(body)
                && cfg["serial"]["mode"] == "Socket"
                && let Some(p) = cfg["serial"]["socket"].as_str()
            {
                spawn_console(p.to_string());
            }
            if let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(body)
                && let Some(p) = cfg["vsock"]["socket"].as_str()
            {
                spawn_vsock(p.to_string());
            }
            (204, String::new())
        }
        ("PUT", "/api/v1/vm.boot") => {
            st.lock().unwrap().state = "Running";
            (204, String::new())
        }
        ("GET", "/api/v1/vm.info") => {
            let s = st.lock().unwrap().state;
            (200, format!("{{\"state\":\"{s}\"}}"))
        }
        ("PUT", "/api/v1/vm.power-button") => {
            if !st.lock().unwrap().ignore_power {
                let st = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    st.lock().unwrap().state = "Shutdown";
                });
            }
            (204, String::new())
        }
        ("GET", "/api/v1/vm.balloon-stats") => {
            // FAKE_CH_BALLOON=nodriver: the guest never bound virtio_balloon;
            // late:<n>: it does after n calls; anything else: it did.
            let mode = std::env::var("FAKE_CH_BALLOON").unwrap_or_default();
            let n = {
                let mut g = st.lock().unwrap();
                g.stats_calls += 1;
                g.stats_calls
            };
            let late = mode
                .strip_prefix("late:")
                .and_then(|v| v.parse::<u32>().ok());
            if mode == "nodriver" || late.is_some_and(|l| n <= l) {
                (
                    500,
                    "{\"error\":\"Balloon statistics feature was not negotiated\"}".into(),
                )
            } else {
                (
                    200,
                    "{\"balloon_actual\":0,\"last_update\":0,\"stats\":{}}".into(),
                )
            }
        }
        ("PUT", "/api/v1/vm.pause") => {
            st.lock().unwrap().state = "Paused";
            (204, String::new())
        }
        ("PUT", "/api/v1/vm.resume") => {
            st.lock().unwrap().state = "Running";
            (204, String::new())
        }
        ("PUT", "/api/v1/vm.snapshot") => {
            let dir = dest_dir(body, "destination_url");
            let cfg = st.lock().unwrap().cfg.clone();
            let ok = !dir.is_empty()
                && std::fs::write(format!("{dir}/config.json"), cfg).is_ok()
                && std::fs::write(format!("{dir}/state.json"), "{}").is_ok()
                && std::fs::write(format!("{dir}/memory-ranges"), vec![0u8; 1 << 20]).is_ok();
            if ok {
                (204, String::new())
            } else {
                (500, "{\"error\":\"snapshot failed\"}".into())
            }
        }
        ("PUT", "/api/v1/vm.restore") => {
            let dir = dest_dir(body, "source_url");
            match std::fs::read_to_string(format!("{dir}/config.json")) {
                Ok(cfg) => {
                    if let Ok(c) = serde_json::from_str::<serde_json::Value>(&cfg)
                        && c["serial"]["mode"] == "Socket"
                        && let Some(p) = c["serial"]["socket"].as_str()
                    {
                        spawn_console(p.to_string());
                    }
                    if let Ok(c) = serde_json::from_str::<serde_json::Value>(&cfg)
                        && let Some(p) = c["vsock"]["socket"].as_str()
                    {
                        spawn_vsock(p.to_string());
                    }
                    let mut g = st.lock().unwrap();
                    g.cfg = cfg;
                    g.state = "Paused";
                    (204, String::new())
                }
                Err(_) => (500, "{\"error\":\"no snapshot\"}".into()),
            }
        }
        ("PUT", "/api/v1/vm.shutdown") => {
            st.lock().unwrap().state = "Shutdown";
            (204, String::new())
        }
        _ => (404, "{}".into()),
    }
}

fn dest_dir(body: &[u8], key: &str) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v[key]
                .as_str()
                .map(|u| u.trim_start_matches("file://").to_string())
        })
        .unwrap_or_default()
}

fn spawn_console(path: String) {
    let Ok(l) = UnixListener::bind(&path) else {
        return;
    };
    tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = l.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                let _ = c.write_all(b"fake-guest login: ").await;
                let mut b = [0u8; 1024];
                while let Ok(n) = c.read(&mut b).await {
                    if n == 0 || c.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

/// The guest's vsock as cloud-hypervisor exposes it (`CONNECT <port>\n` →
/// `OK <n>\n`), with the real guest agent serving each connection.
fn spawn_vsock(path: String) {
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, IntoRawFd};
    let _ = std::fs::remove_file(&path);
    let Ok(l) = std::os::unix::net::UnixListener::bind(&path) else {
        return;
    };
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut c = c;
                let mut line = Vec::new();
                let mut b = [0u8; 1];
                while c.read(&mut b).ok() == Some(1) && b[0] != b'\n' {
                    line.push(b[0]);
                }
                let want = format!("CONNECT {}", msks_agent_proto::AGENT_PORT);
                if line != want.as_bytes() {
                    return; // like CH: nothing listens on that port
                }
                if c.write_all(b"OK 1\n").is_err() {
                    return;
                }
                let f = unsafe { std::fs::File::from_raw_fd(c.into_raw_fd()) };
                let _ = msks_guestd::serve(f);
            });
        }
    });
}
