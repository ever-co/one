//! Deployment rows and the pointers of each environment and preview ref.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::{DbError, PgConnection};
use ever_one_deploy_api::{DeployStatus, DeployUpdate};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// A deployment as the API shows it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Deployment {
    /// `dpl_<id>` — never the render id.
    pub id: String,
    /// Project id.
    pub project_id: String,
    /// Project slug (filled for lists).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Environment.
    pub env: String,
    /// Target id.
    pub target: String,
    /// What was asked for.
    pub git_ref: Option<String>,
    /// The preview ref this deployment serves (`branch:feature/x`, `pr:42`, …; spec 001 D17), when
    /// it is a per-ref preview.
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The commit built.
    pub commit: Option<String>,
    /// The immutable render.
    pub render_id: Option<String>,
    /// Lifecycle.
    pub status: String,
    /// The URL, only once known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// URL readiness, separate from status (R75).
    pub provisioning: Value,
    /// `console`, `cli`, `api`.
    pub source: String,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Became ready.
    #[serde(with = "time::serde::rfc3339::option")]
    pub ready_at: Option<OffsetDateTime>,
    /// The release of its render (`rel_…`, spec 022 / H01 decision 16), once recorded; rows
    /// from before the resource model have none (and do not show the field).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_id: Option<String>,
    /// The resource this row is a rollout of (`res_…`, spec 024 / H03 decision 13). A Zero
    /// render's row has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// The durable program carrying a rollout out (`prg_…`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_id: Option<String>,
    /// Why a rollout failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What started a pipeline (spec 031 / H10 decision 3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// What the trigger said (commit, message head, author, ref, digest, hook).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_detail: Option<Value>,
    /// The build that made its images.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// The steps a pipeline went through, each with when it began.
    #[serde(skip_serializing_if = "is_empty_list")]
    pub phases: Value,
    /// What a person should know about it: its pre-deploy snapshots, a `post` command that
    /// failed with `continue` (spec 031).
    #[serde(skip_serializing_if = "is_empty_list")]
    pub notes: Value,
}

fn is_empty_list(v: &Value) -> bool {
    v.as_array().is_none_or(Vec::is_empty)
}

pub(crate) const COLUMNS: &str = "id, project_id, env, ref_key, target, git_ref, commit_sha, render_id, status, url, pending_reason, source, created_at, ready_at, release_id, resource_id, program_id, message, trigger, trigger_detail, build_id, phases, notes";

pub(crate) fn row(r: &sqlx::postgres::PgRow) -> Result<Deployment, OneError> {
    let url: Option<String> = r.try_get("url").map_err(pg)?;
    let reason: Option<String> = r.try_get("pending_reason").map_err(pg)?;
    let resource_id: Option<String> = r.try_get("resource_id").map_err(pg)?;
    let provisioning = match (&url, reason) {
        (Some(u), _) => json!({ "status": "provisioned", "url": u }),
        // A rollout publishes nothing: its resource's routes carry the addresses (spec H06).
        (None, _) if resource_id.is_some() => json!({ "status": "not-applicable" }),
        (None, Some(reason)) => json!({ "status": "pending", "reason": reason }),
        (None, None) => json!({ "status": "pending", "reason": "publish-not-run" }),
    };
    Ok(Deployment {
        id: r.try_get("id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        project: None,
        env: r.try_get("env").map_err(pg)?,
        target: r.try_get("target").map_err(pg)?,
        git_ref: r.try_get("git_ref").map_err(pg)?,
        preview: Some(r.try_get::<String, _>("ref_key").map_err(pg)?).filter(|k| !k.is_empty()),
        commit: r.try_get("commit_sha").map_err(pg)?,
        render_id: r.try_get("render_id").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        url,
        provisioning,
        source: r.try_get("source").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        ready_at: r.try_get("ready_at").map_err(pg)?,
        release_id: r.try_get("release_id").map_err(pg)?,
        resource_id,
        program_id: r.try_get("program_id").map_err(pg)?,
        message: r.try_get("message").map_err(pg)?,
        trigger: r.try_get("trigger").map_err(pg)?,
        trigger_detail: r.try_get("trigger_detail").map_err(pg)?,
        build_id: r.try_get("build_id").map_err(pg)?,
        phases: r.try_get("phases").map_err(pg)?,
        notes: r.try_get("notes").map_err(pg)?,
    })
}

/// A new row.
pub(crate) struct NewDeployment<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) env: &'a str,
    pub(crate) ref_key: &'a str,
    pub(crate) target: &'a str,
    pub(crate) git_ref: Option<&'a str>,
    pub(crate) source: &'a str,
    pub(crate) created_by: Option<String>,
}

pub(crate) async fn insert(conn: &mut PgConnection, d: &NewDeployment<'_>) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deployments.deployments
            (id, workspace_id, project_id, env, target, git_ref, status, source, created_by, ref_key)
         VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9)",
    )
    .bind(d.id)
    .bind(d.workspace.to_string())
    .bind(d.project_id)
    .bind(d.env)
    .bind(d.target)
    .bind(d.git_ref)
    .bind(d.source)
    .bind(&d.created_by)
    .bind(d.ref_key)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Deployment, OneError> {
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_deployments.deployments WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("deployment"))?;
    row(&r)
}

/// Applies a target's report under the lifecycle rules: a terminal status is sticky, a URL, a
/// render id and a commit are learned once (a render id another deployment of the project already
/// holds is not), `ready_at` is set on the first `ready`, and a known URL clears the pending
/// reason. Returns the row after, its workspace, and whether this report made it ready.
pub(crate) async fn apply(
    conn: &mut PgConnection,
    id: &str,
    u: &DeployUpdate,
) -> Result<Option<(WorkspaceId, Deployment, bool)>, OneError> {
    let reason = u
        .pending_reason
        .as_deref()
        .filter(|r| ever_one_deploy_api::PENDING_REASONS.contains(r))
        .or(u.pending_reason.as_ref().map(|_| "publish-not-run"));
    // The status before is read in a join, which runs before the write: a CTE read only from
    // `RETURNING` runs after it, and its `FOR UPDATE` then skips the row this statement changed.
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_deployments.deployments d SET
            status = CASE WHEN status IN ('ready', 'error', 'canceled') THEN status
                          ELSE COALESCE($2, status) END,
            commit_sha = COALESCE(commit_sha, $3),
            render_id = COALESCE(render_id, CASE WHEN EXISTS (
                SELECT 1 FROM p_deployments.deployments o
                 WHERE o.project_id = d.project_id AND o.render_id = $4 AND o.id <> d.id)
                THEN NULL ELSE $4 END),
            url = COALESCE(url, $5),
            pending_reason = CASE WHEN COALESCE(url, $5) IS NOT NULL THEN NULL
                                  ELSE COALESCE($6, pending_reason) END,
            ready_at = CASE WHEN ready_at IS NULL AND status NOT IN ('ready', 'error', 'canceled')
                             AND $2 = 'ready' THEN now() ELSE ready_at END,
            updated_at = now()
          FROM (SELECT id AS before_id, status AS was FROM p_deployments.deployments
                 WHERE id = $1 FOR UPDATE) b
          WHERE d.id = b.before_id
          RETURNING workspace_id, b.was, {COLUMNS}"
    )))
    .bind(id)
    .bind(u.status.map(DeployStatus::as_str))
    .bind(&u.commit)
    .bind(&u.render_id)
    .bind(&u.url)
    .bind(reason)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some(r) = r else { return Ok(None) };
    let ws: String = r.try_get("workspace_id").map_err(pg)?;
    let ws = ws
        .parse()
        .map_err(|_| OneError::internal("bad workspace id"))?;
    let was: Option<String> = r.try_get("was").map_err(pg)?;
    let d = row(&r)?;
    let became_ready = d.status == "ready" && was.as_deref() != Some("ready");
    Ok(Some((ws, d, became_ready)))
}

/// Serialises everything that moves one pointer (going live, promote, rollback) for the rest of
/// the transaction: the check, the target's re-point and the pointer write happen as one step, so
/// the site and the pointer always agree. Waits at most 30 s for another move of the same alias.
pub(crate) async fn lock_alias(
    conn: &mut PgConnection,
    project_id: &str,
    env: &str,
    ref_key: &str,
) -> Result<(), OneError> {
    sqlx::query("SET LOCAL lock_timeout = '30s'")
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || '|' || $2 || '|' || $3, 0))")
        .bind(project_id)
        .bind(env)
        .bind(ref_key)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Whether a deployment that just became ready must not go live: a newer one already serves the
/// alias (an older build that finished late never replaces it), or the alias was rolled back after
/// this deployment was created (a rollback is not undone by a build that was already running).
pub(crate) async fn superseded(
    conn: &mut PgConnection,
    project_id: &str,
    env: &str,
    ref_key: &str,
    id: &str,
) -> Result<bool, OneError> {
    Ok(sqlx::query(
        "SELECT 1 FROM p_deployments.pointers p
           JOIN p_deployments.deployments cur ON cur.id = p.deployment_id
           JOIN p_deployments.deployments me ON me.id = $3
          WHERE p.project_id = $1 AND p.env = $2 AND p.ref_key = $4 AND cur.id <> me.id
            AND ((cur.created_at, cur.id) > (me.created_at, me.id)
                 OR (p.rolled_back AND me.created_at < p.updated_at))",
    )
    .bind(project_id)
    .bind(env)
    .bind(id)
    .bind(ref_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .is_some())
}

pub(crate) async fn set_pointer(
    conn: &mut PgConnection,
    project_id: &str,
    env: &str,
    ref_key: &str,
    deployment: &str,
    rolled_back: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deployments.pointers (project_id, env, ref_key, deployment_id, rolled_back, updated_at)
         VALUES ($1, $2, $5, $3, $4, now())
         ON CONFLICT (project_id, env, ref_key) DO UPDATE
           SET deployment_id = EXCLUDED.deployment_id, rolled_back = EXCLUDED.rolled_back,
               updated_at = now()",
    )
    .bind(project_id)
    .bind(env)
    .bind(deployment)
    .bind(rolled_back)
    .bind(ref_key)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Forgets the pointer of a preview ref whose site was removed (never an environment's), but only
/// while it still points at the render that was removed: a redeploy that raced the removal keeps
/// its pointer. Returns whether one went.
pub(crate) async fn remove_preview_pointer(
    conn: &mut PgConnection,
    project_id: &str,
    env: &str,
    ref_key: &str,
    render_id: &str,
) -> Result<bool, OneError> {
    if ref_key.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query(
        "DELETE FROM p_deployments.pointers p USING p_deployments.deployments d
          WHERE p.project_id = $1 AND p.env = $2 AND p.ref_key = $3
            AND d.id = p.deployment_id AND d.render_id = $4",
    )
    .bind(project_id)
    .bind(env)
    .bind(ref_key)
    .bind(render_id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        > 0)
}

/// One environment's pointer.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pointer {
    /// Environment.
    pub env: String,
    /// The preview ref, for a per-ref preview (spec 001 D17).
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// What is serving.
    pub current: Option<Deployment>,
    /// The newest deployment, whatever its status.
    pub latest: Option<Deployment>,
    /// Serving an older render than the newest ready one (after a rollback).
    pub rolled_back: bool,
}

pub(crate) async fn pointers(
    conn: &mut PgConnection,
    project_id: &str,
) -> Result<Vec<Pointer>, OneError> {
    // Every environment deployed to, then every preview ref that serves or is being built (a ref
    // whose site was removed drops out with its pointer).
    let aliases: Vec<(String, String)> = sqlx::query(
        "SELECT env, ref_key FROM p_deployments.deployments
          WHERE project_id = $1 AND ref_key = '' AND resource_id IS NULL
         UNION
         SELECT env, ref_key FROM p_deployments.pointers WHERE project_id = $1 AND ref_key <> ''
         UNION
         SELECT env, ref_key FROM p_deployments.deployments
          WHERE project_id = $1 AND ref_key <> '' AND status IN ('queued', 'building')
            AND resource_id IS NULL
         ORDER BY 1, 2",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .filter_map(|r| Some((r.try_get("env").ok()?, r.try_get("ref_key").ok()?)))
    .collect();
    let mut out = Vec::with_capacity(aliases.len());
    for (env, ref_key) in aliases {
        let pointer = sqlx::query(
            "SELECT deployment_id, rolled_back FROM p_deployments.pointers
              WHERE project_id = $1 AND env = $2 AND ref_key = $3",
        )
        .bind(project_id)
        .bind(&env)
        .bind(&ref_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        let (current_id, rolled_back) = match pointer {
            Some(p) => (
                Some(p.try_get::<String, _>("deployment_id").map_err(pg)?),
                p.try_get::<bool, _>("rolled_back").map_err(pg)?,
            ),
            None => (None, false),
        };
        let current = match current_id {
            Some(id) => sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLUMNS} FROM p_deployments.deployments WHERE id = $1"
            )))
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?
            .as_ref()
            .map(row)
            .transpose()?,
            None => None,
        };
        let latest = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM p_deployments.deployments
              WHERE project_id = $1 AND env = $2 AND ref_key = $3 AND resource_id IS NULL
              ORDER BY created_at DESC, id DESC LIMIT 1"
        )))
        .bind(project_id)
        .bind(&env)
        .bind(&ref_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?
        .as_ref()
        .map(row)
        .transpose()?;
        out.push(Pointer {
            env,
            preview: Some(ref_key).filter(|k| !k.is_empty()),
            current,
            latest,
            rolled_back,
        });
    }
    Ok(out)
}

/// Records the release of a deployment's render, once (spec 022 / H01 decision 16).
pub(crate) async fn set_release(
    conn: &mut PgConnection,
    id: &str,
    release_id: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deployments.deployments SET release_id = $2
          WHERE id = $1 AND release_id IS NULL",
    )
    .bind(id)
    .bind(release_id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

// ── rollouts (spec 024 / H03 decision 13) ───────────────────────────────────

/// A new rollout row.
pub(crate) struct NewRollout<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) env: &'a str,
    pub(crate) target: &'a str,
    pub(crate) release_id: &'a str,
    pub(crate) resource_id: &'a str,
    pub(crate) source: &'a str,
    pub(crate) created_by: Option<String>,
}

pub(crate) async fn insert_rollout(
    conn: &mut PgConnection,
    d: &NewRollout<'_>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deployments.deployments
            (id, workspace_id, project_id, env, target, status, source, created_by, ref_key,
             release_id, resource_id)
         VALUES ($1, $2, $3, $4, $5, 'queued', $6, $7, '', $8, $9)",
    )
    .bind(d.id)
    .bind(d.workspace.to_string())
    .bind(d.project_id)
    .bind(d.env)
    .bind(d.target)
    .bind(d.source)
    .bind(&d.created_by)
    .bind(d.release_id)
    .bind(d.resource_id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records the program that carries a rollout out.
pub(crate) async fn set_program(
    conn: &mut PgConnection,
    id: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_deployments.deployments SET program_id = $2 WHERE id = $1")
        .bind(id)
        .bind(program)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Records why a rollout failed (the first reason stays).
pub(crate) async fn set_message(
    conn: &mut PgConnection,
    id: &str,
    message: &str,
) -> Result<(), OneError> {
    let message: String = message.chars().take(1000).collect();
    sqlx::query(
        "UPDATE p_deployments.deployments SET message = $2 WHERE id = $1 AND message IS NULL",
    )
    .bind(id)
    .bind(message)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A rollout runs on the target its resource was placed on when it resolved, which a move
/// between its start and its turn may have changed.
pub(crate) async fn set_target(
    conn: &mut PgConnection,
    id: &str,
    target: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deployments.deployments SET target = $2
          WHERE id = $1 AND target IS DISTINCT FROM $2 AND resource_id IS NOT NULL",
    )
    .bind(id)
    .bind(target)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A rollout's release went live delivered (spec 028 decision 29): handed on to a system nothing
/// observes, so its row stays `unknown`. It counts as live from now (`ready_at`, which only this
/// sets on an `unknown` row), and its message says how it was delivered.
pub(crate) async fn set_delivered(
    conn: &mut PgConnection,
    id: &str,
    how: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deployments.deployments
            SET ready_at = COALESCE(ready_at, now()),
                message = $2, updated_at = now()
          WHERE id = $1 AND status = 'unknown'",
    )
    .bind(id)
    .bind(format!("delivered ({how}); nothing observes it running"))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The release that last went live for `resource` and its target: its newest `ready` deployment,
/// or a newer delivered one (`unknown` with `ready_at`, [`set_delivered`]).
pub(crate) async fn live_rollout(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<Option<(String, String)>, OneError> {
    let row = sqlx::query(
        "SELECT release_id, target FROM p_deployments.deployments
          WHERE resource_id = $1 AND release_id IS NOT NULL
            AND (status = 'ready' OR (status = 'unknown' AND ready_at IS NOT NULL))
          ORDER BY ready_at DESC, id DESC LIMIT 1",
    )
    .bind(resource)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok((
            r.try_get("release_id").map_err(pg)?,
            r.try_get("target").map_err(pg)?,
        ))
    })
    .transpose()
}

// ── pipelines (spec 031 / H10 decisions 3, 4) ───────────────────────────────

/// The statuses a pipeline's deployment can end in: sticky, as a site's terminal statuses are.
/// `unknown` is a release delivered and unobserved (spec 028 decision 29): live, never `ready`.
pub(crate) const PIPELINE_TERMINAL: [&str; 8] = [
    "ready",
    "unknown",
    "error",
    "canceled",
    "rolled_back",
    "superseded",
    "skipped",
    "rejected",
];

/// A new pipeline row.
pub(crate) struct NewPipeline<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) env: &'a str,
    pub(crate) target: &'a str,
    pub(crate) resource_id: &'a str,
    pub(crate) trigger: &'a str,
    pub(crate) trigger_detail: &'a Value,
    pub(crate) release_id: Option<&'a str>,
    pub(crate) commit: Option<&'a str>,
    pub(crate) request_key: Option<&'a str>,
    pub(crate) source: &'a str,
    pub(crate) created_by: Option<String>,
}

/// Inserts a pipeline's row; `false` when a row of the resource already holds `request_key`.
pub(crate) async fn insert_pipeline(
    conn: &mut PgConnection,
    d: &NewPipeline<'_>,
) -> Result<bool, OneError> {
    let inserted = sqlx::query(
        "INSERT INTO p_deployments.deployments
            (id, workspace_id, project_id, env, target, status, source, created_by, ref_key,
             release_id, resource_id, trigger, trigger_detail, commit_sha, request_key)
         VALUES ($1, $2, $3, $4, $5, 'queued', $6, $7, '', $8, $9, $10, $11, $12, $13)
         ON CONFLICT (resource_id, request_key)
            WHERE resource_id IS NOT NULL AND request_key IS NOT NULL DO NOTHING",
    )
    .bind(d.id)
    .bind(d.workspace.to_string())
    .bind(d.project_id)
    .bind(d.env)
    .bind(d.target)
    .bind(d.source)
    .bind(&d.created_by)
    .bind(d.release_id)
    .bind(d.resource_id)
    .bind(d.trigger)
    .bind(d.trigger_detail)
    .bind(d.commit)
    .bind(d.request_key)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected();
    Ok(inserted == 1)
}

/// The row that holds `request_key` for `resource`, with its program.
pub(crate) async fn by_request_key(
    conn: &mut PgConnection,
    resource: &str,
    request_key: &str,
) -> Result<Option<(String, Option<String>, String)>, OneError> {
    let row = sqlx::query(
        "SELECT id, program_id, status FROM p_deployments.deployments
          WHERE resource_id = $1 AND request_key = $2",
    )
    .bind(resource)
    .bind(request_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok((
            r.try_get("id").map_err(pg)?,
            r.try_get("program_id").map_err(pg)?,
            r.try_get("status").map_err(pg)?,
        ))
    })
    .transpose()
}

/// Moves a pipeline's row to `status` unless it has ended, records the phase it reached, and
/// learns the build, the release and the reason once. Returns the row after, its workspace, and
/// the status it moved from, when it moved.
#[allow(
    clippy::too_many_arguments,
    reason = "every field a stage may learn, each optional"
)]
pub(crate) async fn set_stage(
    conn: &mut PgConnection,
    id: &str,
    status: &str,
    phase: &str,
    build: Option<&str>,
    release: Option<&str>,
    program: Option<&str>,
    reason: Option<&str>,
) -> Result<Option<(WorkspaceId, Deployment, Option<String>)>, OneError> {
    let terminal: Vec<String> = PIPELINE_TERMINAL.iter().map(|s| (*s).to_owned()).collect();
    let reason: Option<String> = reason.map(|r| r.chars().take(1000).collect());
    // The status before is read in a join, which runs before the write (see `apply`).
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_deployments.deployments SET
            status = $2,
            phases = CASE WHEN phases @> jsonb_build_array(jsonb_build_object('label', $3::text))
                          THEN phases
                          ELSE phases || jsonb_build_array(jsonb_build_object(
                               'label', $3::text, 'at', to_char(now() AT TIME ZONE 'UTC',
                               'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'))) END,
            build_id = COALESCE(build_id, $4),
            release_id = COALESCE(release_id, $5),
            program_id = COALESCE(program_id, $6),
            reason = COALESCE(reason, $7),
            message = COALESCE(message, $7),
            ready_at = CASE WHEN $2 = 'ready' AND ready_at IS NULL THEN now() ELSE ready_at END,
            updated_at = now()
          FROM (SELECT id AS before_id, status AS was FROM p_deployments.deployments
                 WHERE id = $1 FOR UPDATE) b
          WHERE id = b.before_id AND resource_id IS NOT NULL AND NOT (status = ANY($8))
          RETURNING workspace_id, b.was, {COLUMNS}"
    )))
    .bind(id)
    .bind(status)
    .bind(phase)
    .bind(build)
    .bind(release)
    .bind(program)
    .bind(&reason)
    .bind(&terminal)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some(r) = r else { return Ok(None) };
    let ws: String = r.try_get("workspace_id").map_err(pg)?;
    let ws = ws
        .parse()
        .map_err(|_| OneError::internal("bad workspace id"))?;
    let was: Option<String> = r.try_get("was").map_err(pg)?;
    Ok(Some((ws, row(&r)?, was)))
}

/// Points `resource` at `release` (decision 4), remembering the release it ran before.
pub(crate) async fn set_release_pointer(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    resource: &str,
    release: &str,
    deployment: &str,
    rolled_back: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deployments.release_pointers
             (resource_id, workspace_id, release_id, deployment_id, rolled_back)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (resource_id) DO UPDATE SET
             previous_release_id = CASE
                 WHEN p_deployments.release_pointers.release_id = EXCLUDED.release_id
                 THEN p_deployments.release_pointers.previous_release_id
                 ELSE p_deployments.release_pointers.release_id END,
             release_id = EXCLUDED.release_id,
             deployment_id = EXCLUDED.deployment_id,
             rolled_back = EXCLUDED.rolled_back,
             updated_at = now()",
    )
    .bind(resource)
    .bind(workspace.to_string())
    .bind(release)
    .bind(deployment)
    .bind(rolled_back)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

// ── the queue (spec 031 / H10 decision 9) ────────────────────────────────────

/// The statuses of a pipeline that has not reached approval: a newer pipeline supersedes it.
pub(crate) const SUPERSEDABLE: [&str; 3] = ["queued", "building", "releasing"];

/// Serialises the starts of one resource's pipelines until the transaction ends, so the newest
/// start sees every older one.
pub(crate) async fn lock_resource_queue(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<(), OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('p_deployments.pipelines'), hashtext($1))")
        .bind(resource)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// How many of `resource`'s pipelines wait to start.
pub(crate) async fn queued_pipelines(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_deployments.deployments WHERE resource_id = $1 AND status = 'queued'",
    )
    .bind(resource)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Sets (or, with `None`, clears) why a pipeline that has not ended waits: its deploy window
/// (decision 11). `false` when the row has ended.
pub(crate) async fn set_held(
    conn: &mut PgConnection,
    id: &str,
    reason: Option<&str>,
) -> Result<bool, OneError> {
    let terminal: Vec<String> = PIPELINE_TERMINAL.iter().map(|s| (*s).to_owned()).collect();
    let r = sqlx::query(
        "UPDATE p_deployments.deployments SET reason = $2, message = $2, updated_at = now()
          WHERE id = $1 AND resource_id IS NOT NULL AND NOT (status = ANY($3))",
    )
    .bind(id)
    .bind(reason)
    .bind(&terminal)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(r.rows_affected() == 1)
}

/// Whether `resource` has a deployment other than `deployment` that went live: ended `ready`, or
/// delivered (`unknown` with `ready_at`).
pub(crate) async fn deployed_before(
    conn: &mut PgConnection,
    resource: &str,
    deployment: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_deployments.deployments
                         WHERE resource_id = $1 AND id <> $2
                           AND (status = 'ready' OR (status = 'unknown' AND ready_at IS NOT NULL)))",
    )
    .bind(resource)
    .bind(deployment)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Adds a note to a deployment (at most 50 kept, each at most 2,000 characters).
pub(crate) async fn add_note(
    conn: &mut PgConnection,
    id: &str,
    note: &str,
) -> Result<(), OneError> {
    let note: String = note.chars().take(2000).collect();
    sqlx::query(
        "UPDATE p_deployments.deployments
            SET notes = CASE WHEN jsonb_array_length(notes) >= 50 THEN notes
                             ELSE notes || jsonb_build_array($2::text) END,
                updated_at = now()
          WHERE id = $1 AND NOT notes @> jsonb_build_array($2::text)",
    )
    .bind(id)
    .bind(&note)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The automatic rollback's deployment of `original` (spec 031 decision 17): a row of the same
/// resource and target, trigger `auto-rollback`, `parent_id` the original, deploying `release`.
/// Made once per original (its request key); its id.
pub(crate) async fn insert_rollback(
    conn: &mut PgConnection,
    original: &str,
    release: &str,
    id: &str,
) -> Result<String, OneError> {
    let key = format!("auto-rollback:{original}");
    sqlx::query(
        "INSERT INTO p_deployments.deployments
            (id, workspace_id, project_id, env, target, status, source, created_by, ref_key,
             release_id, resource_id, trigger, trigger_detail, request_key, parent_id)
         SELECT $1, o.workspace_id, o.project_id, o.env, o.target, 'queued', 'auto-rollback',
                NULL, '', $2, o.resource_id, 'auto-rollback',
                jsonb_build_object('rolled_back', o.id), $3, o.id
           FROM p_deployments.deployments o WHERE o.id = $4 AND o.resource_id IS NOT NULL
         ON CONFLICT (resource_id, request_key)
            WHERE resource_id IS NOT NULL AND request_key IS NOT NULL DO NOTHING",
    )
    .bind(id)
    .bind(release)
    .bind(&key)
    .bind(original)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    sqlx::query_scalar(
        "SELECT d.id FROM p_deployments.deployments d
           JOIN p_deployments.deployments o ON o.id = $1 AND d.resource_id = o.resource_id
          WHERE d.request_key = $2",
    )
    .bind(original)
    .bind(&key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found("deployment"))
}

/// How the resource's last finished pipeline before `deployment` ended (`ready`, `error` or
/// `rolled_back`; automatic rollbacks are not counted): what a state change compares with.
pub(crate) async fn previous_outcome(
    conn: &mut PgConnection,
    resource: &str,
    deployment: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "SELECT status FROM p_deployments.deployments
          WHERE resource_id = $1 AND id <> $2 AND trigger IS NOT NULL
            AND trigger <> 'auto-rollback' AND status IN ('ready', 'error', 'rolled_back')
          ORDER BY updated_at DESC, id DESC LIMIT 1",
    )
    .bind(resource)
    .bind(deployment)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)
}

/// Keeps the ids of the pre-deploy snapshots a deployment took.
pub(crate) async fn set_snapshots(
    conn: &mut PgConnection,
    id: &str,
    snapshots: &[String],
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deployments.deployments SET snapshots = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(serde_json::json!(snapshots))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The deployment that put the resource's current release live (its last `ready` or delivered
/// one other than `except`, as [`live_rollout`]), and the pre-deploy snapshots it took.
pub(crate) async fn serving_deployment(
    conn: &mut PgConnection,
    resource: &str,
    except: &str,
) -> Result<Option<(String, Vec<String>)>, OneError> {
    let row = sqlx::query(
        "SELECT id, snapshots FROM p_deployments.deployments
          WHERE resource_id = $1 AND id <> $2
            AND (status = 'ready' OR (status = 'unknown' AND ready_at IS NOT NULL))
          ORDER BY ready_at DESC, id DESC LIMIT 1",
    )
    .bind(resource)
    .bind(except)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        let snapshots: Value = r.try_get("snapshots").map_err(pg)?;
        Ok((
            r.try_get("id").map_err(pg)?,
            snapshots
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ))
    })
    .transpose()
}

/// The release the resource served before its current one (decision 18's default target).
pub(crate) async fn previous_release(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<Option<String>, OneError> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT previous_release_id FROM p_deployments.release_pointers WHERE resource_id = $1",
    )
    .bind(resource)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .flatten())
}

/// The pipelines of `resource` that have not ended, oldest first: their deployments and programs.
pub(crate) async fn open_pipelines(
    conn: &mut PgConnection,
    resource: &str,
) -> Result<Vec<(String, String)>, OneError> {
    let terminal: Vec<String> = PIPELINE_TERMINAL.iter().map(|s| (*s).to_owned()).collect();
    sqlx::query_as(
        "SELECT id, program_id FROM p_deployments.deployments
          WHERE resource_id = $1 AND program_id IS NOT NULL AND NOT (status = ANY($2))
          ORDER BY created_at, id",
    )
    .bind(resource)
    .bind(&terminal)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// Keeps what a deployment waiting for approval needs (decision 22).
pub(crate) async fn set_approval(
    conn: &mut PgConnection,
    id: &str,
    approval: &Value,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deployments.deployments SET approval = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(approval)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A deployment's decisions: approvals by others than its requester, and whether any rejected.
pub(crate) async fn decisions(conn: &mut PgConnection, id: &str) -> Result<(u32, bool), OneError> {
    let (approvals, rejected): (i64, bool) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE a.decision = 'approve'
                                   AND a.account_id IS DISTINCT FROM d.created_by),
                COALESCE(bool_or(a.decision = 'reject'), false)
           FROM p_deployments.deployments d
           LEFT JOIN p_deployments.approvals a ON a.deployment_id = d.id
          WHERE d.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    Ok((u32::try_from(approvals).unwrap_or(0), rejected))
}

/// A waiting deployment's approval facts: its status, requester, program and needs.
pub(crate) async fn approval_of(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<(String, Option<String>, Option<String>, Option<Value>)>, OneError> {
    sqlx::query_as(
        "SELECT status, created_by, program_id, approval FROM p_deployments.deployments
          WHERE id = $1 AND workspace_id = $2",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)
}

/// Records a person's decision; `false` when they decided already.
pub(crate) async fn decide(
    conn: &mut PgConnection,
    id: &str,
    account: &str,
    decision: &str,
    comment: Option<&str>,
) -> Result<bool, OneError> {
    let n = sqlx::query(
        "INSERT INTO p_deployments.approvals (deployment_id, account_id, decision, comment)
         VALUES ($1, $2, $3, $4) ON CONFLICT (deployment_id, account_id) DO NOTHING",
    )
    .bind(id)
    .bind(account)
    .bind(decision)
    .bind(comment)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected();
    Ok(n == 1)
}

/// An older pipeline a newer one ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Superseded {
    /// The deployment.
    pub(crate) id: String,
    /// Its program, when it has one.
    pub(crate) program: Option<String>,
    /// The status it had.
    pub(crate) was: String,
}

/// Ends every pipeline of `resource` that has not reached approval (`superseded`, sticky) and
/// answers what it ended. A building one's build may still run: its next step finds the row ended.
pub(crate) async fn supersede(
    conn: &mut PgConnection,
    resource: &str,
    by: &str,
) -> Result<Vec<Superseded>, OneError> {
    let statuses: Vec<String> = SUPERSEDABLE.iter().map(|s| (*s).to_owned()).collect();
    let rows = sqlx::query(
        "UPDATE p_deployments.deployments d SET
            status = 'superseded',
            reason = 'superseded by ' || $2,
            message = 'superseded by ' || $2,
            phases = d.phases || jsonb_build_array(jsonb_build_object(
                'label', 'superseded', 'at', to_char(now() AT TIME ZONE 'UTC',
                'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'))),
            updated_at = now()
          FROM (SELECT id, status FROM p_deployments.deployments
                 WHERE resource_id = $1 AND id <> $2 AND status = ANY($3)
                 FOR UPDATE) old
         WHERE d.id = old.id
         RETURNING d.id, d.program_id, old.status AS was",
    )
    .bind(resource)
    .bind(by)
    .bind(&statuses)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Superseded {
                id: r.try_get("id").map_err(pg)?,
                program: r.try_get("program_id").map_err(pg)?,
                was: r.try_get("was").map_err(pg)?,
            })
        })
        .collect()
}
