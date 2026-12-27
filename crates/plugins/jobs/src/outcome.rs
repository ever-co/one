//! What a scheduled run's end means for its job (spec 040 / H19 decisions 24 and 25): the job's
//! failure count and the events people are told of.
//!
//! - `job.failed` for a run that `failed` or `timed_out`; the job's `consecutive_failures` grows
//!   and `failing_since` holds when the run of failures began.
//! - `job.recovered` for the first success after failures; the count goes back to 0.
//! - `job.succeeded` for a success, only when the job asks for it (`notify_on_success`).
//! - `job.missed` for an occurrence that did not run (the target said so, or `jobs.watch` found no
//!   report while the target was reachable). A miss is not a failure of the job's command: the
//!   count stays.
//!
//! Only the job's newest run (its `last_run_id`) moves the count: an older attempt whose report
//! arrives late still sends its event, and changes nothing.
//!
//! - `job.disabled` when the count reaches the job's `max_consecutive_failures` (above 0): the
//!   job is suspended with the reason `auto_disabled` ([`crate::suspend`] tells its target).
//!
//! The events go to `jobs:<workspace>` and carry the job, its resource and the run, the
//! occurrence, the status and the exit code: never a variable or the run's output.

use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use serde_json::json;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::store::{self, pg};

/// The fields a `job.*` event carries.
pub(crate) const EVENT_FIELDS: &[&str] = &[
    "workspace_id",
    "project_id",
    "environment_id",
    "resource_id",
    "job_id",
    "job",
    "run_id",
    "occurrence",
    "attempt",
    "status",
    "exit_code",
    "reason",
    "consecutive_failures",
];

/// The event types this module sends.
#[cfg(test)]
pub(crate) const EVENTS: &[&str] = &[
    "job.failed",
    "job.recovered",
    "job.succeeded",
    "job.missed",
    "job.disabled",
];

/// How a run's end moves its job's failure count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Count {
    /// Unchanged.
    Keep,
    /// One more failure in a row.
    Fail,
    /// Back to 0.
    Reset,
}

/// What a run that ended `status` does: its job's count, and the events it sends.
/// `failures` is the job's count before it; `newest` whether the run is the job's newest.
pub(crate) fn decide(
    status: &str,
    failures: i32,
    newest: bool,
    notify_on_success: bool,
) -> (Count, Vec<&'static str>) {
    match status {
        "failed" | "timed_out" => (
            if newest { Count::Fail } else { Count::Keep },
            vec!["job.failed"],
        ),
        "succeeded" => {
            let mut events = Vec::new();
            let count = if newest && failures > 0 {
                events.push("job.recovered");
                Count::Reset
            } else {
                Count::Keep
            };
            if notify_on_success {
                events.push("job.succeeded");
            }
            (count, events)
        }
        "missed" => (Count::Keep, vec!["job.missed"]),
        _ => (Count::Keep, Vec::new()),
    }
}

/// Whether a job whose count is now `failures` is suspended on its own: its threshold is above 0
/// and reached, and it is not suspended already.
pub(crate) const fn trips(failures: i32, max: i32, suspended: bool) -> bool {
    max > 0 && failures >= max && !suspended
}

/// Suspends `job` on its own (reason `auto_disabled`).
async fn disable(conn: &mut PgConnection, job: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_jobs.jobs SET suspended = true, suspend_reason = 'auto_disabled',
                suspended_at = now(), updated_at = now()
          WHERE id = $1",
    )
    .bind(job)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The job events of `run`, which has just ended, with its job's count moved (and the job
/// suspended when the count reached its threshold): none for a run of no job.
///
/// # Errors
/// Storage failures.
pub(crate) async fn ended(
    conn: &mut PgConnection,
    run: &str,
) -> Result<Vec<PendingEvent>, OneError> {
    let Some(row) = sqlx::query(
        "SELECT r.id, r.job_id, r.workspace_id, r.project_id, r.environment_id, r.resource_id,
                r.status, r.exit_code, r.reason, r.occurrence, r.attempt, r.ended_at, j.name,
                j.consecutive_failures, j.notify_on_success, j.last_run_id,
                j.max_consecutive_failures, j.suspended
           FROM p_jobs.runs r JOIN p_jobs.jobs j ON j.id = r.job_id
          WHERE r.id = $1
          FOR UPDATE OF j",
    )
    .bind(run)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    else {
        return Ok(Vec::new());
    };
    let job: String = row.try_get("job_id").map_err(pg)?;
    let status: String = row.try_get("status").map_err(pg)?;
    let failures: i32 = row.try_get("consecutive_failures").map_err(pg)?;
    let newest = row
        .try_get::<Option<String>, _>("last_run_id")
        .map_err(pg)?
        .as_deref()
        == Some(run);
    let (count, mut events) = decide(
        &status,
        failures,
        newest,
        row.try_get("notify_on_success").map_err(pg)?,
    );
    let failures = match count {
        Count::Keep => failures,
        Count::Fail => {
            let ended: Option<OffsetDateTime> = row.try_get("ended_at").map_err(pg)?;
            sqlx::query(
                "UPDATE p_jobs.jobs SET consecutive_failures = consecutive_failures + 1,
                        failing_since = COALESCE(failing_since, $2, now()), updated_at = now()
                  WHERE id = $1",
            )
            .bind(&job)
            .bind(ended)
            .execute(&mut *conn)
            .await
            .map_err(pg)?;
            let failures = failures.saturating_add(1);
            if trips(
                failures,
                row.try_get("max_consecutive_failures").map_err(pg)?,
                row.try_get("suspended").map_err(pg)?,
            ) {
                disable(conn, &job).await?;
                events.push("job.disabled");
            }
            failures
        }
        Count::Reset => {
            sqlx::query(
                "UPDATE p_jobs.jobs SET consecutive_failures = 0, failing_since = NULL,
                        updated_at = now()
                  WHERE id = $1",
            )
            .bind(&job)
            .execute(&mut *conn)
            .await
            .map_err(pg)?;
            0
        }
    };
    if events.is_empty() {
        return Ok(Vec::new());
    }
    let workspace: String = row.try_get("workspace_id").map_err(pg)?;
    let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
        return Ok(Vec::new());
    };
    let data = json!({
        "workspace_id": workspace.to_string(),
        "project_id": row.try_get::<Option<String>, _>("project_id").map_err(pg)?,
        "environment_id": row.try_get::<Option<String>, _>("environment_id").map_err(pg)?,
        "resource_id": row.try_get::<Option<String>, _>("resource_id").map_err(pg)?,
        "job_id": job,
        "job": row.try_get::<String, _>("name").map_err(pg)?,
        "run_id": run,
        "occurrence": store::ts(row.try_get("occurrence").map_err(pg)?),
        "attempt": row.try_get::<i32, _>("attempt").map_err(pg)?,
        "status": status,
        "exit_code": row.try_get::<Option<i32>, _>("exit_code").map_err(pg)?,
        "reason": row.try_get::<Option<String>, _>("reason").map_err(pg)?,
        "consecutive_failures": failures,
    });
    Ok(events
        .into_iter()
        .map(|kind| PendingEvent::new(store::topic(workspace), kind, data.clone()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{Count, decide, trips};

    #[test]
    fn a_job_is_suspended_on_its_own_when_its_count_reaches_its_threshold_once() {
        assert!(!trips(2, 3, false), "below it");
        assert!(trips(3, 3, false), "at it");
        assert!(trips(4, 3, false), "a resumed job that fails again");
        assert!(
            !trips(3, 3, true),
            "already suspended: no second job.disabled"
        );
        assert!(!trips(50, 0, false), "0 never suspends it");
    }

    #[test]
    fn a_failure_counts_only_on_the_newest_run_and_is_always_told() {
        assert_eq!(
            decide("failed", 0, true, false),
            (Count::Fail, vec!["job.failed"])
        );
        assert_eq!(
            decide("timed_out", 2, true, false),
            (Count::Fail, vec!["job.failed"])
        );
        assert_eq!(
            decide("failed", 2, false, false),
            (Count::Keep, vec!["job.failed"])
        );
    }

    #[test]
    fn the_first_success_after_failures_recovers_and_a_success_is_told_when_asked() {
        assert_eq!(
            decide("succeeded", 3, true, false),
            (Count::Reset, vec!["job.recovered"])
        );
        assert_eq!(decide("succeeded", 0, true, false), (Count::Keep, vec![]));
        assert_eq!(
            decide("succeeded", 0, true, true),
            (Count::Keep, vec!["job.succeeded"])
        );
        assert_eq!(
            decide("succeeded", 3, false, true),
            (Count::Keep, vec!["job.succeeded"]),
            "an older attempt does not recover the job"
        );
    }

    #[test]
    fn a_miss_is_told_and_counts_nothing_and_the_other_ends_send_nothing() {
        assert_eq!(
            decide("missed", 4, true, true),
            (Count::Keep, vec!["job.missed"])
        );
        for quiet in ["canceled", "replaced", "skipped", "unknown", "running"] {
            assert_eq!(
                decide(quiet, 4, true, true),
                (Count::Keep, vec![]),
                "{quiet}"
            );
        }
    }
}
