//! Optional upstream proxy for the daemon's own outbound connections (the
//! interceptor's upstream leg, the LLM proxy, image downloads). sbx "respects
//! the system proxy"; here it is explicit: `MSKSD_UPSTREAM_PROXY` is
//! `http://[user:pass@]host:port` (CONNECT) or `socks5://[user:pass@]host:port`,
//! and `MSKSD_UPSTREAM_NO_PROXY` a comma list of hosts, `.suffix`es, IPs or `*`
//! that go direct. Loopback always goes direct.

use std::io;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Http,
    Socks5,
}

#[derive(Debug, Clone, PartialEq)]
struct Proxy {
    kind: Kind,
    host: String,
    port: u16,
    auth: Option<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Upstream {
    proxy: Option<Proxy>,
    no_proxy: Vec<String>,
}

static GLOBAL: OnceLock<Upstream> = OnceLock::new();

/// Install the process-wide setting (once, at startup).
pub fn install(u: Upstream) {
    let _ = GLOBAL.set(u);
}

/// Whether an upstream proxy is installed.
pub fn is_set() -> bool {
    GLOBAL.get().is_some_and(Upstream::is_set)
}

/// Connect to `host:port` honouring the installed setting.
pub async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    match GLOBAL.get() {
        Some(u) => u.connect(host, port).await,
        None => TcpStream::connect((host, port)).await,
    }
}

fn parse_proxy(spec: &str) -> Result<Proxy, String> {
    let (kind, rest) = if let Some(r) = spec.strip_prefix("http://") {
        (Kind::Http, r)
    } else if let Some(r) = spec.strip_prefix("socks5://") {
        (Kind::Socks5, r)
    } else if let Some(r) = spec.strip_prefix("socks5h://") {
        (Kind::Socks5, r)
    } else {
        return Err(format!(
            "upstream proxy {spec:?}: use http://host:port or socks5://host:port"
        ));
    };
    let rest = rest.trim_end_matches('/');
    let (auth, hostport) = match rest.rsplit_once('@') {
        Some((a, h)) => {
            let (u, p) = a.split_once(':').unwrap_or((a, ""));
            (Some((u.to_string(), p.to_string())), h)
        }
        None => (None, rest),
    };
    let (host, port) = hostport
        .rsplit_once(':')
        .ok_or_else(|| format!("upstream proxy {spec:?}: no port"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| format!("upstream proxy {spec:?}: bad port"))?;
    if host.is_empty() {
        return Err(format!("upstream proxy {spec:?}: no host"));
    }
    Ok(Proxy {
        kind,
        host: host.into(),
        port,
        auth,
    })
}

impl Upstream {
    pub fn parse(spec: &str, no_proxy: &str) -> Result<Self, String> {
        let spec = spec.trim();
        Ok(Upstream {
            proxy: if spec.is_empty() {
                None
            } else {
                Some(parse_proxy(spec)?)
            },
            no_proxy: no_proxy
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }

    pub fn is_set(&self) -> bool {
        self.proxy.is_some()
    }

    fn direct(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        if h == "localhost" || h.starts_with("127.") || h == "::1" {
            return true;
        }
        self.no_proxy.iter().any(|p| {
            p == "*"
                || *p == h
                || p.strip_prefix('.')
                    .is_some_and(|s| h.ends_with(p.as_str()) || h == s)
        })
    }

    pub async fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let Some(p) = self.proxy.as_ref().filter(|_| !self.direct(host)) else {
            return TcpStream::connect((host, port)).await;
        };
        let mut s = tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect((p.host.as_str(), p.port)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect to the upstream proxy"))??;
        match p.kind {
            Kind::Http => http_connect(&mut s, p, host, port).await?,
            Kind::Socks5 => socks5(&mut s, p, host, port).await?,
        }
        Ok(s)
    }
}

fn host_for_authority(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

async fn http_connect(s: &mut TcpStream, p: &Proxy, host: &str, port: u16) -> io::Result<()> {
    let target = format!("{}:{port}", host_for_authority(host));
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some((u, pw)) = &p.auth {
        let t = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{pw}"));
        req.push_str(&format!("Proxy-Authorization: Basic {t}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await?;
    // Read the response head byte by byte so nothing of the tunnel is consumed.
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || s.read(&mut b).await? == 0 {
            return Err(io::Error::other("upstream proxy: bad CONNECT answer"));
        }
        head.push(b[0]);
    }
    let line = String::from_utf8_lossy(&head);
    let status = line.split_whitespace().nth(1).unwrap_or("");
    if status.starts_with('2') {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "upstream proxy refused CONNECT {target}: {}",
            line.lines().next().unwrap_or("")
        )))
    }
}

async fn socks5(s: &mut TcpStream, p: &Proxy, host: &str, port: u16) -> io::Result<()> {
    let bad = |m: &str| io::Error::other(format!("upstream socks5: {m}"));
    let methods: &[u8] = if p.auth.is_some() {
        &[0x00, 0x02]
    } else {
        &[0x00]
    };
    let mut hello = vec![0x05, methods.len() as u8];
    hello.extend_from_slice(methods);
    s.write_all(&hello).await?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await?;
    if r[0] != 0x05 {
        return Err(bad("not a socks5 server"));
    }
    match r[1] {
        0x00 => {}
        0x02 => {
            let (u, pw) = p.auth.as_ref().ok_or_else(|| bad("wants credentials"))?;
            if u.len() > 255 || pw.len() > 255 {
                return Err(bad("credentials too long"));
            }
            let mut a = vec![0x01, u.len() as u8];
            a.extend_from_slice(u.as_bytes());
            a.push(pw.len() as u8);
            a.extend_from_slice(pw.as_bytes());
            s.write_all(&a).await?;
            let mut ok = [0u8; 2];
            s.read_exact(&mut ok).await?;
            if ok[1] != 0 {
                return Err(bad("credentials refused"));
            }
        }
        _ => return Err(bad("no acceptable authentication method")),
    }
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&ip.octets());
    } else {
        if host.len() > 255 {
            return Err(bad("host name too long"));
        }
        req.push(0x03);
        req.push(host.len() as u8);
        req.extend_from_slice(host.as_bytes());
    }
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut h = [0u8; 4];
    s.read_exact(&mut h).await?;
    if h[1] != 0 {
        return Err(bad(&format!("connect refused (code {})", h[1])));
    }
    let skip = match h[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            l[0] as usize + 2
        }
        _ => return Err(bad("bad address type")),
    };
    let mut sink = vec![0u8; skip];
    s.read_exact(&mut sink).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_and_no_proxy() {
        assert!(Upstream::parse("", "").unwrap().proxy.is_none());
        let u =
            Upstream::parse("http://bob:pw@10.0.0.1:3128", "corp.example, .lan,10.1.1.1").unwrap();
        assert_eq!(
            u.proxy.as_ref().unwrap().auth,
            Some(("bob".into(), "pw".into()))
        );
        assert!(u.direct("localhost") && u.direct("127.0.0.1"));
        assert!(u.direct("corp.example") && u.direct("a.lan") && u.direct("10.1.1.1"));
        assert!(!u.direct("example.com") && !u.direct("notlan"));
        assert!(Upstream::parse("ftp://x:1", "").is_err());
        assert!(Upstream::parse("http://nohost", "").is_err());
        assert!(Upstream::parse("socks5://h:70000", "").is_err());
    }

    /// A one-shot proxy server: speaks `kind`, then echoes what it was asked.
    async fn fake_proxy(socks: bool) -> (u16, tokio::task::JoinHandle<String>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let seen;
            if socks {
                let mut g = [0u8; 3];
                s.read_exact(&mut g).await.unwrap();
                s.write_all(&[5, 0]).await.unwrap();
                let mut h = [0u8; 5];
                s.read_exact(&mut h).await.unwrap();
                let mut name = vec![0u8; h[4] as usize + 2];
                s.read_exact(&mut name).await.unwrap();
                let port = u16::from_be_bytes([name[name.len() - 2], name[name.len() - 1]]);
                seen = format!(
                    "{}:{port}",
                    String::from_utf8_lossy(&name[..name.len() - 2])
                );
                s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            } else {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    s.read_exact(&mut b).await.unwrap();
                    head.push(b[0]);
                }
                seen = String::from_utf8_lossy(&head).to_string();
                s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
            }
            s.write_all(b"tunnel").await.unwrap();
            seen
        });
        (port, h)
    }

    #[tokio::test]
    async fn http_connect_tunnels_with_auth() {
        let (port, seen) = fake_proxy(false).await;
        let u = Upstream::parse(&format!("http://bob:pw@127.0.0.1:{port}"), "").unwrap();
        let mut s = u.connect("example.com", 443).await.unwrap();
        let mut got = [0u8; 6];
        s.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"tunnel");
        let head = seen.await.unwrap();
        assert!(
            head.starts_with("CONNECT example.com:443 HTTP/1.1"),
            "{head}"
        );
        assert!(
            head.contains("Proxy-Authorization: Basic Ym9iOnB3"),
            "{head}"
        );
    }

    #[tokio::test]
    async fn socks5_asks_for_the_name() {
        let (port, seen) = fake_proxy(true).await;
        let u = Upstream::parse(&format!("socks5://127.0.0.1:{port}"), "").unwrap();
        let mut s = u.connect("example.com", 8443).await.unwrap();
        let mut got = [0u8; 6];
        s.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"tunnel");
        assert_eq!(seen.await.unwrap(), "example.com:8443");
    }

    #[tokio::test]
    async fn refused_connect_is_an_error() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = [0u8; 256];
            let _ = s.read(&mut b).await;
            s.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n")
                .await
                .unwrap();
        });
        let u = Upstream::parse(&format!("http://127.0.0.1:{port}"), "").unwrap();
        let e = u.connect("example.com", 443).await.unwrap_err();
        assert!(e.to_string().contains("403"), "{e}");
    }
}
