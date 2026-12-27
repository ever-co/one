//! The scan at first link (spec 080 decision 13): a place that comes online for the first time is
//! scanned at once, so a freshly connected server shows what it runs without anyone pressing a
//! button.
//!
//! - **The consumer** `discovery.places_online` takes the events a source says announce one of its
//!   places coming online ([`ever_one_discovery_api::DiscoverySource::online_events`]: for servers,
//!   the `compute` plugin's `compute.node_linked`), asks the source which place it names
//!   ([`ever_one_discovery_api::DiscoverySource::came_online`]) and queues one job per place and
//!   session (`one_job.dedupe_key`): an event delivered twice, or an agent that says `hello`
//!   again in the same process, queues nothing more. It never scans itself: a scan is a network
//!   call, and it runs after the event's transaction (the `compute` plugin's link admission) has
//!   long committed.
//! - **The job** `discovery.scan_connect` scans the place once, asked for by `connect`: unless the
//!   place was scanned before (it is on the schedule from then on), and only while its source
//!   lists it online in this process (an agent's link is held by one process; another retries
//!   later, with the queue's backoff, and writes nothing).

use async_trait::async_trait;
use ever_one_core::{Event, JobSpec, OneError, WorkspaceId};
use ever_one_plugin_api::{EventConsumer, JobHandler, JobOutcome};
use serde_json::{Value, json};

use crate::Deps;
use crate::errors::{self, Reason};
use crate::scan::{self, Requester};
use crate::store::pg;

/// The consumer's name (its cursor's key).
pub(crate) const CONSUMER: &str = "discovery.places_online";

/// The job that scans a place that came online.
pub(crate) const SCAN_CONNECT: &str = "discovery.scan_connect";

/// At most one scan at first link per place in this long.
pub(crate) const CONNECT_EVERY: std::time::Duration = std::time::Duration::from_mins(10);

/// The consumer.
pub(crate) struct PlacesOnline(pub(crate) Deps);

#[async_trait]
impl EventConsumer for PlacesOnline {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        self.0
            .sources
            .all()
            .iter()
            .any(|source| source.online_events().contains(&event_type))
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        for source in self.0.sources.all() {
            if !source.online_events().contains(&event.event_type.as_str()) {
                continue;
            }
            let Some(place) = source.came_online(&event.event_type, &event.data) else {
                continue;
            };
            let job = JobSpec::now(
                SCAN_CONNECT,
                json!({
                    "workspace": place.workspace.to_string(),
                    "source_kind": source.kind(),
                    "source_id": place.id,
                }),
            );
            let once = format!(
                "discovery.connect:{}:{}:{}",
                source.kind(),
                place.id,
                place.session
            );
            let mut tx = self.0.pool.begin().await.map_err(pg)?;
            ever_one_db::enqueue_job_once(&mut tx, &job, &once)
                .await
                .map_err(OneError::from)?;
            tx.commit().await.map_err(pg)?;
        }
        Ok(())
    }
}

/// The job.
pub(crate) struct ScanConnect(pub(crate) Deps);

#[async_trait]
impl JobHandler for ScanConnect {
    fn kind(&self) -> &'static str {
        SCAN_CONNECT
    }

    fn max_attempts(&self) -> i32 {
        // About half an hour of backoff; the next link of the agent queues it again.
        6
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        connect_scan(&self.0, &payload).await
    }
}

/// Scans the place `payload` names once (see the module's rules).
pub(crate) async fn connect_scan(deps: &Deps, payload: &Value) -> JobOutcome {
    let (Some(workspace), Some(kind), Some(id)) = (
        payload["workspace"]
            .as_str()
            .and_then(|w| w.parse::<WorkspaceId>().ok()),
        payload["source_kind"].as_str(),
        payload["source_id"].as_str(),
    ) else {
        return JobOutcome::Park("not a place: workspace, source_kind and source_id".into());
    };
    let Some(source) = deps.sources.get(kind) else {
        // The source's plugin is off in this build: nothing to scan with.
        return JobOutcome::Done;
    };
    // Once: a place that was scanned is on the schedule. And at most one scan at first link per
    // place every [`CONNECT_EVERY`]: an agent that restarts in a loop does not scan in a loop.
    let skip: Result<bool, sqlx::Error> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_discovery.scans
             WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
               AND (status IN ('ok', 'partial')
                    OR (requested_by = 'connect'
                        AND started_at > now() - make_interval(secs => $4::double precision))))",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .bind(i64::try_from(CONNECT_EVERY.as_secs()).unwrap_or(600))
    .fetch_one(&deps.pool)
    .await;
    match skip {
        Ok(true) => return JobOutcome::Done,
        Ok(false) => {}
        Err(e) => return JobOutcome::from(pg(e)),
    }
    match source.list(workspace).await {
        Ok(places) => match places.iter().find(|p| p.id == id) {
            Some(place) if place.online => {}
            // Its link is held by another process, or went: another try later.
            Some(_) => return JobOutcome::Retry("the place is not online in this process".into()),
            // The place is gone (a deleted server): nothing to scan, ever.
            None => return JobOutcome::Done,
        },
        Err(e) => return JobOutcome::Retry(e.to_string()),
    }
    match scan::run(deps, workspace, &Requester::Connect, kind, id).await {
        Ok(_) => JobOutcome::Done,
        Err(e) => match errors::reason_of(&e) {
            // The link went between the listing and the scan, or the place is being adopted (its
            // claim does not wait): try again later.
            Some(Reason::SourceOffline | Reason::AdoptionUnderWay) => {
                JobOutcome::Retry(e.to_string())
            }
            // Another scan of the place runs now and does the work.
            Some(Reason::ScanRunning) => JobOutcome::Done,
            _ => {
                tracing::info!(%kind, %id, error = %e, "discovery: the scan at first link did not complete");
                JobOutcome::Done
            }
        },
    }
}
