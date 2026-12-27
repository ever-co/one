//! `p_previews` rows: preview groups and their members (plan §1).

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::PgConnection;
use serde::Serialize;
use sqlx::Row as _;
use sqlx::postgres::PgRow;
use time::OffsetDateTime;

/// A preview group, as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preview {
    /// `prv_<ULID>`.
    pub id: String,
    /// The project's id.
    pub project_id: String,
    /// `PreviewRef::key`: `pr:42`, `branch:feature/x`.
    pub ref_key: String,
    /// `pr`, `branch` or `manual`.
    pub origin: String,
    /// `trusted` or `untrusted`.
    pub trust: String,
    /// Where it stands.
    pub status: String,
    /// The commit it deploys, when one was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// An image built outside CI, when one was named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The pull request's number, for a pull-request preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<i32>,
    /// The head commit a member approved, for an untrusted pull request (decision 10).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved_sha: Option<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Its instances last went live.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_deployed_at: Option<OffsetDateTime>,
    /// When it is destroyed unless extended.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
    /// Destroyed.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub destroyed_at: Option<OffsetDateTime>,
    /// What it made of each template resource.
    pub members: Vec<Member>,
    /// The workspace (not shown).
    #[serde(skip)]
    pub workspace_id: String,
}

/// One template resource of a preview and its instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Member {
    /// The template resource (`res_…`).
    pub template: String,
    /// Its per-ref instance, once made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// A template database's mode (decision 15): `shared` reaches the template's own, which is
    /// never the preview's to remove; the others make nothing until H14.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

const COLUMNS: &str = "id, workspace_id, project_id, ref_key, origin, trust, status, head_sha, \
                       image, reason, created_at, last_deployed_at, expires_at, destroyed_at, \
                       number, approved_sha";

fn preview(r: &PgRow, members: Vec<Member>) -> Result<Preview, OneError> {
    Ok(Preview {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        project_id: r.try_get("project_id").map_err(pg)?,
        ref_key: r.try_get("ref_key").map_err(pg)?,
        origin: r.try_get("origin").map_err(pg)?,
        trust: r.try_get("trust").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        head_sha: r.try_get("head_sha").map_err(pg)?,
        image: r.try_get("image").map_err(pg)?,
        reason: r.try_get("reason").map_err(pg)?,
        number: r.try_get("number").map_err(pg)?,
        approved_sha: r.try_get("approved_sha").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        last_deployed_at: r.try_get("last_deployed_at").map_err(pg)?,
        expires_at: r.try_get("expires_at").map_err(pg)?,
        destroyed_at: r.try_get("destroyed_at").map_err(pg)?,
        members,
    })
}

/// A new preview group.
#[derive(Debug)]
pub struct NewPreview<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    pub(crate) ref_key: &'a str,
    pub(crate) origin: &'a str,
    pub(crate) head_sha: Option<&'a str>,
    pub(crate) image: Option<&'a str>,
    pub(crate) expires_at: OffsetDateTime,
    /// `trusted` or `untrusted` (decision 9).
    pub(crate) trust: &'a str,
    /// `creating`, or `pending_approval` for an untrusted head awaiting a member.
    pub(crate) status: &'a str,
    /// The pull request's number and head branch, for a pull-request preview.
    pub(crate) number: Option<i32>,
    pub(crate) head_ref: Option<&'a str>,
}

/// Inserts a group in `creating`; `false` when the project already has a live one for the ref.
///
/// # Errors
/// Storage failures.
pub async fn insert(conn: &mut PgConnection, p: &NewPreview<'_>) -> Result<bool, OneError> {
    let done = sqlx::query(
        "INSERT INTO p_previews.previews
             (id, workspace_id, project_id, ref_key, origin, trust, status, head_sha, image,
              expires_at, number, head_ref)
         VALUES ($1, $2, $3, $4, $5, $9, $10, $6, $7, $8, $11, $12)
         ON CONFLICT DO NOTHING",
    )
    .bind(p.id)
    .bind(p.workspace.to_string())
    .bind(p.project_id)
    .bind(p.ref_key)
    .bind(p.origin)
    .bind(p.head_sha)
    .bind(p.image)
    .bind(p.expires_at)
    .bind(p.trust)
    .bind(p.status)
    .bind(p.number)
    .bind(p.head_ref)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Records which repository a pull request's group follows (`host`, `owner/name`), for its
/// feedback; a group that has them keeps them.
///
/// # Errors
/// Storage failures.
pub async fn set_source(
    conn: &mut PgConnection,
    preview: &str,
    host: &str,
    repo: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_previews.previews SET host = COALESCE(host, $2), repo = COALESCE(repo, $3)
          WHERE id = $1",
    )
    .bind(preview)
    .bind(host)
    .bind(repo)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// One group of the workspace.
///
/// # Errors
/// Storage failures.
pub async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Preview>, OneError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_previews.previews WHERE workspace_id = $1 AND id = $2"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    match row {
        Some(row) => {
            let members = members(conn, id).await?;
            Ok(Some(preview(&row, members)?))
        }
        None => Ok(None),
    }
}

/// The live group of a project's ref.
///
/// # Errors
/// Storage failures.
pub async fn live_of(
    conn: &mut PgConnection,
    project_id: &str,
    ref_key: &str,
) -> Result<Option<String>, OneError> {
    sqlx::query_scalar(
        "SELECT id FROM p_previews.previews
          WHERE project_id = $1 AND ref_key = $2 AND status <> 'destroyed'",
    )
    .bind(project_id)
    .bind(ref_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)
}

/// The head commit a member approved for the live group of a project's ref (decision 10).
///
/// # Errors
/// Storage failures.
pub async fn live_approval(
    conn: &mut PgConnection,
    project_id: &str,
    ref_key: &str,
) -> Result<Option<String>, OneError> {
    let approved: Option<Option<String>> = sqlx::query_scalar(
        "SELECT approved_sha FROM p_previews.previews
          WHERE project_id = $1 AND ref_key = $2 AND status <> 'destroyed'",
    )
    .bind(project_id)
    .bind(ref_key)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(approved.flatten())
}

/// A project's groups, newest first; destroyed ones only when asked.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    destroyed: bool,
) -> Result<Vec<Preview>, OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_previews.previews
          WHERE workspace_id = $1 AND project_id = $2 AND ($3 OR status <> 'destroyed')
          ORDER BY created_at DESC LIMIT 200"
    )))
    .bind(workspace.to_string())
    .bind(project_id)
    .bind(destroyed)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let id: String = row.try_get("id").map_err(pg)?;
        let members = members(conn, &id).await?;
        out.push(preview(row, members)?);
    }
    Ok(out)
}

async fn members(conn: &mut PgConnection, preview: &str) -> Result<Vec<Member>, OneError> {
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT template_resource_id, instance_resource_id, database_mode FROM p_previews.members
          WHERE preview_id = $1 ORDER BY template_resource_id",
    )
    .bind(preview)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(rows
        .into_iter()
        .map(|(template, instance, database)| Member {
            template,
            instance,
            database,
        })
        .collect())
}

/// Records a template database's member with its mode (decision 15), and drops the database
/// members of databases the template no longer has. A database member never has an instance
/// yet: `shared` reaches the template's own, the others wait for H14.
///
/// # Errors
/// Storage failures.
pub async fn set_databases(
    conn: &mut PgConnection,
    preview: &str,
    databases: &[(String, &str)],
) -> Result<(), OneError> {
    let ids: Vec<&str> = databases.iter().map(|(id, _)| id.as_str()).collect();
    sqlx::query(
        "DELETE FROM p_previews.members
          WHERE preview_id = $1 AND database_mode IS NOT NULL
            AND NOT (template_resource_id = ANY($2))",
    )
    .bind(preview)
    .bind(&ids)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    for (template, mode) in databases {
        sqlx::query(
            "INSERT INTO p_previews.members (preview_id, template_resource_id, database_mode)
             VALUES ($1, $2, $3)
             ON CONFLICT (preview_id, template_resource_id) DO UPDATE
                SET database_mode = EXCLUDED.database_mode",
        )
        .bind(preview)
        .bind(template)
        .bind(mode)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    }
    Ok(())
}

/// The template resources the live, trusted preview of `project_id` at `ref_key` shares
/// (decision 15, `shared`).
///
/// # Errors
/// Storage failures.
pub async fn shared(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    ref_key: &str,
) -> Result<Vec<String>, OneError> {
    sqlx::query_scalar(
        "SELECT m.template_resource_id
           FROM p_previews.members m
           JOIN p_previews.previews p ON p.id = m.preview_id
          WHERE p.workspace_id = $1 AND p.project_id = $2 AND p.ref_key = $3
            AND p.status NOT IN ('destroying', 'destroyed') AND p.trust = 'trusted'
            AND m.database_mode = 'shared'
          ORDER BY m.template_resource_id",
    )
    .bind(workspace.to_string())
    .bind(project_id)
    .bind(ref_key)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// Records a member and, once made, its instance and pipeline.
///
/// # Errors
/// Storage failures.
pub async fn set_member(
    conn: &mut PgConnection,
    preview: &str,
    template: &str,
    instance: Option<&str>,
    deploy_program: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_previews.members
             (preview_id, template_resource_id, instance_resource_id, deploy_program)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (preview_id, template_resource_id) DO UPDATE
            SET instance_resource_id = coalesce(EXCLUDED.instance_resource_id,
                                                p_previews.members.instance_resource_id),
                deploy_program = coalesce(EXCLUDED.deploy_program,
                                          p_previews.members.deploy_program)",
    )
    .bind(preview)
    .bind(template)
    .bind(instance)
    .bind(deploy_program)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Moves a group to `status` (`destroying`, `destroyed`), with a reason; `destroyed` notes the
/// end. A reconcile's end goes through [`settle`].
///
/// # Errors
/// Storage failures.
pub async fn set_status(
    conn: &mut PgConnection,
    preview: &str,
    status: &str,
    reason: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_previews.previews
            SET status = $2, reason = $3,
                destroyed_at = CASE WHEN $2 = 'destroyed' THEN now() ELSE destroyed_at END
          WHERE id = $1",
    )
    .bind(preview)
    .bind(status)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A reconcile's end, `ready` or `failed`, recorded only while the group is still `creating`: a
/// newer head waiting for an approval, or a destroy, keeps its own status.
///
/// # Errors
/// Storage failures.
pub async fn settle(
    conn: &mut PgConnection,
    preview: &str,
    status: &str,
    reason: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_previews.previews
            SET status = $2, reason = $3,
                last_deployed_at = CASE WHEN $2 = 'ready' THEN now() ELSE last_deployed_at END
          WHERE id = $1 AND status = 'creating'",
    )
    .bind(preview)
    .bind(status)
    .bind(reason)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A live group asked again (an update, CI pushing a new image): what it deploys now,
/// back to `creating`; `false` when the group is being destroyed, which a request cannot undo.
///
/// # Errors
/// Storage failures.
pub async fn update_request(
    conn: &mut PgConnection,
    preview: &str,
    head_sha: Option<&str>,
    image: Option<&str>,
    trust: &str,
    status: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_previews.previews
            SET head_sha = $2, image = $3, trust = $4, status = $5, reason = NULL
          WHERE id = $1 AND status NOT IN ('destroying', 'destroyed')",
    )
    .bind(preview)
    .bind(head_sha)
    .bind(image)
    .bind(trust)
    .bind(status)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Records a member's approval of the group's head commit (decision 10): `false` when the head
/// moved meanwhile, so the approval binds to the commit that was shown.
///
/// # Errors
/// Storage failures.
pub async fn approve(
    conn: &mut PgConnection,
    preview: &str,
    head_sha: &str,
    by: &str,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_previews.previews
            SET approved_sha = $2, approved_by = $3, status = 'creating'
          WHERE id = $1 AND head_sha = $2 AND status = 'pending_approval'",
    )
    .bind(preview)
    .bind(head_sha)
    .bind(by)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Notes the program that works on a group.
///
/// # Errors
/// Storage failures.
pub async fn set_program(
    conn: &mut PgConnection,
    preview: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_previews.previews SET program_id = $2 WHERE id = $1")
        .bind(preview)
        .bind(program)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Whether `program` is the one the group noted last: a newer request's reconcile, or a
/// destroy, replaces it.
///
/// # Errors
/// Storage failures.
pub async fn is_current(
    conn: &mut PgConnection,
    preview: &str,
    program: &str,
) -> Result<bool, OneError> {
    let current: Option<Option<String>> =
        sqlx::query_scalar("SELECT program_id FROM p_previews.previews WHERE id = $1")
            .bind(preview)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?;
    Ok(current.flatten().is_none_or(|c| c == program))
}

pub(crate) fn pg(error: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(error))
}
