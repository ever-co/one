//! Rows: projects, the registry pointer, watches, re-render events. Addresses only (R9).

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::{DbError, PgConnection};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// A project as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Project {
    /// Id.
    pub id: String,
    /// Workspace.
    pub workspace_id: String,
    /// URL slug (unique in the workspace).
    pub slug: String,
    /// Name (the registry file name).
    pub name: String,
    /// Git host.
    pub provider: String,
    /// Repo owner.
    pub owner: String,
    /// Repo name.
    pub repo: String,
    /// Tracked branch.
    pub branch: String,
    /// `provisioning` | `active` | `dangling` | `archived`.
    pub status: String,
    /// `public` | `private`.
    pub visibility: String,
    /// Deploy target token.
    pub deploy_target: Option<String>,
    /// Renderer token.
    pub renderer: Option<String>,
    /// `template` | `prompt` | `import`.
    pub seeded_from: Option<String>,
    /// `projects/<name>.yml`.
    pub registry_path: String,
    /// Whether the registry entry is committed.
    pub registry_committed: bool,
    /// Who created it (platform work on its repo reads as this person).
    #[serde(skip)]
    pub created_by: Option<String>,
    /// The pointer check (R42) marked it dangling: its repository could not be found.
    #[serde(skip)]
    pub pointer_lost: bool,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Updated.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// `zero` (a data repo) or `app` (no data repo; spec 022 / H01 decision 3). Shown only for
    /// app projects: a Zero project's answer has no `kind`.
    #[serde(skip_serializing_if = "is_zero")]
    pub kind: String,
    /// `key=value` labels (spec 044 / H23 decision 7).
    pub labels: serde_json::Value,
}

fn is_zero(kind: &str) -> bool {
    kind == "zero"
}

#[cfg(test)]
impl Project {
    /// A project with nothing set, for unit tests.
    pub(crate) fn for_tests() -> Self {
        Self {
            id: "p".into(),
            workspace_id: "w".into(),
            slug: "p".into(),
            name: "p".into(),
            provider: "fake".into(),
            owner: "o".into(),
            repo: "r".into(),
            branch: "main".into(),
            status: "active".into(),
            visibility: "private".into(),
            deploy_target: None,
            renderer: None,
            seeded_from: None,
            registry_path: "projects/p.yml".into(),
            registry_committed: false,
            created_by: None,
            pointer_lost: false,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            kind: "zero".into(),
            labels: serde_json::json!({}),
        }
    }
}

const PROJECT_COLUMNS: &str = "id, workspace_id, slug, name, provider, owner, repo, branch, status, visibility, \
     deploy_target, renderer, seeded_from, registry_path, registry_committed, created_by, created_at, updated_at, \
     pointer_lost_at IS NOT NULL AS pointer_lost, kind, labels";

fn project(r: &PgRow) -> Result<Project, OneError> {
    Ok(Project {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        slug: r.try_get("slug").map_err(pg)?,
        name: r.try_get("name").map_err(pg)?,
        provider: r.try_get("provider").map_err(pg)?,
        owner: r.try_get("owner").map_err(pg)?,
        repo: r.try_get("repo").map_err(pg)?,
        branch: r.try_get("branch").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        visibility: r.try_get("visibility").map_err(pg)?,
        deploy_target: r.try_get("deploy_target").map_err(pg)?,
        renderer: r.try_get("renderer").map_err(pg)?,
        seeded_from: r.try_get("seeded_from").map_err(pg)?,
        registry_path: r.try_get("registry_path").map_err(pg)?,
        registry_committed: r.try_get("registry_committed").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        pointer_lost: r.try_get("pointer_lost").unwrap_or(false),
        created_at: r.try_get("created_at").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
        kind: r.try_get("kind").map_err(pg)?,
        labels: r.try_get("labels").map_err(pg)?,
    })
}

/// Replaces a project's labels (spec 044 / H23 decision 7).
pub(crate) async fn set_labels(
    conn: &mut PgConnection,
    id: &str,
    labels: &serde_json::Value,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_projects.projects SET labels = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(labels)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

pub(crate) async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Vec<Project>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PROJECT_COLUMNS} FROM p_projects.projects WHERE workspace_id = $1 ORDER BY created_at DESC"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(project).collect()
}

pub(crate) async fn by_slug(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<Option<Project>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PROJECT_COLUMNS} FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2"
    )))
    .bind(workspace.to_string())
    .bind(slug)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(project)
    .transpose()
}

pub(crate) async fn by_id(conn: &mut PgConnection, id: &str) -> Result<Option<Project>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PROJECT_COLUMNS} FROM p_projects.projects WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(project)
    .transpose()
}

/// A page of every project of the installation, by id (backfills in other plugins).
pub(crate) async fn page(
    conn: &mut PgConnection,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<Project>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {PROJECT_COLUMNS} FROM p_projects.projects WHERE id > $1 ORDER BY id LIMIT $2"
    )))
    .bind(after.unwrap_or(""))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(project).collect()
}

/// `base`, `base-2`, `base-3`, … — the first slug free in the workspace.
pub(crate) async fn unique_slug(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    base: &str,
) -> Result<String, OneError> {
    let base = if base.is_empty() { "project" } else { base };
    for n in 1..100 {
        let candidate = if n == 1 {
            base.to_owned()
        } else {
            format!("{base}-{n}")
        };
        let taken: bool = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM p_projects.projects WHERE workspace_id = $1 AND slug = $2) AS t",
        )
        .bind(workspace.to_string())
        .bind(&candidate)
        .fetch_one(&mut *conn)
        .await
        .map_err(pg)?
        .try_get("t")
        .map_err(pg)?;
        if !taken {
            return Ok(candidate);
        }
    }
    Ok(format!(
        "{base}-{}",
        OffsetDateTime::now_utc().unix_timestamp()
    ))
}

/// The fields of a new project row.
pub(crate) struct NewRow<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) slug: &'a str,
    pub(crate) name: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) repo: &'a str,
    pub(crate) branch: &'a str,
    pub(crate) visibility: &'a str,
    pub(crate) seeded_from: &'a str,
    pub(crate) deploy_target: Option<&'a str>,
    pub(crate) renderer: Option<&'a str>,
    pub(crate) created_by: Option<String>,
    /// `zero` or `app` (spec 022 / H01 decision 3).
    pub(crate) kind: &'a str,
}

pub(crate) async fn insert(conn: &mut PgConnection, p: &NewRow<'_>) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_projects.projects
             (id, workspace_id, slug, name, provider, owner, repo, branch, status, visibility,
              seeded_from, deploy_target, renderer, registry_path, created_by, kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'active', $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(p.id)
    .bind(p.workspace.to_string())
    .bind(p.slug)
    .bind(p.name)
    .bind(p.provider)
    .bind(p.owner)
    .bind(p.repo)
    .bind(p.branch)
    .bind(p.visibility)
    .bind(p.seeded_from)
    .bind(p.deploy_target)
    .bind(p.renderer)
    .bind(ever_one_registry::project_path(p.name))
    .bind(&p.created_by)
    .bind(p.kind)
    .execute(&mut *conn)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            OneError::Conflict(
                "repo-already-connected: that repository already backs a project in this team"
                    .into(),
            )
        } else {
            pg(e)
        }
    })?;
    Ok(())
}

/// Projects whose pointer is due a check (R42), the longest-unchecked first, at most `limit`:
/// active ones every six hours, one with a recent miss after 30 minutes, and dangling ones only
/// when this check marked them. Each is marked checked as it is handed out, so two runs never
/// ask about the same one.
pub(crate) async fn pointers_due(
    conn: &mut PgConnection,
    limit: i64,
) -> Result<Vec<Project>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "WITH due AS MATERIALIZED (
             SELECT id AS due_id FROM p_projects.projects
              WHERE kind = 'zero'
                AND (status = 'active'
                     OR (status = 'dangling' AND pointer_lost_at IS NOT NULL))
                AND (pointer_checked_at IS NULL
                     OR pointer_checked_at < now() - CASE WHEN pointer_misses > 0
                                                         THEN interval '30 minutes'
                                                         ELSE interval '6 hours' END)
              ORDER BY pointer_checked_at NULLS FIRST, created_at
              LIMIT $1
              FOR UPDATE SKIP LOCKED)
         UPDATE p_projects.projects SET pointer_checked_at = now()
           FROM due WHERE id = due.due_id
         RETURNING {PROJECT_COLUMNS}"
    )))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(project).collect()
}

/// Counts a check that found the repository gone, for `p` at the address it was checked at.
/// Returns the misses in a row (0 when the project moved or changed meanwhile).
pub(crate) async fn pointer_missed(conn: &mut PgConnection, p: &Project) -> Result<i32, OneError> {
    Ok(sqlx::query_scalar(
        "UPDATE p_projects.projects SET pointer_misses = pointer_misses + 1
          WHERE id = $1 AND status = $2 AND provider = $3
            AND lower(owner) = lower($4) AND lower(repo) = lower($5)
          RETURNING pointer_misses",
    )
    .bind(&p.id)
    .bind(&p.status)
    .bind(&p.provider)
    .bind(&p.owner)
    .bind(&p.repo)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .unwrap_or(0))
}

/// The project points somewhere new: whatever the pointer check found no longer applies.
pub(crate) async fn clear_pointer_lost(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.projects SET pointer_lost_at = NULL, pointer_misses = 0 WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The repository was there: no misses.
pub(crate) async fn pointer_seen(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.projects SET pointer_misses = 0 WHERE id = $1 AND pointer_misses <> 0",
    )
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Marks `p` dangling because its repository is gone, only if it is still active at the address
/// that was checked (a disconnect or repoint meanwhile wins). Whether it changed.
pub(crate) async fn pointer_lost(conn: &mut PgConnection, p: &Project) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_projects.projects
            SET status = 'dangling', pointer_lost_at = now(), pointer_misses = 0, updated_at = now()
          WHERE id = $1 AND status = 'active' AND provider = $2
            AND lower(owner) = lower($3) AND lower(repo) = lower($4)",
    )
    .bind(&p.id)
    .bind(&p.provider)
    .bind(&p.owner)
    .bind(&p.repo)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

/// Brings `p` back because its repository is there again, only if this check marked it dangling
/// and it still points at the address that was checked. Whether it changed.
pub(crate) async fn pointer_found(conn: &mut PgConnection, p: &Project) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_projects.projects
            SET status = 'active', pointer_lost_at = NULL, pointer_misses = 0, updated_at = now()
          WHERE id = $1 AND status = 'dangling' AND pointer_lost_at IS NOT NULL
            AND provider = $2 AND lower(owner) = lower($3) AND lower(repo) = lower($4)",
    )
    .bind(&p.id)
    .bind(&p.provider)
    .bind(&p.owner)
    .bind(&p.repo)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() > 0)
}

pub(crate) async fn set_status(
    conn: &mut PgConnection,
    id: &str,
    status: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_projects.projects SET status = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(status)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

pub(crate) async fn set_committed(
    conn: &mut PgConnection,
    id: &str,
    committed: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.projects SET registry_committed = $2, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(committed)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

#[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
pub(crate) async fn update_fields(
    conn: &mut PgConnection,
    id: &str,
    visibility: Option<&str>,
    deploy_target: Option<Option<&str>>,
    renderer: Option<Option<&str>>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.projects SET
             visibility = COALESCE($2, visibility),
             deploy_target = CASE WHEN $3 THEN $4 ELSE deploy_target END,
             renderer = CASE WHEN $5 THEN $6 ELSE renderer END,
             updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(visibility)
    .bind(deploy_target.is_some())
    .bind(deploy_target.flatten())
    .bind(renderer.is_some())
    .bind(renderer.flatten())
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn repoint(
    conn: &mut PgConnection,
    id: &str,
    provider: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.projects SET provider = $2, owner = $3, repo = $4, branch = $5,
             status = 'active', pointer_lost_at = NULL, pointer_misses = 0, updated_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(provider)
    .bind(owner)
    .bind(repo)
    .bind(branch)
    .execute(&mut *conn)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
        {
            OneError::Conflict(
                "repo-already-connected: that repository already backs a project in this team"
                    .into(),
            )
        } else {
            pg(e)
        }
    })?;
    Ok(())
}

pub(crate) async fn delete(conn: &mut PgConnection, id: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_projects.projects WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

// ── the registry pointer ─────────────────────────────────────────────────────

/// A workspace's registry repo.
#[derive(Debug, Clone, Serialize)]
pub struct Registry {
    /// Host.
    pub provider: String,
    /// Owner.
    pub owner: String,
    /// Repo.
    pub repo: String,
    /// Branch.
    pub branch: String,
    /// Last sync commit.
    pub last_synced_sha: Option<String>,
}

pub(crate) async fn registry(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Option<Registry>, OneError> {
    let row = sqlx::query(
        "SELECT provider, owner, repo, branch, last_synced_sha FROM p_projects.registries WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok(Registry {
            provider: r.try_get("provider").map_err(pg)?,
            owner: r.try_get("owner").map_err(pg)?,
            repo: r.try_get("repo").map_err(pg)?,
            branch: r.try_get("branch").map_err(pg)?,
            last_synced_sha: r.try_get("last_synced_sha").map_err(pg)?,
        })
    })
    .transpose()
}

pub(crate) async fn set_registry(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    r: &Registry,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_projects.registries (workspace_id, provider, owner, repo, branch)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (workspace_id) DO UPDATE SET provider = EXCLUDED.provider, owner = EXCLUDED.owner,
             repo = EXCLUDED.repo, branch = EXCLUDED.branch, last_synced_sha = NULL, updated_at = now()",
    )
    .bind(workspace.to_string())
    .bind(&r.provider)
    .bind(&r.owner)
    .bind(&r.repo)
    .bind(&r.branch)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn synced(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    sha: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.registries SET last_synced_sha = $2, last_synced_at = now() WHERE workspace_id = $1",
    )
    .bind(workspace.to_string())
    .bind(sha)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The teams whose registry repo is `provider:owner/repo`, with the branch each follows.
pub(crate) async fn registry_teams(
    conn: &mut PgConnection,
    provider: &str,
    owner: &str,
    repo: &str,
) -> Result<Vec<(WorkspaceId, String)>, OneError> {
    let rows = sqlx::query(
        "SELECT workspace_id, branch FROM p_projects.registries
          WHERE provider = $1 AND lower(owner) = lower($2) AND lower(repo) = lower($3)",
    )
    .bind(provider)
    .bind(owner)
    .bind(repo)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let ws: String = r.try_get("workspace_id").ok()?;
            Some((ws.parse().ok()?, r.try_get("branch").ok()?))
        })
        .collect())
}

/// Marks a deleted project's slug so the registry read-back does not re-create it while its entry
/// is still in Git.
pub(crate) async fn tombstone(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_projects.tombstones (workspace_id, slug) VALUES ($1, $2)
         ON CONFLICT (workspace_id, slug) DO UPDATE SET at = now()",
    )
    .bind(workspace.to_string())
    .bind(slug)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Forgets one tombstone: its entry is gone, or a new project took the slug (and its entry).
pub(crate) async fn forget_tombstone(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_projects.tombstones WHERE workspace_id = $1 AND slug = $2")
        .bind(workspace.to_string())
        .bind(slug)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// The tombstoned slugs of a team.
pub(crate) async fn tombstones(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<Vec<String>, OneError> {
    sqlx::query_scalar("SELECT slug FROM p_projects.tombstones WHERE workspace_id = $1")
        .bind(workspace.to_string())
        .fetch_all(&mut *conn)
        .await
        .map_err(pg)
}

/// Forgets tombstones whose entries are gone from Git, judged by a listing read at `read_at`
/// (a tombstone placed after that is kept for the next read).
pub(crate) async fn clear_tombstones(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    present: &[String],
    read_at: time::OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "DELETE FROM p_projects.tombstones
          WHERE workspace_id = $1 AND NOT (slug = ANY($2)) AND at < $3",
    )
    .bind(workspace.to_string())
    .bind(present)
    .bind(read_at)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Every team with a registry repo.
pub(crate) async fn registry_workspaces(
    conn: &mut PgConnection,
) -> Result<Vec<WorkspaceId>, OneError> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT workspace_id FROM p_projects.registries")
        .fetch_all(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(rows.iter().filter_map(|w| w.parse().ok()).collect())
}

pub(crate) async fn clear_registry(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_projects.registries WHERE workspace_id = $1")
        .bind(workspace.to_string())
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

// ── watches and events ───────────────────────────────────────────────────────

/// A data-repo watch.
#[derive(Debug, Clone, Serialize)]
pub struct Watch {
    /// Id.
    pub id: String,
    /// Project.
    pub project_id: String,
    /// Workspace.
    pub workspace_id: String,
    /// Host.
    pub provider: String,
    /// Installation, once a push named it.
    pub installation: Option<String>,
    /// Owner.
    pub owner: String,
    /// Repo.
    pub repo: String,
    /// `refs/heads/<branch>`.
    pub watched_ref: String,
    /// The commit the deployed state reflects.
    pub last_rendered_sha: Option<String>,
    /// `active` | `suspended` | `uninstalled`.
    pub status: String,
}

fn watch(r: &PgRow) -> Result<Watch, OneError> {
    Ok(Watch {
        id: r.try_get("id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        provider: r.try_get("provider").map_err(pg)?,
        installation: r.try_get("installation").map_err(pg)?,
        owner: r.try_get("owner").map_err(pg)?,
        repo: r.try_get("repo").map_err(pg)?,
        watched_ref: r.try_get("watched_ref").map_err(pg)?,
        last_rendered_sha: r.try_get("last_rendered_sha").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
    })
}

/// `status` reads `inaccessible` while no member can see the repo, whatever the installation
/// says, so a push to such a watch is ignored like any other inactive one.
const WATCH_COLUMNS: &str = "id, project_id, workspace_id, provider, installation, owner, repo, watched_ref, last_rendered_sha,
     CASE WHEN access_lost_at IS NOT NULL AND status = 'active' THEN 'inaccessible' ELSE status END AS status";

/// Points the project's watch at its (possibly new) repo and branch, reactivating it.
pub(crate) async fn upsert_watch(conn: &mut PgConnection, p: &Project) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_projects.watches WHERE project_id = $1 AND watched_ref <> $2")
        .bind(&p.id)
        .bind(format!("refs/heads/{}", p.branch))
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_projects.watches (id, project_id, workspace_id, provider, owner, repo, watched_ref)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (project_id, watched_ref) DO UPDATE SET provider = EXCLUDED.provider,
             owner = EXCLUDED.owner, repo = EXCLUDED.repo, status = 'active',
             access_lost_at = NULL, access_checked_at = NULL, updated_at = now()",
    )
    .bind(ulid::Ulid::new().to_string())
    .bind(&p.id)
    .bind(&p.workspace_id)
    .bind(&p.provider)
    .bind(&p.owner)
    .bind(&p.repo)
    .bind(format!("refs/heads/{}", p.branch))
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn watches_for_repo(
    conn: &mut PgConnection,
    provider: &str,
    owner: &str,
    repo: &str,
) -> Result<Vec<Watch>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {WATCH_COLUMNS} FROM p_projects.watches
         WHERE provider = $1 AND lower(owner) = lower($2) AND lower(repo) = lower($3)"
    )))
    .bind(provider)
    .bind(owner)
    .bind(repo)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(watch).collect()
}

pub(crate) async fn watch_of(
    conn: &mut PgConnection,
    project: &str,
) -> Result<Option<Watch>, OneError> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {WATCH_COLUMNS} FROM p_projects.watches WHERE project_id = $1 ORDER BY created_at LIMIT 1"
    )))
    .bind(project)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(watch)
    .transpose()
}

pub(crate) async fn active_watches(conn: &mut PgConnection) -> Result<Vec<Watch>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {WATCH_COLUMNS} FROM p_projects.watches w WHERE status = 'active'
           AND (access_lost_at IS NULL OR access_checked_at IS NULL
                OR access_checked_at < now() - interval '6 hours')
           AND EXISTS (SELECT 1 FROM p_projects.projects p WHERE p.id = w.project_id AND p.status = 'active')
         ORDER BY checked_at NULLS FIRST, updated_at LIMIT 500"
    )))
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter().map(watch).collect()
}

pub(crate) async fn set_watch_status_for_installation(
    conn: &mut PgConnection,
    provider: &str,
    installation: &str,
    status: &str,
) -> Result<u64, OneError> {
    Ok(sqlx::query(
        "UPDATE p_projects.watches SET status = $3, updated_at = now() WHERE provider = $1 AND installation = $2",
    )
    .bind(provider)
    .bind(installation)
    .bind(status)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected())
}

pub(crate) async fn set_watches_status(
    conn: &mut PgConnection,
    project: &str,
    status: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.watches SET status = $2, updated_at = now() WHERE project_id = $1",
    )
    .bind(project)
    .bind(status)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn note_installation(
    conn: &mut PgConnection,
    watch: &str,
    installation: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.watches SET installation = $2, updated_at = now()
         WHERE id = $1 AND installation IS DISTINCT FROM $2",
    )
    .bind(watch)
    .bind(installation)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The reconciler looked at this watch (so the next pass starts with the ones it has not).
/// Whether a watch's access was last confirmed more than six hours ago (or never).
pub(crate) async fn access_due(conn: &mut PgConnection, watch: &str) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT access_checked_at IS NULL OR access_checked_at < now() - interval '6 hours'
           FROM p_projects.watches WHERE id = $1",
    )
    .bind(watch)
    .fetch_optional(&mut *conn)
    .await
    .map(Option::unwrap_or_default)
    .map_err(pg)
}

/// Records a conclusive access re-check: a watch nobody can see any more stops reading
/// (`access_lost_at`), and one that is seen again resumes.
pub(crate) async fn access_checked(
    conn: &mut PgConnection,
    watch: &str,
    seen: bool,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_projects.watches SET access_checked_at = now(),
             access_lost_at = CASE WHEN $2 THEN NULL ELSE coalesce(access_lost_at, now()) END,
             updated_at = now()
         WHERE id = $1",
    )
    .bind(watch)
    .bind(seen)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

pub(crate) async fn checked(conn: &mut PgConnection, watch: &str) -> Result<(), OneError> {
    sqlx::query("UPDATE p_projects.watches SET checked_at = now() WHERE id = $1")
        .bind(watch)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

pub(crate) async fn advance(
    conn: &mut PgConnection,
    watch: &str,
    sha: &str,
) -> Result<(), OneError> {
    if sha.is_empty() {
        return Err(OneError::invalid("refusing to record an empty sha"));
    }
    sqlx::query(
        "UPDATE p_projects.watches SET last_rendered_sha = $2, updated_at = now() WHERE id = $1",
    )
    .bind(watch)
    .bind(sha)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Records one decision; `false` when this (watch, sha, trigger) was already recorded.
#[allow(clippy::too_many_arguments, reason = "one row, one call")]
pub(crate) async fn record_event(
    conn: &mut PgConnection,
    watch: &str,
    sha: &str,
    class: &str,
    action: &str,
    trigger: &str,
    outcome: &str,
    detail: &serde_json::Value,
) -> Result<bool, OneError> {
    Ok(sqlx::query(
        "INSERT INTO p_projects.rerender_events (id, watch_id, sha, class, action, trigger, outcome, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (watch_id, sha, trigger) DO NOTHING",
    )
    .bind(ulid::Ulid::new().to_string())
    .bind(watch)
    .bind(sha)
    .bind(class)
    .bind(action)
    .bind(trigger)
    .bind(outcome)
    .bind(detail)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1)
}

/// A re-render event as listed.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    /// Commit.
    pub sha: String,
    /// Class.
    pub class: String,
    /// Action.
    pub action: String,
    /// Trigger.
    pub trigger: String,
    /// Outcome.
    pub outcome: String,
    /// Detail.
    pub detail: serde_json::Value,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

pub(crate) async fn events(conn: &mut PgConnection, project: &str) -> Result<Vec<Event>, OneError> {
    let rows = sqlx::query(
        "SELECT e.sha, e.class, e.action, e.trigger, e.outcome, e.detail, e.at
         FROM p_projects.rerender_events e JOIN p_projects.watches w ON w.id = e.watch_id
         WHERE w.project_id = $1 ORDER BY e.at DESC LIMIT 50",
    )
    .bind(project)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Event {
                sha: r.try_get("sha").map_err(pg)?,
                class: r.try_get("class").map_err(pg)?,
                action: r.try_get("action").map_err(pg)?,
                trigger: r.try_get("trigger").map_err(pg)?,
                outcome: r.try_get("outcome").map_err(pg)?,
                detail: r.try_get("detail").map_err(pg)?,
                at: r.try_get("at").map_err(pg)?,
            })
        })
        .collect()
}
