//! The serial console pump.
//!
//! cloud-hypervisor's serial socket takes one client and drops everything the
//! guest prints while nobody is connected, so a `msks console` opened after
//! the boot saw nothing. The daemon keeps its own connection from before the
//! boot: it appends the output to `console.log` (the last 256 KiB), and
//! serves clients on a second socket (`con.sock`), replaying the tail of the
//! log first. Any number of clients may attach; their input goes to the guest.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

/// Log size that triggers a rewrite, and what a rewrite keeps.
const LOG_MAX: usize = 512 << 10;
const LOG_KEEP: usize = 256 << 10;
/// How much of the log a new client gets replayed.
const REPLAY: usize = 64 << 10;

/// Append `data`, trimming the file to its last `LOG_KEEP` bytes when it
/// grows past `LOG_MAX`.
fn append_log(path: &Path, size: &mut usize, data: &[u8]) {
    use std::io::Write;
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    if f.write_all(data).is_err() {
        return;
    }
    *size += data.len();
    if *size > LOG_MAX
        && let Ok(all) = std::fs::read(path)
    {
        let tail = &all[all.len().saturating_sub(LOG_KEEP)..];
        if std::fs::write(path, tail).is_ok() {
            *size = tail.len();
        }
    }
}

/// The last `limit` bytes of the log (empty when there is none).
pub fn tail(path: &Path, limit: usize) -> Vec<u8> {
    let data = std::fs::read(path).unwrap_or_default();
    data[data.len().saturating_sub(limit)..].to_vec()
}

/// Run the pump: connect to the VMM's serial socket (it appears a moment
/// after the VMM starts), log what the guest prints, serve `front`.
/// Returns when the serial socket closes (the VM is gone) or never appears.
pub async fn pump(serial: PathBuf, front: PathBuf, log: PathBuf) {
    let _ = std::fs::remove_file(&front);
    let _ = std::fs::remove_file(&log);
    let Ok(listener) = UnixListener::bind(&front) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let stream = loop {
        match UnixStream::connect(&serial).await {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(_) => return,
        }
    };
    let (mut rd, mut wr) = stream.into_split();
    let (out_tx, _) = broadcast::channel::<Vec<u8>>(256);
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    // Client input -> guest.
    let writer = tokio::spawn(async move {
        while let Some(b) = in_rx.recv().await {
            if wr.write_all(&b).await.is_err() {
                break;
            }
        }
    });
    let accept_tx = out_tx.clone();
    let accept_log = log.clone();
    let acceptor = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            // Subscribe before reading the log so nothing falls in the gap
            // (a line may then show twice, never be lost).
            let mut sub = accept_tx.subscribe();
            let replay = tail(&accept_log, REPLAY);
            let in_tx = in_tx.clone();
            tokio::spawn(async move {
                let (mut crd, mut cwr) = client.into_split();
                if !replay.is_empty() && cwr.write_all(&replay).await.is_err() {
                    return;
                }
                let down = async {
                    while let Ok(b) = sub.recv().await {
                        if cwr.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                };
                let up = async {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = crd.read(&mut buf).await {
                        if n == 0 || in_tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                };
                tokio::select! { _ = down => {}, _ = up => {} }
            });
        }
    });
    let mut size = 0usize;
    let mut buf = [0u8; 4096];
    while let Ok(n) = rd.read(&mut buf).await {
        if n == 0 {
            break;
        }
        append_log(&log, &mut size, &buf[..n]);
        let _ = out_tx.send(buf[..n].to_vec());
    }
    acceptor.abort();
    writer.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_is_trimmed_to_its_tail() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("console.log");
        let mut size = 0;
        let chunk = vec![b'a'; 100 << 10];
        for _ in 0..6 {
            append_log(&p, &mut size, &chunk);
        }
        append_log(&p, &mut size, b"END");
        let len = std::fs::metadata(&p).unwrap().len() as usize;
        assert!(len <= LOG_MAX, "{len}");
        assert!(tail(&p, 3) == b"END");
        assert_eq!(tail(&d.path().join("none"), 10), Vec::<u8>::new());
    }

    #[tokio::test]
    async fn late_clients_see_the_boot_output_and_can_type() {
        let d = tempfile::tempdir().unwrap();
        let (serial, front, log) = (
            d.path().join("s.sock"),
            d.path().join("c.sock"),
            d.path().join("c.log"),
        );
        let l = UnixListener::bind(&serial).unwrap();
        let guest = tokio::spawn(async move {
            let (mut g, _) = l.accept().await.unwrap();
            g.write_all(b"booting...\n").await.unwrap();
            let mut b = [0u8; 16];
            let n = g.read(&mut b).await.unwrap();
            g.write_all(&b[..n]).await.unwrap(); // echo
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let p = tokio::spawn(pump(serial, front.clone(), log));
        tokio::time::sleep(Duration::from_millis(200)).await; // the boot is over, nobody attached
        let mut c = UnixStream::connect(&front).await.unwrap();
        let mut b = [0u8; 64];
        let n = c.read(&mut b).await.unwrap();
        assert_eq!(&b[..n], b"booting...\n");
        c.write_all(b"hi").await.unwrap();
        let n = c.read(&mut b).await.unwrap();
        assert_eq!(&b[..n], b"hi");
        guest.await.unwrap();
        let _ = p.await;
    }
}
