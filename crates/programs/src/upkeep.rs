//! The engine's own programs and upkeep (decisions 15a, 16).
//!
//! - **The dead-man heartbeat** `programs.heartbeat`: one program per installation (exclusivity
//!   group `singleton`, subject `installation`) calls the URL in the installation setting
//!   `programs.heartbeat_url` every minute, so an outside uptime service notices when no worker
//!   runs programs at all. Off while the setting is unset (Q-H02-6).
//! - **Retention**: ended programs are kept 30 days (failed ones 90), their timeline rows 7 days.
//!
//! Every worker runs [`Engine::upkeep`] when it starts and then hourly ([`UPKEEP`]): it starts the
//! heartbeat when none runs (a canceled or failed one comes back within the hour) and prunes.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::cx::StepCx;
use crate::definition::Program;
use crate::engine::Engine;
use crate::model::{Flow, OnConflict, Spec, StartOptions, StepResult};
use crate::store::sql;

/// The heartbeat's kind.
pub const HEARTBEAT_KIND: &str = "programs.heartbeat";
/// How often the heartbeat calls its URL.
pub const HEARTBEAT_EVERY: Duration = Duration::from_mins(1);
/// The subject the singleton runs for.
pub const INSTALLATION: &str = "installation";

/// How long ended programs are kept (failed ones: [`KEEP_FAILED`]).
pub const KEEP_ENDED: Duration = Duration::from_hours(30 * 24);
/// How long failed programs are kept.
pub const KEEP_FAILED: Duration = Duration::from_hours(90 * 24);
/// How long timeline rows are kept.
pub const KEEP_EVENTS: Duration = Duration::from_hours(7 * 24);
/// How often a worker runs [`Engine::upkeep`].
pub const UPKEEP: Duration = Duration::from_hours(1);
/// Rows one pruning statement deletes.
const PRUNE_BATCH: i64 = 1000;

/// The dead-man heartbeat.
pub struct Heartbeat {
    url: Option<String>,
    client: Option<reqwest::Client>,
}

impl Heartbeat {
    /// The heartbeat calling `url` (`None`: off). The URL is `https` to a public address, as
    /// every outbound call the platform makes; `http` is allowed to a local host on a `loopback`
    /// installation, and private addresses with `allow_private` (an on-premises monitor) or on a
    /// loopback installation.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a URL the public-address rule refuses.
    pub fn new(url: Option<&str>, loopback: bool, allow_private: bool) -> Result<Self, OneError> {
        let Some(url) = url.map(str::trim).filter(|u| !u.is_empty()) else {
            return Ok(Self {
                url: None,
                client: None,
            });
        };
        let allow_private = allow_private || loopback;
        ever_one_outbound::public::check_url(url, loopback, allow_private)
            .map_err(|why| OneError::invalid(format!("programs.heartbeat_url: {why}")))?;
        let client = ever_one_outbound::public::client(allow_private, Duration::from_secs(10))
            .map_err(|e| OneError::internal(format!("the heartbeat's client: {e}")))?;
        Ok(Self {
            url: Some(url.to_owned()),
            client: Some(client),
        })
    }

    /// Whether a URL is set.
    #[must_use]
    pub const fn is_on(&self) -> bool {
        self.url.is_some()
    }
}

/// The heartbeat's state: how many beats it has sent (for its timeline).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Beats {
    /// Beats sent.
    pub sent: u64,
}

#[async_trait]
impl Program for Heartbeat {
    const KIND: &'static str = HEARTBEAT_KIND;
    type State = Beats;

    fn spec(&self) -> Spec {
        Spec {
            start: "beat",
            group: Some("singleton"),
            on_conflict: OnConflict::Refuse,
            budget: Duration::from_secs(30),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, beats: &mut Beats) -> StepResult {
        let (Some(url), Some(client)) = (&self.url, &self.client) else {
            // The setting was removed: the heartbeat stops.
            return Flow::done(&serde_json::json!({ "beats": beats.sent }));
        };
        match client.get(url).send().await {
            Ok(response) if response.status().is_success() => beats.sent += 1,
            Ok(response) => {
                tracing::warn!(status = %response.status(), "programs: the heartbeat URL refused a beat");
            }
            Err(error) => {
                tracing::warn!(reason = %ever_one_outbound::public::reason(&error), "programs: the heartbeat URL is unreachable");
            }
        }
        // A missed beat is not retried: the next one is a minute away, and the outside service
        // is there to notice silence.
        Ok(Flow::sleep(cx.now(), HEARTBEAT_EVERY))
    }
}

impl Engine {
    /// Registers the heartbeat (always: one left running after its URL was removed then ends at
    /// its next beat) and remembers whether it is on.
    ///
    /// # Errors
    /// The kind is already registered.
    pub fn register_heartbeat(&self, heartbeat: Heartbeat) -> Result<(), OneError> {
        let on = heartbeat.is_on();
        self.register(heartbeat)?;
        self.inner
            .heartbeat_on
            .store(on, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Starts the heartbeat if it is on and none runs; whether it started one (any worker may
    /// call this; the singleton group keeps one).
    ///
    /// # Errors
    /// A storage failure.
    pub async fn ensure_heartbeat(&self) -> Result<bool, OneError> {
        if !self
            .inner
            .heartbeat_on
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(false);
        }
        let mut tx = self.pool().begin().await.map_err(sql)?;
        match self
            .start_kind(
                &mut tx,
                HEARTBEAT_KIND,
                Some(INSTALLATION),
                serde_json::json!({ "sent": 0 }),
                StartOptions {
                    created_by: Some("system".to_owned()),
                    ..StartOptions::default()
                },
            )
            .await
        {
            Ok(_) => {
                tx.commit().await.map_err(sql)?;
                Ok(true)
            }
            // One runs already (the transaction rolls back unused).
            Err(OneError::Conflict(_)) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// A worker's hourly upkeep: the heartbeat, then retention. Failures are logged; the next
    /// pass tries again.
    pub async fn upkeep(&self) {
        match self.ensure_heartbeat().await {
            Ok(true) => tracing::info!("programs: the heartbeat started"),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "programs: starting the heartbeat"),
        }
        match self.prune(self.now()).await {
            Ok((0, 0)) => {}
            Ok((programs, events)) => {
                tracing::info!(programs, events, "programs: retention pruned");
            }
            Err(error) => tracing::warn!(%error, "programs: pruning"),
        }
    }

    /// Deletes what retention no longer keeps (decision 16), in batches that skip rows another
    /// worker holds: timeline rows older than a week, ended programs older than 30 days, failed
    /// ones older than 90 (their semaphores and timelines go with them). Returns the programs and
    /// the timeline rows deleted.
    ///
    /// # Errors
    /// A storage failure.
    pub async fn prune(&self, now: OffsetDateTime) -> Result<(u64, u64), OneError> {
        let batch = PRUNE_BATCH.unsigned_abs();
        let mut events = 0;
        loop {
            let n = sqlx::query(
                "DELETE FROM one_program_event WHERE id IN (
                     SELECT id FROM one_program_event WHERE at < $1
                      ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED)",
            )
            .bind(now - KEEP_EVENTS)
            .bind(PRUNE_BATCH)
            .execute(self.pool())
            .await
            .map_err(sql)?
            .rows_affected();
            events += n;
            if n < batch {
                break;
            }
        }
        let mut programs = 0;
        loop {
            let n = sqlx::query(
                "DELETE FROM one_program WHERE id IN (
                     SELECT id FROM one_program
                      WHERE ended_at IS NOT NULL
                        AND ((status <> 'failed' AND ended_at < $1) OR ended_at < $2)
                      ORDER BY ended_at LIMIT $3 FOR UPDATE SKIP LOCKED)",
            )
            .bind(now - KEEP_ENDED)
            .bind(now - KEEP_FAILED)
            .bind(PRUNE_BATCH)
            .execute(self.pool())
            .await
            .map_err(sql)?
            .rows_affected();
            programs += n;
            if n < batch {
                break;
            }
        }
        Ok((programs, events))
    }
}
