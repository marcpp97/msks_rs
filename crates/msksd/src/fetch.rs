//! Download an image archive for `POST /images` with an http(s) `source`:
//! streamed to a file (never held in memory), at most 5 redirects, a byte cap,
//! optional sha256 check. Goes through the upstream proxy when one is set.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_rustls::TlsConnector;

const MAX_REDIRECTS: usize = 5;

fn err(m: impl Into<String>) -> String {
    m.into()
}

/// Resolve a `Location` against the URL it came from.
fn resolve(base: &Uri, loc: &str) -> Result<Uri, String> {
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc
            .parse()
            .map_err(|e| err(format!("redirect {loc:?}: {e}")));
    }
    if loc.starts_with('/') {
        let scheme = base.scheme_str().unwrap_or("http");
        let auth = base.authority().map_or("", |a| a.as_str());
        return format!("{scheme}://{auth}{loc}")
            .parse()
            .map_err(|e| err(format!("redirect {loc:?}: {e}")));
    }
    Err(err(format!("redirect to {loc:?} is not supported")))
}

/// Download `url` into `dir`; returns the file. The caller removes it.
pub async fn download(
    url: &str,
    dir: &Path,
    max_bytes: u64,
    sha256: Option<&str>,
) -> Result<PathBuf, String> {
    let mut uri: Uri = url
        .parse()
        .map_err(|e| err(format!("bad URL {url:?}: {e}")))?;
    let tls = crate::interceptor::client_config(&[]);
    for _ in 0..=MAX_REDIRECTS {
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(err(format!("unsupported URL scheme in {uri}"))),
        };
        let host = uri
            .host()
            .ok_or_else(|| err("URL has no host"))?
            .to_string();
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let tcp = tokio::time::timeout(
            Duration::from_secs(20),
            crate::upstream::connect(&host, port),
        )
        .await
        .map_err(|_| err(format!("connect to {host}:{port} timed out")))?
        .map_err(|e| err(format!("connect to {host}:{port}: {e}")))?;
        let req = Request::builder()
            .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
            .header(
                hyper::header::HOST,
                uri.authority().map_or(host.as_str(), |a| a.as_str()),
            )
            .header(hyper::header::USER_AGENT, "msksd")
            .body(Empty::<Bytes>::new())
            .map_err(|e| err(e.to_string()))?;
        let resp = if https {
            let name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|e| err(format!("bad host {host:?}: {e}")))?;
            let t = TlsConnector::from(Arc::clone(&tls))
                .connect(name, tcp)
                .await
                .map_err(|e| err(format!("TLS to {host}: {e}")))?;
            send(t, req).await
        } else {
            send(tcp, req).await
        }
        .map_err(|e| err(format!("GET {uri}: {e}")))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(hyper::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| err(format!("{status} without Location")))?
                .to_string();
            uri = resolve(&uri, &loc)?;
            continue;
        }
        if !status.is_success() {
            return Err(err(format!("GET {uri}: {status}")));
        }
        if let Some(len) = resp
            .headers()
            .get(hyper::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            && len > max_bytes
        {
            return Err(err(format!(
                "the download is {len} bytes, over the {max_bytes} limit"
            )));
        }
        return save(resp.into_body(), dir, max_bytes, sha256).await;
    }
    Err(err("too many redirects"))
}

async fn send<S>(
    io: S,
    req: Request<Empty<Bytes>>,
) -> io::Result<hyper::Response<hyper::body::Incoming>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(io::Error::other)?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender.send_request(req).await.map_err(io::Error::other)
}

async fn save(
    mut body: hyper::body::Incoming,
    dir: &Path,
    max_bytes: u64,
    sha256: Option<&str>,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| err(format!("{}: {e}", dir.display())))?;
    let tmp = tempfile::Builder::new()
        .prefix("download-")
        .tempfile_in(dir)
        .map_err(|e| err(format!("{}: {e}", dir.display())))?;
    let (file, path) = tmp.keep().map_err(|e| err(e.to_string()))?;
    let result = async {
        let mut f = tokio::fs::File::from_std(file);
        let (mut total, mut h) = (0u64, Sha256::new());
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| err(format!("download: {e}")))?;
            if let Some(d) = frame.data_ref() {
                total += d.len() as u64;
                if total > max_bytes {
                    return Err(err(format!(
                        "the download passed the {max_bytes} byte limit"
                    )));
                }
                h.update(d);
                f.write_all(d)
                    .await
                    .map_err(|e| err(format!("write: {e}")))?;
            }
        }
        f.flush().await.map_err(|e| err(e.to_string()))?;
        if let Some(want) = sha256 {
            let got = h
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            if !got.eq_ignore_ascii_case(want.trim()) {
                return Err(err(format!("sha256 mismatch: got {got}, expected {want}")));
            }
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Serves: /a -> 302 /b, /b -> 200 "payload", /big -> 200 of 100 bytes, /nf -> 404.
    async fn server() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap();
                    let line = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let out: Vec<u8> = match path.as_str() {
                        "/a" => b"HTTP/1.1 302 Found\r\nLocation: /b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                        "/b" => b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload".to_vec(),
                        "/big" => {
                            let mut v = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n".to_vec();
                            v.extend(std::iter::repeat_n(b'x', 100));
                            v
                        }
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                    let _ = s.write_all(&out).await;
                });
            }
        });
        port
    }

    const SHA_PAYLOAD: &str = "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5";

    #[tokio::test]
    async fn follows_redirects_and_checks_the_hash() {
        let port = server().await;
        let d = tempfile::tempdir().unwrap();
        let p = download(
            &format!("http://127.0.0.1:{port}/a"),
            d.path(),
            1 << 20,
            Some(SHA_PAYLOAD),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"payload");
        let e = download(
            &format!("http://127.0.0.1:{port}/b"),
            d.path(),
            1 << 20,
            Some("00"),
        )
        .await
        .unwrap_err();
        assert!(e.contains("sha256 mismatch"), "{e}");
        // The failed download left nothing behind (only the good one remains).
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn refuses_errors_big_bodies_and_bad_schemes() {
        let port = server().await;
        let d = tempfile::tempdir().unwrap();
        let e = download(
            &format!("http://127.0.0.1:{port}/nf"),
            d.path(),
            1 << 20,
            None,
        )
        .await
        .unwrap_err();
        assert!(e.contains("404"), "{e}");
        let e = download(&format!("http://127.0.0.1:{port}/big"), d.path(), 50, None)
            .await
            .unwrap_err();
        assert!(e.contains("limit"), "{e}");
        let e = download("ftp://x/y", d.path(), 50, None).await.unwrap_err();
        assert!(e.contains("scheme"), "{e}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }
}
