//! `jobs.prune` (spec 040 / H19 decision 22): a job's history is its last `keep.runs` runs (100)
//! or its runs of the last `keep.days` days (30), whichever keeps more; a run that `failed` or
//! `timed_out` stays 90 days. A run of no job (a one-off command) is kept the same way per
//! resource, with the defaults. A run that has not ended (`pending`, `running`, `unknown`) is
//! never removed, nor a job's newest run. A run's age is when One first knew of it.
//!
//! It runs daily, deleting at most [`BATCH`] runs per statement and [`BATCHES`] statements per
//! pass, so a large backlog goes over a few days instead of one long transaction. Full logs are the
//! `logs` plugin's, with their own retention.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{CronSchedule, JobHandler, JobOutcome};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::store::pg;

/// The job kind.
pub(crate) const KIND: &str = "jobs.prune";
/// Runs deleted per statement.
pub(crate) const BATCH: i64 = 5_000;
/// Statements per pass.
const BATCHES: u32 = 20;
/// How long a failed run stays.
const FAILED_DAYS: i32 = 90;

/// The schedule: daily at 04:15 UTC.
pub(crate) fn schedule() -> CronSchedule {
    CronSchedule::new(KIND, "15 4 * * *", json!({})).starting_deadline(Duration::from_hours(6))
}

/// One statement of a pass as of `now`: how many runs it removed.
///
/// # Errors
/// Storage failures.
pub(crate) async fn prune_once(pool: &PgPool, now: OffsetDateTime) -> Result<u64, OneError> {
    let done = sqlx::query(
        "WITH ranked AS (
             SELECT r.id, r.status, r.created_at,
                    GREATEST(COALESCE(j.keep_runs, 100), 1) AS keep_runs,
                    COALESCE(j.keep_days, 30) AS keep_days,
                    row_number() OVER (
                        PARTITION BY COALESCE(r.job_id, 'resource:' || COALESCE(r.resource_id, ''))
                        ORDER BY r.created_at DESC, r.id DESC) AS n
               FROM p_jobs.runs r LEFT JOIN p_jobs.jobs j ON j.id = r.job_id
         )
         DELETE FROM p_jobs.runs WHERE id IN (
             SELECT id FROM ranked
              WHERE n > keep_runs
                AND created_at < $1 - make_interval(days => keep_days)
                AND status NOT IN ('pending', 'running', 'unknown')
                AND NOT (status IN ('failed', 'timed_out')
                         AND created_at >= $1 - make_interval(days => $2))
              LIMIT $3)",
    )
    .bind(now)
    .bind(FAILED_DAYS)
    .bind(BATCH)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected())
}

/// One pass as of `now`: how many runs it removed.
///
/// # Errors
/// Storage failures.
pub(crate) async fn prune(pool: &PgPool, now: OffsetDateTime) -> Result<u64, OneError> {
    let mut removed = 0;
    for _ in 0..BATCHES {
        let n = prune_once(pool, now).await?;
        removed += n;
        if n < u64::try_from(BATCH).unwrap_or(u64::MAX) {
            break;
        }
    }
    Ok(removed)
}

/// The handler the worker runs each day.
pub(crate) struct Prune(pub(crate) PgPool);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let now = payload
            .get("occurrence")
            .and_then(Value::as_str)
            .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
            .unwrap_or_else(OffsetDateTime::now_utc);
        match prune(&self.0, now).await {
            Ok(removed) => {
                if removed > 0 {
                    tracing::info!(removed, "jobs.prune");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}
