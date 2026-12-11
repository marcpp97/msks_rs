//! Is the guest using the balloon? (msks-rs extension.)
//!
//! With `MSKSD_BALLOON` the VM gets a virtio-balloon device with free-page
//! reporting, but memory only flows back to the host if the guest kernel binds
//! a driver to it (`virtio_balloon`). cloud-hypervisor answers
//! `GET vm.balloon-stats` with a 500 "feature was not negotiated" until a
//! driver has acked the device's features, and with 200 afterwards. The
//! daemon polls that after each boot, with a grace period so a guest that is
//! still booting never triggers a warning. No ssh, nothing inside the guest.

use crate::chapi::CloudHypervisorApi;
use msks_core::MicrovmError;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the daemon knows about the balloon of one running workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BalloonStatus {
    /// Not known yet (booting, or the check has not decided).
    Pending,
    /// The guest driver is bound: freed memory returns to the host.
    Active,
    /// The guest never bound a driver (no `virtio_balloon` in the image).
    NoDriver,
}

/// The warning shown to the operator for [`BalloonStatus::NoDriver`].
pub const NO_DRIVER_WARNING: &str = "the guest has not bound the virtio_balloon driver, so memory the guest frees does not return to the host (the host keeps the RSS of the guest's peak); \
the image needs the virtio_balloon kernel module (CONFIG_VIRTIO_BALLOON) loaded at boot, or set MSKSD_BALLOON=false to silence this";

/// How a `vm.balloon-stats` answer reads.
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    Bound,
    NotNegotiated,
    /// Anything else (old cloud-hypervisor without the route, VMM gone...):
    /// no conclusion, no warning.
    Unknown,
}

pub fn classify(r: &Result<Value, MicrovmError>) -> Probe {
    match r {
        Ok(_) => Probe::Bound,
        Err(MicrovmError::Api {
            status: 500,
            detail,
            ..
        }) if detail.to_ascii_lowercase().contains("not negotiated") => Probe::NotNegotiated,
        Err(_) => Probe::Unknown,
    }
}

/// Per-workspace balloon status, written by the watch tasks.
#[derive(Clone, Default)]
pub struct Registry {
    inner: Arc<Mutex<HashMap<String, (u64, BalloonStatus)>>>,
}

static GEN: AtomicU64 = AtomicU64::new(1);
/// Poll period before a verdict: a quarter of the grace, between 100 ms and 5 s.
/// After a `NoDriver` verdict it is 6x slower (a late module load clears it).
fn poll_period(grace: Duration) -> Duration {
    (grace / 4).clamp(Duration::from_millis(100), Duration::from_secs(5))
}

impl Registry {
    pub fn get(&self, id: &str) -> Option<BalloonStatus> {
        self.inner.lock().unwrap().get(id).map(|(_, s)| *s)
    }

    pub fn clear(&self, id: &str) {
        self.inner.lock().unwrap().remove(id);
    }

    fn set_if_current(&self, id: &str, epoch: u64, s: BalloonStatus) -> bool {
        let mut g = self.inner.lock().unwrap();
        match g.get_mut(id) {
            Some((cur, st)) if *cur == epoch => {
                *st = s;
                true
            }
            _ => false,
        }
    }

    /// Start watching a freshly booted VM (replaces any earlier watch of the id).
    pub fn watch(&self, id: &str, sock: PathBuf, request_timeout_s: f64, grace: Duration) {
        let epoch = GEN.fetch_add(1, Ordering::Relaxed);
        self.inner
            .lock()
            .unwrap()
            .insert(id.to_string(), (epoch, BalloonStatus::Pending));
        let (reg, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            let api = CloudHypervisorApi::new(&sock, request_timeout_s);
            let poll = poll_period(grace);
            let start = Instant::now();
            let mut verdict = BalloonStatus::Pending;
            loop {
                let wait = if verdict == BalloonStatus::NoDriver {
                    poll * 6
                } else {
                    poll
                };
                tokio::time::sleep(wait).await;
                if !sock.exists() {
                    return; // stopped
                }
                match classify(&api.balloon_stats().await) {
                    Probe::Bound => {
                        if verdict == BalloonStatus::NoDriver {
                            tracing::info!(
                                "workspace {id}: the guest bound virtio_balloon after all"
                            );
                        }
                        reg.set_if_current(&id, epoch, BalloonStatus::Active);
                        return;
                    }
                    Probe::NotNegotiated
                        if verdict != BalloonStatus::NoDriver && start.elapsed() >= grace =>
                    {
                        if !reg.set_if_current(&id, epoch, BalloonStatus::NoDriver) {
                            return;
                        }
                        verdict = BalloonStatus::NoDriver;
                        tracing::warn!("workspace {id}: {NO_DRIVER_WARNING}");
                    }
                    _ => {
                        if reg.get(&id).is_none() {
                            return;
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api(status: u16, detail: &str) -> Result<Value, MicrovmError> {
        Err(MicrovmError::Api {
            path: "p".into(),
            status,
            detail: detail.into(),
        })
    }

    #[test]
    fn classifies_cloud_hypervisor_answers() {
        assert_eq!(classify(&Ok(Value::Null)), Probe::Bound);
        let nn = r#"{"error":"Balloon statistics feature was not negotiated"}"#;
        assert_eq!(classify(&api(500, nn)), Probe::NotNegotiated);
        assert_eq!(classify(&api(404, "")), Probe::Unknown);
        assert_eq!(classify(&api(500, "something else")), Probe::Unknown);
        assert_eq!(classify(&api(409, nn)), Probe::Unknown);
        assert_eq!(classify(&Err(MicrovmError::failed("down"))), Probe::Unknown);
    }

    #[test]
    fn a_replaced_watch_cannot_write() {
        let r = Registry::default();
        r.inner
            .lock()
            .unwrap()
            .insert("a".into(), (2, BalloonStatus::Pending));
        assert!(!r.set_if_current("a", 1, BalloonStatus::NoDriver));
        assert_eq!(r.get("a"), Some(BalloonStatus::Pending));
        assert!(r.set_if_current("a", 2, BalloonStatus::Active));
        r.clear("a");
        assert_eq!(r.get("a"), None);
    }
}
