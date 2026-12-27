//! `p_jobs.runs`: every run, one-off or scheduled. A row never holds a variable's value or a run's
//! input: the command as asked, where it ran, how it ended and the last lines of its output (the
//! target's redaction, at most 4 KiB).

use ever_one_core::{OneError, WorkspaceId};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The columns every read selects.
pub(crate) const COLUMNS: &str = "id, job_id, workspace_id, project_id, environment_id, resource_id, \
     kind, trigger, attempt, run_key, process, command, status, exit_code, reason, error, target_id, \
     node_or_pod, release_id, tail, deadline_s, requested_by, program_id, started_at, ended_at, \
     created_at";

/// The fields a `job.run.*` event carries (spec 040 decision 25: never a variable or the output).
pub(crate) const EVENT_FIELDS: &[&str] = &[
    "run_id",
    "job_id",
    "resource_id",
    "status",
    "exit_code",
    "reason",
    "started_at",
    "ended_at",
];

/// The statuses a run ends in.
pub(crate) const ENDED: &[&str] = &[
    "succeeded",
    "failed",
    "timed_out",
    "canceled",
    "replaced",
    "skipped",
    "missed",
];

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

pub(crate) fn ts(t: Option<OffsetDateTime>) -> Value {
    t.and_then(|t| t.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

/// The topic a workspace's run events go to.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("jobs:{workspace}")
}

/// A run as every surface shows it.
pub(crate) fn view(r: &PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "job_id": r.try_get::<Option<String>, _>("job_id")?,
        "resource_id": r.try_get::<Option<String>, _>("resource_id")?,
        "project_id": r.try_get::<Option<String>, _>("project_id")?,
        "environment_id": r.try_get::<Option<String>, _>("environment_id")?,
        "kind": r.try_get::<String, _>("kind")?,
        "trigger": r.try_get::<String, _>("trigger")?,
        "attempt": r.try_get::<i32, _>("attempt")?,
        "process": r.try_get::<Option<String>, _>("process")?,
        "command": r.try_get::<Value, _>("command")?,
        "status": r.try_get::<String, _>("status")?,
        "exit_code": r.try_get::<Option<i32>, _>("exit_code")?,
        "reason": r.try_get::<Option<String>, _>("reason")?,
        "error": r.try_get::<Option<String>, _>("error")?,
        "target_id": r.try_get::<Option<String>, _>("target_id")?,
        "placement": r.try_get::<Option<String>, _>("node_or_pod")?,
        "release_id": r.try_get::<Option<String>, _>("release_id")?,
        "tail": r.try_get::<Option<String>, _>("tail")?,
        "deadline_s": r.try_get::<i32, _>("deadline_s")?,
        "requested_by": r.try_get::<Option<String>, _>("requested_by")?,
        "program_id": r.try_get::<Option<String>, _>("program_id")?,
        "started_at": ts(r.try_get("started_at")?),
        "ended_at": ts(r.try_get("ended_at")?),
        "created_at": ts(Some(r.try_get("created_at")?)),
    }))
}

/// A run about to start.
pub(crate) struct NewRun<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project: Option<&'a str>,
    pub(crate) environment: Option<&'a str>,
    pub(crate) resource: &'a str,
    pub(crate) trigger: &'a str,
    pub(crate) request_key: Option<&'a str>,
    pub(crate) process: Option<&'a str>,
    pub(crate) command: &'a [String],
    pub(crate) target: &'a str,
    pub(crate) release: Option<&'a str>,
    pub(crate) deadline_s: u32,
    pub(crate) requested_by: Option<&'a str>,
    /// The job it is a run of (a run now, `jobs.trigger`), when it is one.
    pub(crate) job: Option<&'a str>,
}

/// Inserts `run` as `pending`. Its run key is its id: the target's idempotency key.
pub(crate) async fn insert(conn: &mut PgConnection, run: &NewRun<'_>) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_jobs.runs (id, workspace_id, project_id, environment_id, resource_id, kind,
             trigger, run_key, request_key, process, command, status, target_id, release_id,
             deadline_s, requested_by, job_id)
         VALUES ($1, $2, $3, $4, $5, 'user', $6, $1, $7, $8, $9, 'pending', $10, $11, $12, $13,
                 $14)",
    )
    .bind(run.id)
    .bind(run.workspace.to_string())
    .bind(run.project)
    .bind(run.environment)
    .bind(run.resource)
    .bind(run.trigger)
    .bind(run.request_key)
    .bind(run.process)
    .bind(json!(run.command))
    .bind(run.target)
    .bind(run.release)
    .bind(i32::try_from(run.deadline_s).unwrap_or(i32::MAX))
    .bind(run.requested_by)
    .bind(run.job)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The run a request key started already, in `resource`. Holds the key until the transaction
/// ends, so two requests with one key start one run.
pub(crate) async fn by_request_key(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource: &str,
    key: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("p_jobs.runs:{workspace}:{resource}:{key}"))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    sqlx::query_scalar(
        "SELECT id FROM p_jobs.runs
          WHERE workspace_id = $1 AND resource_id = $2 AND request_key = $3",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)
}

/// Remembers the program that runs `run`.
pub(crate) async fn set_program(
    conn: &mut PgConnection,
    run: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_jobs.runs SET program_id = $2 WHERE id = $1")
        .bind(run)
        .bind(program)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// One run of the workspace.
pub(crate) async fn get(
    pool: &PgPool,
    workspace: WorkspaceId,
    run: &str,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_jobs.runs WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(run)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("run {run}")))?;
    view(&row).map_err(pg)
}

/// Which runs [`list`] answers: of one resource, or of one job, when named.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Of<'a> {
    pub(crate) resource: Option<&'a str>,
    pub(crate) job: Option<&'a str>,
}

/// The workspace's runs, newest first (of one resource, or one job, when named), user runs only.
pub(crate) async fn list(
    pool: &PgPool,
    workspace: WorkspaceId,
    of: Of<'_>,
    before: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_jobs.runs
          WHERE workspace_id = $1 AND kind = 'user'
            AND ($2::text IS NULL OR resource_id = $2)
            AND ($3::text IS NULL OR id < $3)
            AND ($5::text IS NULL OR job_id = $5)
          ORDER BY id DESC LIMIT $4"
    )))
    .bind(workspace.to_string())
    .bind(of.resource)
    .bind(before)
    .bind(limit.clamp(1, 100))
    .bind(of.job)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter().map(|r| view(r).map_err(pg)).collect()
}

/// What a run's row says, for the program and a cancel.
#[derive(Debug, Clone)]
pub(crate) struct RunRow {
    pub(crate) workspace: WorkspaceId,
    pub(crate) status: String,
    pub(crate) program_id: Option<String>,
}

/// The run `run` (of any workspace), for the program.
pub(crate) async fn row(pool: &PgPool, run: &str) -> Result<Option<RunRow>, OneError> {
    let row = sqlx::query("SELECT workspace_id, status, program_id FROM p_jobs.runs WHERE id = $1")
        .bind(run)
        .fetch_optional(pool)
        .await
        .map_err(pg)?;
    row.map(|r| {
        let ws: String = r.try_get("workspace_id").map_err(pg)?;
        Ok(RunRow {
            workspace: ws
                .parse()
                .map_err(|_| OneError::Internal(format!("a run of workspace `{ws}`")))?,
            status: r.try_get("status").map_err(pg)?,
            program_id: r.try_get("program_id").map_err(pg)?,
        })
    })
    .transpose()
}

/// The run started on its target.
pub(crate) async fn started(
    conn: &mut PgConnection,
    run: &str,
    placement: Option<&str>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_jobs.runs SET status = 'running', node_or_pod = $2,
                started_at = COALESCE(started_at, now())
          WHERE id = $1 AND status = 'pending'",
    )
    .bind(run)
    .bind(placement)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// The last 4 KiB of `text` at most, cut at a character's boundary.
pub(crate) fn last_bytes(text: &str) -> String {
    let mut start = text.len().saturating_sub(4096);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// How a run ended.
pub(crate) struct Ended<'a> {
    pub(crate) status: &'a str,
    pub(crate) exit_code: Option<i32>,
    pub(crate) reason: Option<&'a str>,
    pub(crate) error: Option<&'a str>,
    pub(crate) tail: Option<&'a str>,
    /// When the target says it started (milliseconds since the Unix epoch).
    pub(crate) started_at_ms: Option<i64>,
}

/// Records how `run` ended; an ended run stays as it ended (answers `false`). Its start is the
/// one the target said, else the moment it was seen running, else now when it ran (it has an exit
/// code, or succeeded or timed out); a run that never started (it could not, or nothing is known
/// of it) keeps none.
pub(crate) async fn ended(
    conn: &mut PgConnection,
    run: &str,
    end: &Ended<'_>,
) -> Result<bool, OneError> {
    let tail = end.tail.map(last_bytes);
    let done = sqlx::query(
        "UPDATE p_jobs.runs SET status = $2, exit_code = $3, reason = $4, error = $5, tail = $6,
                started_at = COALESCE(started_at, to_timestamp($7::double precision / 1000),
                    CASE WHEN $3::int IS NOT NULL OR $2 IN ('succeeded', 'timed_out')
                         THEN now() END),
                ended_at = now()
          WHERE id = $1 AND status IN ('pending', 'running')",
    )
    .bind(run)
    .bind(end.status)
    .bind(end.exit_code)
    .bind(end.reason)
    .bind(end.error)
    .bind(tail)
    .bind(end.started_at_ms)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// The fields of the event of `run` (by [`EVENT_FIELDS`]).
pub(crate) async fn event(conn: &mut PgConnection, run: &str) -> Result<Value, OneError> {
    let r = sqlx::query(
        "SELECT id, job_id, resource_id, status, exit_code, reason, started_at, ended_at
           FROM p_jobs.runs WHERE id = $1",
    )
    .bind(run)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(json!({
        "run_id": r.try_get::<String, _>("id").map_err(pg)?,
        "job_id": r.try_get::<Option<String>, _>("job_id").map_err(pg)?,
        "resource_id": r.try_get::<Option<String>, _>("resource_id").map_err(pg)?,
        "status": r.try_get::<String, _>("status").map_err(pg)?,
        "exit_code": r.try_get::<Option<i32>, _>("exit_code").map_err(pg)?,
        "reason": r.try_get::<Option<String>, _>("reason").map_err(pg)?,
        "started_at": ts(r.try_get("started_at").map_err(pg)?),
        "ended_at": ts(r.try_get("ended_at").map_err(pg)?),
    }))
}

/// Makes `run` (of `occurrence_ms`, attempt `attempt`) `job`'s `last_run_id` unless the job's
/// newest run is of a later occurrence or attempt.
///
/// # Errors
/// Storage failures.
pub(crate) async fn newest(
    conn: &mut PgConnection,
    job: &str,
    run: &str,
    occurrence_ms: i64,
    attempt: i32,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_jobs.jobs j SET last_run_id = $2, updated_at = now()
          WHERE j.id = $1 AND (j.last_run_id IS NULL OR NOT EXISTS (
                SELECT 1 FROM p_jobs.runs r WHERE r.id = j.last_run_id
                   AND (r.occurrence, r.attempt) > (to_timestamp($3::double precision / 1000), $4)))",
    )
    .bind(job)
    .bind(run)
    .bind(occurrence_ms)
    .bind(attempt)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}
