//! What targets report of scheduled jobs, kept as run rows (spec 040 / H19 decision 22): the
//! platform's [`JobReports`](ever_one_deploy_api::job_reports::JobReports) slot hands each
//! [`JobRunReport`] here (a node's through the `target-node` plugin).
//!
//! **One row per run key.** A report may arrive twice and the reports of one attempt out of
//! order (a node sends again what it is not sure was sent): a report only moves its row
//! forward, from `running` to `unknown` to an end, and never back (a `missed` that `jobs.watch`
//! guessed counts as `unknown`: a report of the attempt corrects it). A row that changed sends its
//! event (`job.run.started` for `running`, `job.run.ended` otherwise) to `jobs:<workspace>`; a
//! report that changes nothing sends nothing.
//!
//! A report of a job the resource's release does not define yet (`jobs.sync` has not run, or the
//! node runs an older release) makes the job's row, which the next sync completes.
//!
//! A report that ends its row also moves the job's failure count and sends the job's events
//! (`job.failed`, `job.missed` and the others: [`crate::outcome`]); a job it suspended is told to
//! its target once the report is kept ([`crate::suspend`]).
//!
//! The sink also answers which of a resource's jobs are suspended, which a target's adapter
//! reads when it applies the resource ([`crate::suspend::suspended`]).

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::job_reports::{JobReportSink, JobRunReport};
use serde_json::Value;
use sqlx::{PgConnection, Row as _};

use crate::store::{self, pg};
use crate::{Deps, outcome, suspend, watch};

/// How far along a run's status is: a report moves its row only to a later one.
pub(crate) fn rank(status: &str) -> u8 {
    match status {
        "pending" => 0,
        "running" => 1,
        "unknown" => 2,
        _ => 3,
    }
}

/// The job's row (made when the report comes first): `(id, process, command, deadline)`.
async fn job_of(
    conn: &mut PgConnection,
    report: &JobRunReport,
) -> Result<(String, Option<String>, Value, i32), OneError> {
    let id = format!("job_{}", ulid::Ulid::new().to_string().to_lowercase());
    sqlx::query(
        "INSERT INTO p_jobs.jobs (id, workspace_id, project_id, environment_id, resource_id, name,
             release_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (resource_id, name) DO NOTHING",
    )
    .bind(&id)
    .bind(report.workspace.to_string())
    .bind(&report.project)
    .bind(&report.environment)
    .bind(&report.resource)
    .bind(&report.job)
    .bind(&report.release)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    let row = sqlx::query(
        "SELECT id, process, command, active_deadline_s FROM p_jobs.jobs
          WHERE resource_id = $1 AND name = $2 AND workspace_id = $3",
    )
    .bind(&report.resource)
    .bind(&report.job)
    .bind(report.workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("job {} of {}", report.job, report.resource)))?;
    Ok((
        row.try_get("id").map_err(pg)?,
        row.try_get("process").map_err(pg)?,
        row.try_get("command").map_err(pg)?,
        row.try_get("active_deadline_s").map_err(pg)?,
    ))
}

/// The run row of `run_key`, held until the transaction ends: `(id, status, how far along it
/// is)`. A `missed` the watch guessed (no report arrived in time) is as far along as `unknown`:
/// a report of the attempt may still correct it.
async fn held(
    conn: &mut PgConnection,
    run_key: &str,
) -> Result<Option<(String, String, u8)>, OneError> {
    let row =
        sqlx::query("SELECT id, status, reason FROM p_jobs.runs WHERE run_key = $1 FOR UPDATE")
            .bind(run_key)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?;
    row.map(|r| {
        let status: String = r.try_get("status").map_err(pg)?;
        let reason: Option<String> = r.try_get("reason").map_err(pg)?;
        let along = if status == "missed" && reason.as_deref() == Some(watch::NOT_REPORTED) {
            rank("unknown")
        } else {
            rank(&status)
        };
        Ok((r.try_get("id").map_err(pg)?, status, along))
    })
    .transpose()
}

/// Records `report`: answers the run's id when its row changed.
///
/// # Errors
/// Storage failures.
pub(crate) async fn record(
    conn: &mut PgConnection,
    report: &JobRunReport,
) -> Result<Option<String>, OneError> {
    let (job, process, command, deadline_s) = job_of(conn, report).await?;
    let tail = report.tail.as_deref().map(store::last_bytes);
    let ended = rank(&report.state) == 3;
    if let Some((id, status, along)) = held(conn, &report.run_key).await? {
        if report.state == status || rank(&report.state) <= along {
            return Ok(None);
        }
        sqlx::query(
            "UPDATE p_jobs.runs SET status = $2, exit_code = COALESCE($3, exit_code),
                    reason = CASE WHEN reason = $12 THEN $4 ELSE COALESCE($4, reason) END,
                    error = CASE WHEN reason = $12 THEN $5 ELSE COALESCE($5, error) END,
                    tail = COALESCE($6, tail), node_or_pod = COALESCE($7, node_or_pod),
                    release_id = COALESCE(release_id, $8),
                    started_at = COALESCE(started_at, to_timestamp($9::double precision / 1000)),
                    ended_at = CASE WHEN $11 THEN COALESCE(to_timestamp($10::double precision / 1000), now())
                                    ELSE ended_at END
              WHERE id = $1",
        )
        .bind(&id)
        .bind(&report.state)
        .bind(report.exit_code)
        .bind(&report.reason)
        .bind(&report.error)
        .bind(&tail)
        .bind(&report.placement)
        .bind(&report.release)
        .bind(report.started_at_ms)
        .bind(report.ended_at_ms)
        .bind(ended)
        .bind(watch::NOT_REPORTED)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
        return Ok(Some(id));
    }
    let id = format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase());
    let inserted = sqlx::query(
        "INSERT INTO p_jobs.runs (id, job_id, workspace_id, project_id, environment_id,
             resource_id, kind, trigger, occurrence, attempt, run_key, process, command, status,
             exit_code, reason, error, target_id, node_or_pod, release_id, tail, deadline_s,
             started_at, ended_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'user', 'schedule', to_timestamp($7::double precision / 1000), $8,
             $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
             to_timestamp($21::double precision / 1000),
             CASE WHEN $23 THEN COALESCE(to_timestamp($22::double precision / 1000), now()) END)
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(&job)
    .bind(report.workspace.to_string())
    .bind(&report.project)
    .bind(&report.environment)
    .bind(&report.resource)
    .bind(report.occurrence_ms)
    .bind(i32::try_from(report.attempt).unwrap_or(i32::MAX))
    .bind(&report.run_key)
    .bind(&process)
    .bind(&command)
    .bind(&report.state)
    .bind(report.exit_code)
    .bind(&report.reason)
    .bind(&report.error)
    .bind(&report.target)
    .bind(&report.placement)
    .bind(&report.release)
    .bind(&tail)
    .bind(deadline_s)
    .bind(report.started_at_ms)
    .bind(report.ended_at_ms)
    .bind(ended)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    if inserted.rows_affected() == 0 {
        // Another report of the same attempt made the row first: move it on from there.
        return if held(conn, &report.run_key).await?.is_some() {
            Box::pin(record(conn, report)).await
        } else {
            tracing::warn!(job = %report.job, run_key = %report.run_key, "jobs: a report of an occurrence another run key holds was not kept");
            Ok(None)
        };
    }
    store::newest(
        conn,
        &job,
        &id,
        report.occurrence_ms,
        i32::try_from(report.attempt).unwrap_or(i32::MAX),
    )
    .await?;
    Ok(Some(id))
}

/// The sink the plugin installs into the platform's slot.
pub(crate) struct Reporter(pub(crate) Deps);

#[async_trait]
impl JobReportSink for Reporter {
    async fn report(&self, report: JobRunReport) -> Result<(), OneError> {
        if !report.state_is_known() {
            tracing::warn!(job = %report.job, state = %report.state, "jobs: a report of a state One does not know was not kept");
            return Ok(());
        }
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let mut disabled = false;
        if let Some(run) = record(&mut tx, &report).await? {
            let kind = if report.state == "running" {
                "job.run.started"
            } else {
                "job.run.ended"
            };
            let fields = store::event(&mut tx, &run).await?;
            OutboxWriter::append(
                &mut tx,
                &PendingEvent::new(store::topic(report.workspace), kind, fields),
            )
            .await
            .map_err(OneError::from)?;
            if rank(&report.state) == 3 {
                for event in outcome::ended(&mut tx, &run).await? {
                    disabled |= event.event_type == "job.disabled";
                    OutboxWriter::append(&mut tx, &event)
                        .await
                        .map_err(OneError::from)?;
                }
            }
        }
        tx.commit().await.map_err(pg)?;
        if disabled {
            suspend::push_later(&self.0, report.resource);
        }
        Ok(())
    }

    async fn suspended(&self, resource: &str) -> Result<Vec<String>, OneError> {
        suspend::suspended(&self.0, resource).await
    }
}

#[cfg(test)]
mod tests {
    use super::rank;

    #[test]
    fn a_report_moves_its_run_forward_only() {
        assert!(rank("running") > rank("pending"));
        assert!(rank("unknown") > rank("running"));
        for ended in ["succeeded", "failed", "timed_out", "skipped", "missed"] {
            assert!(rank(ended) > rank("unknown"), "{ended}");
            assert_eq!(rank(ended), rank("succeeded"), "an end is never replaced");
        }
    }
}
