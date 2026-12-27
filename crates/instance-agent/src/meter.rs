//! Meter events (IA §9.1–§9.3; spec 016 decision 13): a `state_change` for every activity
//! transition (spooled in the transition's transaction), a `heartbeat` every 60 s while `working`
//! and only if the run was active in that window, stalls back-dated never below the last heartbeat,
//! and a replay loop that posts the spool in order and deletes what the controller acknowledged.
//! The runtime never rounds (Ever Ops' worker does).

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use ever_one_instance_proto::paths;
use ever_one_instance_proto::routes::{
    InstanceState, MAX_METER_BYTES, MAX_METER_EVENTS, METER_SCHEMA, MeterAck, MeterBatch,
    MeterEvent, MeterKind, MeterReason, RuntimeKind,
};
use time::OffsetDateTime;
use tokio::sync::Notify;

use crate::store::Store;

/// The meter of one process (one `boot_id`).
#[derive(Debug, Clone)]
pub struct Meter {
    instance_id: String,
    boot_id: String,
    seq: u64,
    started: Instant,
    started_wall: OffsetDateTime,
    last_heartbeat_mono: u64,
    /// The release label (`slug@version`).
    pub release: String,
    /// The release's runtime.
    pub runtime: RuntimeKind,
    /// The current activity state.
    pub state: InstanceState,
}

impl Meter {
    /// A new boot: a fresh `boot_id`, `seq` from 1.
    #[must_use]
    pub fn new(instance_id: &str, release: &str, runtime: RuntimeKind) -> Self {
        Self::with_boot(instance_id, release, runtime, ulid::Ulid::new().to_string())
    }

    /// A new boot with a `boot_id` chosen by the caller (the link's `hello` carries the same).
    #[must_use]
    pub fn with_boot(
        instance_id: &str,
        release: &str,
        runtime: RuntimeKind,
        boot_id: String,
    ) -> Self {
        Self {
            instance_id: instance_id.to_owned(),
            boot_id,
            seq: 0,
            started: Instant::now(),
            started_wall: OffsetDateTime::now_utc(),
            last_heartbeat_mono: 0,
            release: release.to_owned(),
            runtime,
            state: InstanceState::Ready,
        }
    }

    /// This process's boot id.
    #[must_use]
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// Milliseconds since this process started (the authoritative clock for durations).
    #[must_use]
    pub fn mono_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn event(
        &mut self,
        kind: MeterKind,
        state: InstanceState,
        prev: Option<InstanceState>,
        reason: Option<MeterReason>,
        task_id: Option<String>,
        mono_ms: u64,
    ) -> MeterEvent {
        self.seq += 1;
        let occurred_at = self.started_wall
            + time::Duration::milliseconds(i64::try_from(mono_ms).unwrap_or(i64::MAX));
        MeterEvent {
            schema: METER_SCHEMA.to_owned(),
            event_id: ulid::Ulid::new().to_string(),
            instance_id: self.instance_id.clone(),
            boot_id: self.boot_id.clone(),
            seq: self.seq,
            kind,
            state,
            prev_state: prev,
            reason,
            task_id,
            occurred_at,
            mono_ms,
            release: self.release.clone(),
            runtime: self.runtime,
        }
    }

    /// A `state_change` to `to` (IA §9.2 rule 1). `at_mono` back-dates a stall: the event is never
    /// earlier than the last heartbeat (rule 3), so at most one heartbeat window of idle is billed.
    pub fn state_change(
        &mut self,
        to: InstanceState,
        reason: MeterReason,
        task_id: Option<String>,
        at_mono: Option<u64>,
    ) -> MeterEvent {
        let now = self.mono_ms();
        let mono = at_mono.map_or(now, |at| at.max(self.last_heartbeat_mono).min(now));
        let prev = self.state;
        self.state = to;
        self.event(
            MeterKind::StateChange,
            to,
            Some(prev),
            Some(reason),
            task_id,
            mono,
        )
    }

    /// The first event of a boot: a `state_change` to the derived state, reason `recovery`.
    pub fn recovery(&mut self, state: InstanceState, task_id: Option<String>) -> MeterEvent {
        let mono = self.mono_ms();
        let prev = self.state;
        self.state = state;
        self.event(
            MeterKind::StateChange,
            state,
            Some(prev),
            Some(MeterReason::Recovery),
            task_id,
            mono,
        )
    }

    /// A heartbeat while `working`, only if the run was active in the window (IA §9.2 rule 2).
    pub fn heartbeat(&mut self, active: bool, task_id: Option<String>) -> Option<MeterEvent> {
        if self.state != InstanceState::Working || !active {
            return None;
        }
        let mono = self.mono_ms();
        self.last_heartbeat_mono = mono;
        Some(self.event(MeterKind::Heartbeat, self.state, None, None, task_id, mono))
    }
}

/// Posts the spool to the controller (IA §9.3): batches of ≤ 500 events and ≤ 512 KB, one request at
/// a time, deleting up to `acked[boot_id]`; `429` backs off 1–60 s; rejected events are dropped and
/// counted. Runs until the process ends.
pub async fn replay_loop(
    store: Store,
    client: Arc<crate::identity::MtlsClient>,
    api_url: String,
    wake: Arc<Notify>,
    rejected: Arc<std::sync::atomic::AtomicU64>,
) {
    let url = format!("{}{}", api_url.trim_end_matches('/'), paths::METER_EVENTS);
    let mut backoff = Duration::from_secs(1);
    loop {
        let batch = match store.spool_batch(MAX_METER_EVENTS, MAX_METER_BYTES).await {
            Ok(batch) => batch,
            Err(error) => {
                tracing::error!(%error, "meter: reading the spool");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        if batch.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(10), wake.notified()).await;
            continue;
        }
        let response = client
            .get()
            .post(&url)
            .json(&MeterBatch { events: batch })
            .send()
            .await;
        match response {
            Ok(r) if r.status().is_success() => match r.json::<MeterAck>().await {
                Ok(ack) => {
                    backoff = Duration::from_secs(1);
                    let ids: Vec<String> =
                        ack.rejected.iter().map(|x| x.event_id.clone()).collect();
                    if !ids.is_empty() {
                        tracing::warn!(
                            rejected = ids.len(),
                            "meter: the controller rejected events"
                        );
                        rejected.fetch_add(
                            u64::try_from(ids.len()).unwrap_or(0),
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                    for (boot, up_to) in &ack.acked {
                        if let Err(error) = store.spool_ack(boot, *up_to, &ids).await {
                            tracing::error!(%error, "meter: deleting acked events");
                        }
                    }
                    if ack.acked.is_empty() && !ids.is_empty() {
                        let _ = store.spool_ack("", 0, &ids).await;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error.without_url(), "meter: the acknowledgement");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            },
            Ok(r) => {
                tracing::warn!(status = %r.status(), "meter: the controller refused the batch");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
            Err(error) => {
                tracing::debug!(error = %error.without_url(), "meter: posting (offline?)");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_instance_proto::routes::{InstanceState, MeterKind, MeterReason, RuntimeKind};

    use super::Meter;

    #[tokio::test(start_paused = true)]
    async fn heartbeats_only_while_working_and_active_and_stalls_never_precede_them() {
        let mut m = Meter::new("i", "r@1", RuntimeKind::ClaudeCode);
        let first = m.recovery(InstanceState::Ready, None);
        assert_eq!((first.seq, first.reason), (1, Some(MeterReason::Recovery)));
        assert!(m.heartbeat(true, None).is_none(), "not working");
        let start = m.state_change(
            InstanceState::Working,
            MeterReason::TaskStarted,
            Some("t".into()),
            None,
        );
        assert_eq!(start.prev_state, Some(InstanceState::Ready));
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        assert!(
            m.heartbeat(false, Some("t".into())).is_none(),
            "a silent window skips"
        );
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        let beat = m.heartbeat(true, Some("t".into())).unwrap();
        assert_eq!(beat.kind, MeterKind::Heartbeat);
        tokio::time::advance(std::time::Duration::from_secs(300)).await;
        // A stall back-dated to before the heartbeat lands on the heartbeat.
        let stall = m.state_change(
            InstanceState::Waiting,
            MeterReason::OperatorReview,
            Some("t".into()),
            Some(1),
        );
        assert_eq!(stall.mono_ms, beat.mono_ms);
        assert!(stall.seq > beat.seq);
        let other = Meter::new("i", "r@1", RuntimeKind::ClaudeCode);
        assert_ne!(other.boot_id(), m.boot_id(), "a new process is a new boot");
    }
}
