//! The status watcher (the original's `server/watcher.py`): every
//! `event_poll_s` each workspace row's status is compared with what the VMM
//! says; a difference is written back and published as `workspace.status`.
//! One pass also runs at startup, before the API serves, so a daemon (or
//! host) restart never leaves dead VMs listed `running`.

use std::sync::Arc;
use std::time::Duration;

use msks_core::spec::VmStatus;
use msks_store::{Viewer, Workspace};
use serde_json::json;

use crate::api::{AppState, db};

/// The row status a VMM state stands for.
fn seam_status(s: &VmStatus) -> &'static str {
    match s {
        VmStatus::Absent => "absent",
        VmStatus::Starting => "starting",
        VmStatus::Running => "running",
        VmStatus::Paused => "paused",
        VmStatus::Stopped => "stopped",
        VmStatus::Unknown => "unknown",
    }
}

/// The status to write for a row, or `None` to leave it.
///
/// - A never-started row reads `created` while the VMM says absent or
///   stopped (the vm directory exists from create): steady, not a transition.
/// - A start or stop in flight in this process owns its row: the launch's
///   pre-socket window reads stopped, the graceful stop still reads running.
///   A daemon that died mid-start or mid-stop leaves no marker, so the next
///   daemon's scan settles that row by what the VMM says.
fn transition(row: &str, seam: &'static str, in_flight: bool) -> Option<&'static str> {
    if row == seam {
        return None;
    }
    if row == "created" && matches!(seam, "absent" | "stopped") {
        return None;
    }
    if in_flight
        && ((row == "starting" && matches!(seam, "absent" | "stopped"))
            || (row == "stopping" && seam == "running"))
    {
        return None;
    }
    Some(seam)
}

/// One reconcile-and-publish pass; returns the transitions written.
pub async fn scan_once(st: &Arc<AppState>) -> usize {
    let rows = match db(st, |s| s.list_workspaces(Viewer::Daemon)).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("status scan: listing workspaces failed: {}", e.detail());
            return 0;
        }
    };
    let mut n = 0;
    for w in rows {
        if scan_workspace(st, &w).await {
            n += 1;
        }
    }
    n
}

/// Reconcile one workspace; a failing one starves no other.
async fn scan_workspace(st: &Arc<AppState>, w: &Workspace) -> bool {
    // Rows of another host (shared state dir) are that host's daemon's.
    if w.host.as_deref().is_some_and(|h| h != st.host_name) {
        return false;
    }
    let info = match st.driver.info(&w.id).await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!("status probe failed for {}: {e}; continuing", w.id);
            return false;
        }
    };
    let busy = st.in_flight.lock().unwrap().contains(&w.id);
    let Some(status) = transition(&w.status, seam_status(&info.status), busy) else {
        return false;
    };
    let (id, s2) = (w.id.clone(), status.to_string());
    if let Err(e) = db(st, move |s| s.set_status(&id, &s2)).await {
        tracing::warn!("status scan: {} -> {status}: {}", w.id, e.detail());
        return false;
    }
    tracing::info!("workspace {}: {} -> {status} (VMM state)", w.id, w.status);
    // A VM gone under a running row: drop what a stop would have dropped
    // (its proxy listeners and consent holds live in this daemon).
    if matches!(w.status.as_str(), "running" | "stopping") && matches!(status, "stopped" | "absent") {
        crate::proxies::stop_workspace(st, w).await;
        st.consent.on_workspace_stop(&w.id);
    }
    st.hub.publish(
        "workspace.status",
        json!({"id": w.id, "status": status}),
        Some(w.owner_uid),
    );
    true
}

pub fn spawn(st: &Arc<AppState>) {
    let st = st.clone();
    let every = Duration::from_secs_f64(st.server.event_poll_s);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            scan_once(&st).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_vm_under_a_running_row_reads_stopped() {
        assert_eq!(transition("running", "stopped", false), Some("stopped"));
        assert_eq!(transition("running", "absent", false), Some("absent"));
    }

    #[test]
    fn equal_and_never_started_rows_are_left_alone() {
        assert_eq!(transition("running", "running", false), None);
        assert_eq!(transition("created", "stopped", false), None);
        assert_eq!(transition("created", "absent", false), None);
        assert_eq!(transition("created", "running", false), Some("running"));
    }

    #[test]
    fn a_start_or_stop_in_flight_owns_its_row() {
        assert_eq!(transition("starting", "stopped", true), None);
        assert_eq!(transition("starting", "absent", true), None);
        assert_eq!(transition("stopping", "running", true), None);
        // In flight but the VMM already finished: the row follows it.
        assert_eq!(transition("starting", "running", true), Some("running"));
        assert_eq!(transition("stopping", "stopped", true), Some("stopped"));
    }

    #[test]
    fn a_start_or_stop_left_by_a_dead_daemon_is_settled() {
        assert_eq!(transition("starting", "stopped", false), Some("stopped"));
        assert_eq!(transition("stopping", "running", false), Some("running"));
    }
}
