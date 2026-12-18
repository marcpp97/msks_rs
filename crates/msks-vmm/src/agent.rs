//! Host side of the guest agent channel: cloud-hypervisor exposes the guest's
//! vsock as a unix socket; connecting means sending `CONNECT <port>\n` and
//! reading `OK <host_port>\n`, after which the stream is the guest's.

use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// The guest's vsock context id (only meaningful inside one VM's socket).
pub const GUEST_CID: u32 = 3;

pub async fn connect(socket: &Path, port: u32) -> std::io::Result<UnixStream> {
    let s = UnixStream::connect(socket).await.map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("guest agent not reachable (is the workspace running?): {e}"),
        )
    })?;
    let (rd, mut wr) = s.into_split();
    wr.write_all(format!("CONNECT {port}\n").as_bytes()).await?;
    // Read the answer a byte at a time through a BufReader that we then
    // unwrap: it must not swallow guest bytes that follow the line.
    let mut rd = BufReader::with_capacity(1, rd);
    let mut line = String::new();
    rd.read_line(&mut line).await?;
    if !line.starts_with("OK ") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("guest agent not reachable on vsock port {port} (still booting, or the image has no agent msks-guestd: check with `msks logs`): {}", line.trim()),
        ));
    }
    rd.into_inner().reunite(wr).map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn connect_handshakes_and_keeps_following_bytes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("v.sock");
        let l = UnixListener::bind(&p).unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = [0u8; 13];
            s.read_exact(&mut b).await.unwrap();
            assert_eq!(&b, b"CONNECT 1024\n");
            s.write_all(b"OK 55\nhello").await.unwrap();
        });
        let mut c = connect(&p, 1024).await.unwrap();
        let mut got = [0u8; 5];
        c.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn a_refusal_names_the_agent() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("v.sock");
        let l = UnixListener::bind(&p).unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut b = [0u8; 13];
            let _ = s.read_exact(&mut b).await;
            // CH closes the connection when nothing listens on that port.
        });
        let e = connect(&p, 1024).await.unwrap_err();
        assert!(e.to_string().contains("guest agent"), "{e}");
    }
}
