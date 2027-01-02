//! The jobs of a workspace as people read them (spec 040 decision 28): `jobs.list`, with
//! the failing, suspended and missed ones apart, and `jobs.get`, with its next five occurrences
//! in its zone. A job's row holds its command and where it runs, never a variable's value.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};
use sqlx::Row as _;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

use crate::Deps;
use crate::store::{pg, ts};

/// The columns of a job as the listing reads it, with its newest run's status.
const JOB_COLUMNS: &str = "j.id, j.resource_id, j.project_id, j.environment_id, j.name, j.scope, \
    j.schedule, j.timezone, j.process, j.command, j.release_id, j.target_id, j.suspended, \
    j.suspend_reason, j.suspended_at, j.consecutive_failures, j.failing_since, \
    j.max_consecutive_failures, j.last_run_id, j.updated_at, r.status AS last_status, \
    r.ended_at AS last_ended_at";

/// The states `jobs.list` filters by.
pub(crate) const STATES: [&str; 3] = ["failing", "suspended", "missed"];

/// How many occurrences `jobs.get` answers.
const NEXT: usize = 5;

fn view(r: &PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "resource_id": r.try_get::<String, _>("resource_id")?,
        "project_id": r.try_get::<Option<String>, _>("project_id")?,
        "environment_id": r.try_get::<Option<String>, _>("environment_id")?,
        "name": r.try_get::<String, _>("name")?,
        "scope": r.try_get::<String, _>("scope")?,
        "schedule": r.try_get::<Option<String>, _>("schedule")?,
        "timezone": r.try_get::<Option<String>, _>("timezone")?,
        "process": r.try_get::<Option<String>, _>("process")?,
        "command": r.try_get::<Value, _>("command")?,
        "release_id": r.try_get::<Option<String>, _>("release_id")?,
        "target_id": r.try_get::<Option<String>, _>("target_id")?,
        "suspended": r.try_get::<bool, _>("suspended")?,
        "suspend_reason": r.try_get::<Option<String>, _>("suspend_reason")?,
        "suspended_at": ts(r.try_get("suspended_at")?),
        "consecutive_failures": r.try_get::<i32, _>("consecutive_failures")?,
        "failing_since": ts(r.try_get("failing_since")?),
        "max_consecutive_failures": r.try_get::<i32, _>("max_consecutive_failures")?,
        "last_run_id": r.try_get::<Option<String>, _>("last_run_id")?,
        "last_status": r.try_get::<Option<String>, _>("last_status")?,
        "last_ended_at": ts(r.try_get("last_ended_at")?),
        "updated_at": ts(r.try_get::<Option<OffsetDateTime>, _>("updated_at")?),
    }))
}

/// The workspace's jobs, newest first: of one resource when named, and only the failing (a
/// failure count above 0), suspended, or missed (its newest run missed) ones when `state` says.
///
/// # Errors
/// A `state` that is not one; storage failures.
pub(crate) async fn list(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: Option<&str>,
    state: Option<&str>,
    before: Option<&str>,
    limit: i64,
) -> Result<Value, OneError> {
    if let Some(state) = state
        && !STATES.contains(&state)
    {
        return Err(OneError::invalid(format!(
            "`state` is one of {}",
            STATES.join(", ")
        )));
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {JOB_COLUMNS} FROM p_jobs.jobs j LEFT JOIN p_jobs.runs r ON r.id = j.last_run_id
          WHERE j.workspace_id = $1 AND j.deleted_at IS NULL
            AND ($2::text IS NULL OR j.resource_id = $2)
            AND ($3::text IS NULL
                 OR ($3 = 'failing' AND j.consecutive_failures > 0)
                 OR ($3 = 'suspended' AND j.suspended)
                 OR ($3 = 'missed' AND r.status = 'missed'))
            AND ($4::text IS NULL OR j.id < $4)
          ORDER BY j.id DESC LIMIT $5"
    )))
    .bind(workspace.to_string())
    .bind(resource)
    .bind(state)
    .bind(before)
    .bind(limit.clamp(1, 100))
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let jobs = rows
        .iter()
        .map(|r| view(r).map_err(pg))
        .collect::<Result<Vec<_>, _>>()?;
    let next = (i64::try_from(jobs.len()).unwrap_or(i64::MAX) == limit.clamp(1, 100))
        .then(|| {
            jobs.last()
                .and_then(|j| j["id"].as_str())
                .map(str::to_owned)
        })
        .flatten();
    Ok(json!({ "jobs": jobs, "next": next }))
}

/// The job `job` of `workspace`, with `next`: its next five occurrences after `now`, in UTC, read
/// in its zone (UTC when it names none, spec 040); none for a job without a schedule or a
/// suspended one.
///
/// # Errors
/// A job not of this workspace; storage failures.
pub(crate) async fn get(
    deps: &Deps,
    workspace: WorkspaceId,
    job: &str,
    now: OffsetDateTime,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {JOB_COLUMNS} FROM p_jobs.jobs j LEFT JOIN p_jobs.runs r ON r.id = j.last_run_id
          WHERE j.id = $1 AND j.workspace_id = $2 AND j.deleted_at IS NULL"
    )))
    .bind(job)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("job"))?;
    let mut out = view(&row).map_err(pg)?;
    out["next"] = json!(next_occurrences(
        out["schedule"].as_str(),
        out["timezone"].as_str(),
        out["suspended"].as_bool().unwrap_or(false),
        now,
    ));
    Ok(out)
}

/// The next [`NEXT`] occurrences of `schedule` in `timezone` after `now`, as RFC 3339 in UTC.
fn next_occurrences(
    schedule: Option<&str>,
    timezone: Option<&str>,
    suspended: bool,
    now: OffsetDateTime,
) -> Vec<String> {
    let (Some(schedule), false) = (schedule, suspended) else {
        return Vec::new();
    };
    let Ok(cron) = Cron::parse(schedule) else {
        return Vec::new();
    };
    let zone = timezone
        .and_then(|z| Zone::parse(z).ok())
        .unwrap_or(Zone::UTC);
    cron.occurrences(now, now + time::Duration::days(3_660), zone, NEXT)
        .into_iter()
        .filter_map(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::next_occurrences;

    #[test]
    fn the_next_occurrences_are_read_in_the_jobs_zone() {
        let now = datetime!(2026-12-01 10:00 UTC);
        assert_eq!(
            next_occurrences(Some("0 2 * * *"), Some("Europe/Berlin"), false, now),
            [
                "2026-12-02T01:00:00Z",
                "2026-12-03T01:00:00Z",
                "2026-12-04T01:00:00Z",
                "2026-12-05T01:00:00Z",
                "2026-12-06T01:00:00Z"
            ]
        );
        assert_eq!(
            next_occurrences(Some("@hourly"), None, false, now)[0],
            "2026-12-01T11:00:00Z"
        );
        // Controls: none without a schedule, while suspended, or for one that does not parse.
        assert_eq!(
            next_occurrences(None, None, false, now),
            Vec::<String>::new()
        );
        assert_eq!(
            next_occurrences(Some("@hourly"), None, true, now),
            Vec::<String>::new()
        );
        assert_eq!(
            next_occurrences(Some("61 * * * *"), None, false, now),
            Vec::<String>::new()
        );
    }
}
