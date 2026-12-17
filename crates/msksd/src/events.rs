//! The event hub and the `/api/v1/events` websocket (original: `events.py`,
//! `server/api/events.py`). Frames are `{"event": ..., "data": ...}` JSON
//! text. A frame that names an owner reaches that uid's subscribers and the
//! unscoped ones (root and the daemon's uid); the rest broadcast. Each
//! subscriber has a bounded queue that drops its oldest frame when full.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};

use crate::keepalive::{Beat, Keepalive};
use axum::response::Response;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::api::AppState;
use crate::auth::Caller;

const QUEUE_MAX: usize = 100;

struct Sub {
    viewer: Option<u32>,
    queue: Mutex<VecDeque<String>>,
    wake: Notify,
}

#[derive(Default)]
pub struct EventHub {
    subs: Mutex<Vec<Arc<Sub>>>,
}

/// A subscription; dropping it unsubscribes.
pub struct Subscription {
    hub: Arc<EventHub>,
    sub: Arc<Sub>,
}

impl EventHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `viewer` is `None` for an unscoped (bypassing) caller.
    pub fn subscribe(self: &Arc<Self>, viewer: Option<u32>) -> Subscription {
        let sub = Arc::new(Sub {
            viewer,
            queue: Mutex::new(VecDeque::new()),
            wake: Notify::new(),
        });
        self.subs.lock().unwrap().push(sub.clone());
        Subscription {
            hub: self.clone(),
            sub,
        }
    }

    #[cfg(test)]
    pub fn subscriber_count(&self) -> usize {
        self.subs.lock().unwrap().len()
    }

    /// Deliver one frame; the journal line is the whole frame, written
    /// whether or not anyone listens.
    pub fn publish(&self, event: &str, data: Value, owner: Option<u32>) {
        let payload = json!({"event": event, "data": data}).to_string();
        tracing::info!("{payload}");
        for s in self.subs.lock().unwrap().iter() {
            if owner.is_none() || s.viewer.is_none() || s.viewer == owner {
                let mut q = s.queue.lock().unwrap();
                if q.len() >= QUEUE_MAX {
                    q.pop_front();
                }
                q.push_back(payload.clone());
                drop(q);
                s.wake.notify_one();
            }
        }
    }
}

impl Subscription {
    /// The next frame, waiting for one.
    pub async fn next(&self) -> String {
        loop {
            if let Some(p) = self.sub.queue.lock().unwrap().pop_front() {
                return p;
            }
            self.sub.wake.notified().await;
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub
            .subs
            .lock()
            .unwrap()
            .retain(|s| !Arc::ptr_eq(s, &self.sub));
    }
}

/// `GET /api/v1/events`. A bad credential accepts bare and closes 4401,
/// the code clients key their refused handling on.
pub async fn events_ws(
    State(st): State<Arc<AppState>>,
    caller: Result<Caller, crate::api::ApiError>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.on_upgrade(move |socket| async move {
        match caller {
            Ok(c) => serve(st, c, socket).await,
            Err(_) => close_with(socket, 4401, "unauthorized").await,
        }
    })
}

pub(crate) async fn close_with(mut socket: WebSocket, code: u16, reason: &str) {
    let reason: String = reason.chars().take(100).collect();
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn serve(st: Arc<AppState>, caller: Caller, mut socket: WebSocket) {
    let bypass = caller.0 == 0 || caller.0 == msks_store::daemon_uid();
    let sub = st.hub.subscribe((!bypass).then_some(caller.0));
    let client = st.consent.new_client();
    st.secrets.plain.operator_connected();
    let mut ka = Keepalive::from_settings(&st.server);
    loop {
        tokio::select! {
            frame = sub.next() => {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => {
                ka.heard();
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Text(t))) => {
                        register_decider(&st, &caller, client, &mut socket, t.as_str()).await;
                    }
                    Some(Ok(_)) => {}
                }
            }
            beat = ka.beat() => match beat {
                Beat::Ping => {
                    if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                // Gone without a FIN: drop it so its decider registration goes.
                Beat::Dead => break,
            },
        }
    }
    st.consent.deregister(client);
    st.secrets.plain.operator_disconnected();
}

/// `{"type": "egress.decider", "workspace": "<id or name>"}`: this socket now
/// decides for the workspace; it gets the rules view and the live holds first.
async fn register_decider(
    st: &Arc<AppState>,
    caller: &Caller,
    client: u64,
    socket: &mut WebSocket,
    text: &str,
) {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if v["type"] != "egress.decider" {
        return;
    }
    let Some(reference) = v["workspace"].as_str() else {
        return;
    };
    let (store, r, viewer) = (st.store.clone(), reference.to_string(), caller.viewer());
    let found = tokio::task::spawn_blocking(move || store.resolve(&r, viewer)).await;
    let send = |event: &str, data: Value| {
        Message::Text(json!({"event": event, "data": data}).to_string().into())
    };
    // As the original: a name more than one owner holds is refused with the
    // ambiguity and its by-id remedy, anything else unfound reads unknown.
    let w = match found {
        Ok(Ok(Some(w))) => w,
        other => {
            let reason = match other {
                Ok(Err(e @ msks_store::StoreError::Ambiguous(..))) => e.to_string(),
                _ => "unknown workspace".to_string(),
            };
            let _ = socket
                .send(send("egress.decider_rejected", json!({"reason": reason})))
                .await;
            return;
        }
    };
    st.consent.register_decider(client, &w.id);
    if let Some(rules) = st.consent.rules_frame(&w.id) {
        let _ = socket.send(send("egress.rules", rules)).await;
    }
    for pending in st.consent.snapshot(&w.id) {
        let _ = socket.send(send("egress.request", pending)).await;
    }
    replay_secret_audit(st, socket, &w.id).await;
}

/// The newest rows the audit table contributes to a decider's screen at connect.
const SECRET_REPLAY_LIMIT: i64 = 100;

/// One audit row as a `secret.*` frame's data (original `audit_frame`).
fn audit_frame(row: &Value) -> Value {
    let ws = row["workspaces"].clone();
    let first = ws
        .as_array()
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(json!("*"));
    let ts = row["created_at"]
        .as_str()
        .and_then(|t| {
            // Stored as naive UTC (the sqlite round-trip); an offset converts.
            chrono::DateTime::parse_from_rfc3339(t)
                .map(|d| d.timestamp_millis())
                .ok()
                .or_else(|| {
                    chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f")
                        .ok()
                        .map(|n| n.and_utc().timestamp_millis())
                })
        })
        .map(|ms| ms as f64 / 1000.0)
        .unwrap_or(0.0);
    let mut data = json!({
        "audit_id": row["id"], "workspace_id": first, "workspaces": ws,
        "name": row["name"], "ts": ts,
    });
    if row["kind"] == "mint" {
        data["dests"] = row["dests"].clone();
    }
    data
}

/// The recorded placeholder lifecycle for the workspace, oldest first, as
/// `secret.*` frames: the decider opens on mints, revokes, expiries and
/// unlocks instead of an empty tail. Best effort: a read failure is logged.
async fn replay_secret_audit(st: &Arc<AppState>, socket: &mut WebSocket, ws: &str) {
    let (store, id) = (st.store.clone(), ws.to_string());
    let rows =
        tokio::task::spawn_blocking(move || store.list_workspace_audit(&id, SECRET_REPLAY_LIMIT))
            .await;
    let rows = match rows {
        Ok(Ok(r)) => r,
        other => {
            tracing::warn!("secret-audit replay for {ws} failed: {other:?}");
            return;
        }
    };
    for row in &rows {
        let ev = format!("secret.{}", row["kind"].as_str().unwrap_or(""));
        let m = json!({"event": ev, "data": audit_frame(row)}).to_string();
        let _ = socket.send(Message::Text(m.into())).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_frame_shapes() {
        let mint = json!({"id": 7, "kind": "mint", "workspaces": ["w1"], "name": "K",
            "dests": ["a.com"], "created_at": "2026-01-01T00:00:10+00:00"});
        let f = audit_frame(&mint);
        assert_eq!(f["workspace_id"], "w1");
        assert_eq!(f["dests"][0], "a.com");
        assert_eq!(f["ts"], 1767225610.0);
        let rev = json!({"id": 8, "kind": "revoke", "workspaces": [], "name": "K",
            "dests": [], "created_at": "2026-01-01T00:00:10"});
        let f = audit_frame(&rev);
        assert_eq!(f["ts"], 1767225610.0);
        assert_eq!(f["workspace_id"], "*");
        assert!(f.get("dests").is_none());
    }

    #[tokio::test]
    async fn owner_scoping_and_drop_oldest() {
        let hub = EventHub::new();
        let all = hub.subscribe(None);
        let a = hub.subscribe(Some(1000));
        let b = hub.subscribe(Some(2000));
        hub.publish("x", json!({}), Some(1000));
        hub.publish("y", json!({}), None);
        assert!(all.next().await.contains("\"x\""));
        assert!(all.next().await.contains("\"y\""));
        assert!(a.next().await.contains("\"x\""));
        assert!(b.next().await.contains("\"y\""), "b never saw x");
        for i in 0..(QUEUE_MAX + 5) {
            hub.publish("n", json!({"i": i}), None);
        }
        let first = a.next().await;
        assert!(first.contains("\"i\":5}"), "oldest dropped: {first}");
        assert_eq!(hub.subscriber_count(), 3);
        drop(b);
        assert_eq!(hub.subscriber_count(), 2);
    }
}
