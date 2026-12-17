//! Websocket keepalive, what uvicorn gives the original on every websocket:
//! a ping every `interval`; a peer that sends nothing (a pong or any other
//! frame) within `timeout` of a ping is dead and its socket is dropped. A
//! peer gone without a FIN (suspended laptop, pulled cable) otherwise holds
//! its socket, and with it an egress decider registration, forever.

use std::time::Duration;

use msks_core::settings::ServerSettings;
use tokio::time::{Instant, Interval, MissedTickBehavior};

pub enum Beat {
    /// Send a ping now.
    Ping,
    /// The peer stayed silent past the timeout: drop the socket.
    Dead,
}

pub struct Keepalive {
    tick: Interval,
    timeout: Duration,
    /// When the unanswered ping went out.
    awaiting: Option<Instant>,
}

impl Keepalive {
    pub fn new(interval: Duration, timeout: Duration) -> Keepalive {
        let mut tick = tokio::time::interval_at(Instant::now() + interval, interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Keepalive {
            tick,
            timeout,
            awaiting: None,
        }
    }

    pub fn from_settings(s: &ServerSettings) -> Keepalive {
        Keepalive::new(
            Duration::from_secs_f64(s.ws_ping_interval_s),
            Duration::from_secs_f64(s.ws_ping_timeout_s),
        )
    }

    /// Any frame from the peer proves it alive.
    pub fn heard(&mut self) {
        self.awaiting = None;
    }

    /// Resolves when a ping is due or the peer timed out. Cancel-safe, for
    /// a `select!` arm.
    pub async fn beat(&mut self) -> Beat {
        match self.awaiting {
            Some(sent) => {
                tokio::time::sleep_until(sent + self.timeout).await;
                Beat::Dead
            }
            None => {
                self.tick.tick().await;
                self.awaiting = Some(Instant::now());
                Beat::Ping
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn silence_after_a_ping_is_death() {
        let mut k = Keepalive::new(MS, 2 * MS);
        let t0 = Instant::now();
        assert!(matches!(k.beat().await, Beat::Ping));
        assert!(t0.elapsed() >= MS);
        assert!(matches!(k.beat().await, Beat::Dead));
        assert!(t0.elapsed() >= 3 * MS);
    }

    #[tokio::test]
    async fn an_answer_keeps_it_pinging() {
        let mut k = Keepalive::new(MS, MS);
        for _ in 0..3 {
            assert!(matches!(k.beat().await, Beat::Ping));
            k.heard();
        }
    }
}
