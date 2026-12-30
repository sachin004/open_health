//! The live heart-rate stream over any [`Transport`]: the one implementation the
//! desktop dashboard (btleplug) and the phones (CoreBluetooth / Android BLE via
//! `oura-core`) all run. Enabled with the `live` feature.
//!
//! Guarantees:
//! * **No database writes.** Beats go to the callback and the in-memory tracker only.
//! * **Guaranteed teardown.** Whether the stream ends by deadline, cancellation or a
//!   dropped link, the loop *breaks* (it is never dropped mid-flight by an outer
//!   `select!`) and then switches the live subscription off and restores the ring's
//!   previous `DAYTIME_HR` mode, so the ring never stays in its battery-hungry
//!   live mode.

use std::future::Future;
use std::time::{Duration, Instant};

use anyhow::Result;
use oura_link::transport::Transport;
use oura_link::OuraClient;
use oura_protocol::protocol::{self, feature, feature_mode, subscription_mode};
use tokio::sync::broadcast::error::RecvError;

use crate::biofeedback::{
    parse_live_hr_frame, LiveBeatSnapshot, LiveHrvTracker, LiveSessionSummary,
};

/// Ring 4 drops back out of live mode after ~20 s unless the request is repeated.
pub const KEEPALIVE_EVERY: Duration = Duration::from_secs(15);
/// No beat for this long → tell the user and re-send the live request.
pub const NO_BEAT_WATCHDOG: Duration = Duration::from_secs(10);
/// Upper bound on a single stream (an "open" Breathe session is still capped).
pub const MAX_STREAM: Duration = Duration::from_secs(60 * 60);
/// How long teardown waits for each acknowledgement.
const TEARDOWN_ACK: Duration = Duration::from_millis(1500);

/// What the stream reports while running.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveEvent {
    /// "preparing" | "waiting_for_pulse" | "live" | "stopping"
    Stage(&'static str),
    Beat(LiveBeatSnapshot),
}

/// Why the stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveEnd {
    /// The requested duration elapsed.
    Completed,
    /// The caller cancelled (user tapped stop, app backgrounded, browser closed).
    Stopped,
    /// The BLE link went away.
    LinkLost,
}

impl LiveEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            LiveEnd::Completed => "completed",
            LiveEnd::Stopped => "stopped",
            LiveEnd::LinkLost => "link_lost",
        }
    }
}

/// The mode to restore after streaming, from the mode read before it started.
/// Live mode itself (a previous session that never tore down) and unknown reads
/// fall back to automatic; a user who switched daytime HR off keeps it off.
pub fn restore_mode(prior: Option<u8>) -> u8 {
    match prior {
        Some(feature_mode::OFF) => feature_mode::OFF,
        Some(feature_mode::AUTOMATIC) => feature_mode::AUTOMATIC,
        Some(feature_mode::REQUESTED) => feature_mode::REQUESTED,
        _ => feature_mode::AUTOMATIC,
    }
}

async fn send_burst<T: Transport>(t: &T) -> oura_link::Result<()> {
    t.write(&protocol::req_set_feature_mode(
        feature::DAYTIME_HR,
        feature_mode::CONNECTED_LIVE,
    ))
    .await?;
    t.write(&protocol::req_set_feature_subscription(
        feature::DAYTIME_HR,
        subscription_mode::LATEST,
    ))
    .await
}

/// Stream live beats for up to `max` (capped at [`MAX_STREAM`]) on an already
/// authenticated client, until `stop` resolves, the deadline passes or the link
/// drops. Always tears down before returning.
pub async fn stream_live_hr<T, S, F>(
    client: &OuraClient<T>,
    max: Duration,
    stop: S,
    mut on_event: F,
) -> Result<(LiveSessionSummary, LiveEnd)>
where
    T: Transport,
    S: Future<Output = ()>,
    F: FnMut(LiveEvent),
{
    on_event(LiveEvent::Stage("preparing"));
    let prior = tokio::time::timeout(TEARDOWN_ACK * 2, client.feature_status(feature::DAYTIME_HR))
        .await
        .ok()
        .and_then(|r| r.ok())
        .map(|s| s.mode);
    let restore = restore_mode(prior);

    let started = Instant::now();
    let mut tracker = LiveHrvTracker::new();
    let t = client.transport();
    let mut rx = t.subscribe();
    while rx.try_recv().is_ok() {}

    tokio::pin!(stop);
    let max = max.min(MAX_STREAM);
    let deadline = tokio::time::Instant::now() + max;

    let run: Result<LiveEnd> = async {
        t.write(&protocol::req_stream_subscribe(0x02)).await?;
        t.write(&protocol::req_set_notification(0xbf)).await?;
        send_burst(t).await?;
        on_event(LiveEvent::Stage("waiting_for_pulse"));

        let mut next_keepalive = tokio::time::Instant::now() + KEEPALIVE_EVERY;
        let mut watchdog = tokio::time::Instant::now() + NO_BEAT_WATCHDOG;
        let mut live = false;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(LiveEnd::Stopped),
                _ = tokio::time::sleep_until(deadline) => return Ok(LiveEnd::Completed),
                _ = tokio::time::sleep_until(watchdog) => {
                    if live {
                        live = false;
                        on_event(LiveEvent::Stage("waiting_for_pulse"));
                    }
                    send_burst(t).await?;
                    let now = tokio::time::Instant::now();
                    watchdog = now + NO_BEAT_WATCHDOG;
                    next_keepalive = now + KEEPALIVE_EVERY;
                }
                _ = tokio::time::sleep_until(next_keepalive) => {
                    send_burst(t).await?;
                    next_keepalive = tokio::time::Instant::now() + KEEPALIVE_EVERY;
                }
                frame = rx.recv() => match frame {
                    Ok(frame) => {
                        let Some(sample) = parse_live_hr_frame(&frame) else { continue };
                        let t_s = started.elapsed().as_secs_f64();
                        if let Some(snap) = tracker.push(t_s, sample.ibi_ms) {
                            if !live {
                                live = true;
                                on_event(LiveEvent::Stage("live"));
                            }
                            watchdog = tokio::time::Instant::now() + NO_BEAT_WATCHDOG;
                            on_event(LiveEvent::Beat(snap));
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return Ok(LiveEnd::LinkLost),
                },
            }
        }
    }
    .await;

    on_event(LiveEvent::Stage("stopping"));
    teardown(client, restore).await;
    let summary = tracker.summary(Some(started.elapsed().as_secs_f64()));
    run.map(|end| (summary, end))
}

/// Subscription off first (stops the radio traffic), then restore the prior mode.
/// Each step waits briefly for the ring's acknowledgement; on a dead link the
/// writes fail fast and the ring falls back on its own ~20 s timeout.
async fn teardown<T: Transport>(client: &OuraClient<T>, restore: u8) {
    let _ = tokio::time::timeout(
        TEARDOWN_ACK,
        client.set_feature_subscription(feature::DAYTIME_HR, subscription_mode::OFF),
    )
    .await;
    let _ = tokio::time::timeout(
        TEARDOWN_ACK,
        client.set_feature_mode(feature::DAYTIME_HR, restore),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::sync::broadcast;

    /// Records every write; answers set-feature requests with success acks and
    /// emits a live beat every time a live burst is sent.
    struct MockRing {
        tx: broadcast::Sender<Vec<u8>>,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
        prior_mode: u8,
    }

    #[async_trait::async_trait]
    impl Transport for MockRing {
        async fn write(&self, data: &[u8]) -> oura_link::Result<()> {
            self.writes.lock().unwrap().push(data.to_vec());
            let tx = self.tx.clone();
            let d = data.to_vec();
            let prior = self.prior_mode;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if d.len() >= 3 && d[0] == 0x2f {
                    match d[2] {
                        // feature status → [2f, len, 21, feature, mode, status, state, sub]
                        0x20 => {
                            let _ = tx.send(vec![0x2f, 0x06, 0x21, d[3], prior, 0, 0, 0]);
                        }
                        0x22 => {
                            let _ = tx.send(vec![0x2f, 0x03, 0x23, d[3], 0x00]);
                            if d.get(4) == Some(&feature_mode::CONNECTED_LIVE) {
                                for _ in 0..3 {
                                    let _ = tx.send(vec![
                                        0x2f, 0x0f, 0x28, 0x02, 0x01, 0x02, 0, 0, 0xdd, 0x12, 0, 0,
                                        0, 0, 0x42, 0x0c, 0x7f,
                                    ]);
                                }
                            }
                        }
                        0x26 => {
                            let _ = tx.send(vec![0x2f, 0x03, 0x27, d[3], 0x00]);
                        }
                        _ => {}
                    }
                }
            });
            Ok(())
        }
        fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
            self.tx.subscribe()
        }
    }

    fn ring(prior_mode: u8) -> (OuraClient<MockRing>, Arc<Mutex<Vec<Vec<u8>>>>) {
        let (tx, _) = broadcast::channel(256);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let client = OuraClient::new(MockRing {
            tx,
            writes: writes.clone(),
            prior_mode,
        })
        .with_quiet(Duration::from_millis(50));
        (client, writes)
    }

    fn tail_has(writes: &[Vec<u8>], sub_off: &[u8], mode: &[u8]) -> bool {
        let n = writes.len();
        n >= 2 && writes[n - 2] == sub_off && writes[n - 1] == mode
    }

    #[test]
    fn restore_mode_keeps_off_and_repairs_stuck_live() {
        assert_eq!(restore_mode(Some(0)), 0);
        assert_eq!(restore_mode(Some(1)), 1);
        assert_eq!(restore_mode(Some(3)), 1);
        assert_eq!(restore_mode(None), 1);
    }

    #[tokio::test]
    async fn cancellation_still_tears_down_and_preserves_off() {
        let (client, writes) = ring(feature_mode::OFF);
        let mut beats = 0;
        let stop = tokio::time::sleep(Duration::from_millis(400));
        let (summary, end) = stream_live_hr(&client, Duration::from_secs(30), stop, |e| {
            if let LiveEvent::Beat(_) = e {
                beats += 1;
            }
        })
        .await
        .unwrap();
        assert_eq!(end, LiveEnd::Stopped);
        assert!(beats >= 1 && summary.total_beats >= 1);
        let w = writes.lock().unwrap();
        assert!(tail_has(
            &w,
            &protocol::req_set_feature_subscription(feature::DAYTIME_HR, subscription_mode::OFF),
            &protocol::req_set_feature_mode(feature::DAYTIME_HR, feature_mode::OFF),
        ));
    }

    #[tokio::test]
    async fn deadline_restores_automatic_after_stuck_live_mode() {
        let (client, writes) = ring(feature_mode::CONNECTED_LIVE);
        let (_, end) = stream_live_hr(
            &client,
            Duration::from_millis(300),
            std::future::pending::<()>(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(end, LiveEnd::Completed);
        let w = writes.lock().unwrap();
        assert!(tail_has(
            &w,
            &protocol::req_set_feature_subscription(feature::DAYTIME_HR, subscription_mode::OFF),
            &protocol::req_set_feature_mode(feature::DAYTIME_HR, feature_mode::AUTOMATIC),
        ));
    }
}
