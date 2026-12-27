//! `p_builds`: build rows, builder slots and affinity. A build row never holds a credential or a
//! secret: the source is its kind, commit and ref; logs are the last lines after the builder's
//! redaction.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::{OneError, WorkspaceId};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// The columns every read selects.
pub(crate) const COLUMNS: &str = "id, workspace_id, project_id, environment_id, resource_id, ref_key, \
     deployment_id, program_id, strategy, source, fingerprint, reused_from, trust, executor, \
     builder_target_id, slot, handle, platforms, status, images, error, log_tail, trigger, created_by, \
     created_at, started_at, ended_at, log_lines, log_dropped, force_rebuild, no_cache, debug, timeout_secs, \
     parent_id, processes, signature_ref, sbom_summary";

/// The fields `build.*` events carry.
pub(crate) const EVENT_FIELDS: &[&str] = &[
    "id",
    "resource_id",
    "status",
    "deployment_id",
    "error",
    "strategy",
    "duration_ms",
    "reused",
];

/// The most log lines a build row keeps (decision 22: the last 200 for notifications).
pub(crate) const LOG_TAIL_LINES: usize = 200;

/// Statuses a build ends in.
pub(crate) const ENDED: &[&str] = &["succeeded", "failed", "canceled", "skipped"];

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

fn ts(t: Option<OffsetDateTime>) -> Value {
    t.and_then(|t| t.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

/// The topic a workspace's build events go to.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("builds:{workspace}")
}

/// A build as every surface shows it.
pub(crate) fn view(r: &PgRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<String, _>("id")?,
        "resource_id": r.try_get::<String, _>("resource_id")?,
        "project_id": r.try_get::<String, _>("project_id")?,
        "environment_id": r.try_get::<String, _>("environment_id")?,
        "ref_key": r.try_get::<String, _>("ref_key")?,
        "deployment_id": r.try_get::<Option<String>, _>("deployment_id")?,
        "program_id": r.try_get::<Option<String>, _>("program_id")?,
        "strategy": r.try_get::<String, _>("strategy")?,
        "source": r.try_get::<Value, _>("source")?,
        "fingerprint": r.try_get::<String, _>("fingerprint")?,
        "reused_from": r.try_get::<Option<String>, _>("reused_from")?,
        "trust": r.try_get::<String, _>("trust")?,
        "executor": r.try_get::<Option<String>, _>("executor")?,
        "builder": r.try_get::<Option<String>, _>("builder_target_id")?,
        "platforms": r.try_get::<Vec<String>, _>("platforms")?,
        "status": r.try_get::<String, _>("status")?,
        "images": r.try_get::<Option<Value>, _>("images")?.unwrap_or(Value::Null),
        "error": r.try_get::<Option<String>, _>("error")?,
        "log_tail": r.try_get::<Option<String>, _>("log_tail")?,
        "trigger": r.try_get::<String, _>("trigger")?,
        "log_lines": r.try_get::<i64, _>("log_lines")?,
        "log_dropped": r.try_get::<i64, _>("log_dropped")?,
        "force_rebuild": r.try_get::<bool, _>("force_rebuild")?,
        "no_cache": r.try_get::<bool, _>("no_cache")?,
        "debug": r.try_get::<bool, _>("debug")?,
        "timeout_secs": r.try_get::<i32, _>("timeout_secs")?,
        "parent_id": r.try_get::<Option<String>, _>("parent_id")?,
        "signature_ref": r.try_get::<Option<String>, _>("signature_ref")?,
        "sbom_summary": r.try_get::<Option<Value>, _>("sbom_summary")?,
        "processes": r.try_get::<Vec<String>, _>("processes")?,
        "created_by": r.try_get::<Option<String>, _>("created_by")?,
        "created_at": ts(Some(r.try_get("created_at")?)),
        "started_at": ts(r.try_get("started_at")?),
        "ended_at": ts(r.try_get("ended_at")?),
    }))
}

/// What a build row says, for the deployment pipeline and a cancel.
#[derive(Debug, Clone)]
pub(crate) struct BuildRow {
    pub(crate) workspace: WorkspaceId,
    pub(crate) status: String,
    pub(crate) images: Option<Value>,
    pub(crate) error: Option<String>,
    pub(crate) reused_from: Option<String>,
    pub(crate) program_id: Option<String>,
}

fn build_row(r: &PgRow) -> Result<BuildRow, OneError> {
    let ws: String = r.try_get("workspace_id").map_err(pg)?;
    Ok(BuildRow {
        workspace: ws
            .parse()
            .map_err(|_| OneError::Internal(format!("a build of workspace `{ws}`")))?,
        status: r.try_get("status").map_err(pg)?,
        images: r.try_get("images").map_err(pg)?,
        error: r.try_get("error").map_err(pg)?,
        reused_from: r.try_get("reused_from").map_err(pg)?,
        program_id: r.try_get("program_id").map_err(pg)?,
    })
}

/// One build by id, whatever its workspace (the program and the pipeline know theirs).
pub(crate) async fn row(conn: &mut PgConnection, id: &str) -> Result<Option<BuildRow>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_builds.builds WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(build_row)
    .transpose()
}

/// One build of `workspace`, as surfaces show it.
pub(crate) async fn get(
    pool: &PgPool,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Value, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_builds.builds WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("build {id}")))?;
    view(&row).map_err(pg)
}

/// The newest builds of `workspace` (of one resource when named), before the build `before`.
pub(crate) async fn list(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: Option<&str>,
    before: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_builds.builds
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR resource_id = $2)
            AND ($3::text IS NULL OR id < $3)
          ORDER BY id DESC LIMIT $4"
    )))
    .bind(workspace.to_string())
    .bind(resource)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    rows.iter().map(|r| view(r).map_err(pg)).collect()
}

/// What a new build row holds.
#[derive(Debug)]
pub(crate) struct NewBuild<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) environment_id: &'a str,
    pub(crate) resource_id: &'a str,
    pub(crate) deployment_id: Option<&'a str>,
    pub(crate) request_key: Option<&'a str>,
    pub(crate) strategy: &'a str,
    pub(crate) source: Value,
    pub(crate) platforms: Vec<String>,
    pub(crate) trigger: &'a str,
    pub(crate) created_by: Option<String>,
    pub(crate) trust: &'a str,
    pub(crate) force_rebuild: bool,
    pub(crate) no_cache: bool,
    pub(crate) debug: bool,
    /// The stack build this build is a part of.
    pub(crate) parent_id: Option<&'a str>,
    /// The stack's processes this build makes the image of.
    pub(crate) processes: Vec<String>,
}

/// Inserts a build: `false` when a build of the resource already has the request key.
pub(crate) async fn insert(conn: &mut PgConnection, new: &NewBuild<'_>) -> Result<bool, OneError> {
    let done = sqlx::query(
        "INSERT INTO p_builds.builds (id, workspace_id, project_id, environment_id, resource_id,
             deployment_id, request_key, strategy, source, platforms, status, trigger, created_by,
             trust, force_rebuild, no_cache, debug, parent_id, processes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'queued', $11, $12, $13, $14, $15, $16,
                 $17, $18)
         ON CONFLICT (resource_id, request_key) WHERE request_key IS NOT NULL DO NOTHING",
    )
    .bind(new.id)
    .bind(new.workspace.to_string())
    .bind(new.project_id)
    .bind(new.environment_id)
    .bind(new.resource_id)
    .bind(new.deployment_id)
    .bind(new.request_key)
    .bind(new.strategy)
    .bind(&new.source)
    .bind(&new.platforms)
    .bind(new.trigger)
    .bind(&new.created_by)
    .bind(new.trust)
    .bind(new.force_rebuild)
    .bind(new.no_cache)
    .bind(new.debug)
    .bind(new.parent_id)
    .bind(&new.processes)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// The build of `resource` started with `key`, if any.
pub(crate) async fn by_request_key(
    conn: &mut PgConnection,
    resource: &str,
    key: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar("SELECT id FROM p_builds.builds WHERE resource_id = $1 AND request_key = $2")
        .bind(resource)
        .bind(key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)
}

/// Records the program that runs a build.
pub(crate) async fn set_program(
    conn: &mut PgConnection,
    id: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_builds.builds SET program_id = $2 WHERE id = $1")
        .bind(id)
        .bind(program)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Builds of `workspace` not ended yet.
pub(crate) async fn open_count(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_builds.builds
          WHERE workspace_id = $1 AND status IN ('queued', 'running', 'pushing')",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// The slots in use on `targets`.
pub(crate) async fn used_slots(
    conn: &mut PgConnection,
    targets: &[String],
) -> Result<BTreeMap<String, BTreeSet<u32>>, OneError> {
    let rows: Vec<(String, i32)> =
        sqlx::query_as("SELECT target_id, slot FROM p_builds.slots WHERE target_id = ANY($1)")
            .bind(targets)
            .fetch_all(&mut *conn)
            .await
            .map_err(pg)?;
    let mut out: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (target, slot) in rows {
        if let Ok(slot) = u32::try_from(slot) {
            out.entry(target).or_default().insert(slot);
        }
    }
    Ok(out)
}

/// Claims `slot` of `target` for `build`: `false` when another build holds it.
pub(crate) async fn claim(
    conn: &mut PgConnection,
    target: &str,
    slot: u32,
    build: &str,
) -> Result<bool, OneError> {
    let slot = i32::try_from(slot).map_err(|_| OneError::invalid("a slot number out of range"))?;
    let done = sqlx::query(
        "INSERT INTO p_builds.slots (target_id, slot, build_id) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(target)
    .bind(slot)
    .bind(build)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    if done.rows_affected() == 1 {
        sqlx::query("UPDATE p_builds.builds SET builder_target_id = $2, slot = $3 WHERE id = $1")
            .bind(build)
            .bind(target)
            .bind(slot)
            .execute(&mut *conn)
            .await
            .map_err(pg)?;
        return Ok(true);
    }
    Ok(false)
}

/// Frees the slot `build` holds (none: nothing changes).
pub(crate) async fn release(conn: &mut PgConnection, build: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_builds.slots WHERE build_id = $1")
        .bind(build)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Marks a build running on `executor`, with the executor's handle.
pub(crate) async fn started(
    conn: &mut PgConnection,
    id: &str,
    executor: &str,
    handle: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_builds.builds SET status = 'running', executor = $2, handle = $3,
                started_at = COALESCE(started_at, now())
          WHERE id = $1 AND status IN ('queued', 'running')",
    )
    .bind(id)
    .bind(executor)
    .bind(handle)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Counts a start of the build's job about to be sent to its builder, in its own transaction
/// (the pool's), before the call: the number of this start, 1 for the first. A process redacts the
/// build's text only when it holds the job of every start counted ([`crate::Held`]). 0 when the
/// build is gone: nothing is held, so nothing is kept plain.
pub(crate) async fn start_sends(pool: &PgPool, id: &str) -> Result<u32, OneError> {
    let count: Option<i32> = sqlx::query_scalar(
        "UPDATE p_builds.builds SET start_sends = start_sends + 1,
                start_sent_at = COALESCE(start_sent_at, now())
          WHERE id = $1 RETURNING start_sends",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(count.and_then(|n| u32::try_from(n).ok()).unwrap_or(0))
}

/// Counts a try of build `id`'s start, in its own transaction, before the try composes the job: the
/// tries counted so far, this one with them. A version before this one counts none, so a try at a
/// later attempt than its count follows one that version made. `0` when the build is gone.
pub(crate) async fn build_tries(pool: &PgPool, id: &str) -> Result<u32, OneError> {
    let count: Option<i32> = sqlx::query_scalar(
        "UPDATE p_builds.builds SET build_tries = build_tries + 1 WHERE id = $1
          RETURNING build_tries",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(count.and_then(|n| u32::try_from(n).ok()).unwrap_or(0))
}

/// Marks a stack's build running: its parts are building (it runs on no builder itself).
pub(crate) async fn stack_running(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_builds.builds SET status = 'running', started_at = COALESCE(started_at, now())
          WHERE id = $1 AND status = 'queued'",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Appends log lines, keeping the last [`LOG_TAIL_LINES`].
pub(crate) async fn append_log(
    conn: &mut PgConnection,
    id: &str,
    lines: &[String],
) -> Result<(), OneError> {
    if lines.is_empty() {
        return Ok(());
    }
    let old: Option<String> =
        sqlx::query_scalar("SELECT log_tail FROM p_builds.builds WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?
            .flatten();
    let mut all: Vec<&str> = old
        .as_deref()
        .map(|o| o.lines().collect())
        .unwrap_or_default();
    all.extend(lines.iter().map(String::as_str));
    let start = all.len().saturating_sub(LOG_TAIL_LINES);
    let tail = all[start..].join("\n");
    sqlx::query("UPDATE p_builds.builds SET log_tail = $2 WHERE id = $1")
        .bind(id)
        .bind(tail)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Ends a build (`succeeded`, `failed`, `canceled`, `skipped`); an ended build stays as it ended.
/// `true` when this call ended it.
pub(crate) async fn finish(
    conn: &mut PgConnection,
    id: &str,
    status: &str,
    images: Option<&Value>,
    error: Option<&str>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_builds.builds SET status = $2, images = COALESCE($3, images), error = $4,
                ended_at = now()
          WHERE id = $1 AND status IN ('queued', 'running', 'pushing')",
    )
    .bind(id)
    .bind(status)
    .bind(images)
    .bind(error)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Records a build's fingerprint and time limit (the plan step).
pub(crate) async fn set_plan(
    conn: &mut PgConnection,
    id: &str,
    fingerprint: &str,
    timeout_secs: u32,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_builds.builds SET fingerprint = $2, timeout_secs = $3 WHERE id = $1")
        .bind(id)
        .bind(fingerprint)
        .bind(i32::try_from(timeout_secs).unwrap_or(i32::MAX))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// The newest succeeded build of `resource` with `fingerprint` and the same trust (not
/// `except`): `(id, images)`. An untrusted build's images never stand in for a trusted one.
pub(crate) async fn reusable(
    conn: &mut PgConnection,
    resource: &str,
    fingerprint: &str,
    except: &str,
    trust: &str,
) -> Result<Option<(String, Value)>, OneError> {
    let row: Option<(String, Option<Value>)> = sqlx::query_as(
        "SELECT id, images FROM p_builds.builds
          WHERE resource_id = $1 AND fingerprint = $2 AND status = 'succeeded' AND id <> $3
            AND fingerprint <> '' AND signature_ref IS NOT NULL AND trust = $4
          ORDER BY ended_at DESC NULLS LAST LIMIT 1",
    )
    .bind(resource)
    .bind(fingerprint)
    .bind(except)
    .bind(trust)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(row.and_then(|(id, images)| images.map(|i| (id, i))))
}

/// Records where the signature of a build's image is and its SBOM in brief (the `attest` step).
pub(crate) async fn set_attestations(
    conn: &mut PgConnection,
    id: &str,
    signature: Option<&str>,
    sbom: Option<&Value>,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_builds.builds SET signature_ref = $2, sbom_summary = $3 WHERE id = $1")
        .bind(id)
        .bind(signature)
        .bind(sbom)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Ends a build as a reuse of `from`'s images (with its signature and SBOM summary): `true` when
/// this call ended it.
pub(crate) async fn finish_reused(
    conn: &mut PgConnection,
    id: &str,
    from: &str,
    images: &Value,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_builds.builds SET status = 'succeeded', images = $3, reused_from = $2,
                ended_at = now(), log_tail = 'reused the images of ' || $2,
                (signature_ref, sbom_summary) =
                  (SELECT b.signature_ref, b.sbom_summary FROM p_builds.builds b WHERE b.id = $2)
          WHERE id = $1 AND status IN ('queued', 'running', 'pushing')",
    )
    .bind(id)
    .bind(from)
    .bind(images)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// The deployment a build serves, if any.
pub(crate) async fn deployment_of(
    conn: &mut PgConnection,
    id: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar("SELECT deployment_id FROM p_builds.builds WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)
        .map(Option::flatten)
}

/// The builder that last built `resource`.
pub(crate) async fn affinity(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar("SELECT target_id FROM p_builds.affinity WHERE resource_id = $1")
        .bind(resource)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)
}

/// Records that `target` built `resource` last.
pub(crate) async fn set_affinity(
    conn: &mut PgConnection,
    resource: &str,
    target: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_builds.affinity (resource_id, target_id) VALUES ($1, $2)
         ON CONFLICT (resource_id) DO UPDATE SET target_id = EXCLUDED.target_id, at = now()",
    )
    .bind(resource)
    .bind(target)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}
