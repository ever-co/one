//! Support grants (spec 044 / H23 decision 25): staff never impersonate anyone. A staff member with
//! `admin:staff` asks a team for time-boxed access to some of its projects; an owner of the team
//! approves it, which gives the staff account role bindings (`source: support`) that expire with
//! the grant; an owner may revoke it at any time. While a grant is live the staff account is a
//! guest of the team without even the guest's token: its rights come from the grant's bindings
//! only, and every audit entry it writes there carries the grant's id. Without a live grant, staff
//! get 404 like anyone.

use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// The id prefix of support grants.
pub const SUPPORT_GRANT: &str = "sg";

/// The longest a grant may last, in hours (decision 25).
pub const MAX_HOURS: i32 = 72;

/// At most this many projects in one grant.
pub const MAX_PROJECTS: usize = 20;

/// One grant as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Grant {
    /// `sg_…`.
    pub id: String,
    /// The staff account that asked.
    pub staff_account_id: String,
    /// The projects it covers.
    pub projects: Vec<String>,
    /// `viewer` or `operator`.
    pub level: String,
    /// Why staff asked.
    pub reason: String,
    /// How long it lasts once approved.
    pub hours: i32,
    /// `requested`, `approved`, `rejected`, `revoked` or `expired` (an approved grant past its
    /// end reads `expired`).
    pub status: String,
    /// When staff asked.
    #[serde(with = "time::serde::rfc3339")]
    pub requested_at: OffsetDateTime,
    /// The owner who decided.
    pub decided_by: Option<String>,
    /// When.
    #[serde(with = "time::serde::rfc3339::option")]
    pub decided_at: Option<OffsetDateTime>,
    /// When an approved grant ends.
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
}

const COLUMNS: &str = "id, staff_account_id, scopes, level, reason, COALESCE(hours, 24) AS hours,
    CASE WHEN status = 'approved' AND expires_at <= now() THEN 'expired' ELSE status END AS status,
    requested_at, decided_by, decided_at, expires_at";

fn row(r: &sqlx::postgres::PgRow) -> Result<Grant, sqlx::Error> {
    let scopes: serde_json::Value = r.try_get("scopes")?;
    Ok(Grant {
        id: r.try_get("id")?,
        staff_account_id: r.try_get("staff_account_id")?,
        projects: scopes
            .get("projects")
            .and_then(serde_json::Value::as_array)
            .map(|p| {
                p.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        level: r.try_get("level")?,
        reason: r.try_get("reason")?,
        hours: r.try_get("hours")?,
        status: r.try_get("status")?,
        requested_at: r.try_get("requested_at")?,
        decided_by: r.try_get("decided_by")?,
        decided_at: r.try_get("decided_at")?,
        expires_at: r.try_get("expires_at")?,
    })
}

/// The live grant of `account` in `workspace` (approved, not yet ended), if any.
///
/// # Errors
/// Storage failures.
pub async fn active(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    account: ever_one_core::AccountId,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM one_support_grants
          WHERE workspace_id = $1 AND staff_account_id = $2 AND status = 'approved'
            AND expires_at > now()
          ORDER BY expires_at DESC LIMIT 1",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
}

/// What staff ask for.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    /// The staff account.
    pub staff: ever_one_core::AccountId,
    /// The projects (ids in the workspace).
    pub projects: &'a [String],
    /// `viewer` or `operator`.
    pub level: &'a str,
    /// Why.
    pub reason: &'a str,
    /// How long, once approved (1 to [`MAX_HOURS`]).
    pub hours: i32,
}

/// Records a request; its id.
///
/// # Errors
/// Storage failures.
pub async fn request(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    asked: &Request<'_>,
) -> Result<String, sqlx::Error> {
    let id = format!(
        "{SUPPORT_GRANT}_{}",
        ulid::Ulid::new().to_string().to_lowercase()
    );
    sqlx::query(
        "INSERT INTO one_support_grants
             (id, workspace_id, staff_account_id, scopes, level, reason, hours, status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'requested')",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(asked.staff.to_string())
    .bind(serde_json::json!({ "projects": asked.projects }))
    .bind(asked.level)
    .bind(asked.reason)
    .bind(asked.hours)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// Whether `account` has a request waiting in `workspace`.
///
/// # Errors
/// Storage failures.
pub async fn waiting(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    account: ever_one_core::AccountId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_support_grants
                         WHERE workspace_id = $1 AND staff_account_id = $2
                           AND status = 'requested')",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_one(&mut *conn)
    .await
}

/// The workspace's grants, newest first.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
) -> Result<Vec<Grant>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM one_support_grants WHERE workspace_id = $1
          ORDER BY requested_at DESC, id DESC LIMIT 200"
    )))
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row).collect()
}

/// One grant of the workspace, locked for a decision when `for_update`.
///
/// # Errors
/// Storage failures.
pub async fn get(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
    for_update: bool,
) -> Result<Option<Grant>, sqlx::Error> {
    let lock = if for_update { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM one_support_grants WHERE workspace_id = $1 AND id = $2{lock}"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// Approves a requested grant: it lasts its hours from now. Its end.
///
/// # Errors
/// Storage failures.
pub async fn approve(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
    by: &str,
) -> Result<OffsetDateTime, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE one_support_grants
            SET status = 'approved', decided_by = $3, decided_at = now(),
                expires_at = now() + make_interval(hours => COALESCE(hours, 24))
          WHERE workspace_id = $1 AND id = $2 AND status = 'requested'
         RETURNING expires_at",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(by)
    .fetch_one(&mut *conn)
    .await
}

/// Ends a grant as `rejected` (a request) or `revoked` (an approved one): its support bindings
/// go. Whether it changed.
///
/// # Errors
/// Storage failures.
pub async fn end(
    conn: &mut PgConnection,
    workspace: ever_one_core::WorkspaceId,
    id: &str,
    status: &str,
    by: &str,
) -> Result<bool, sqlx::Error> {
    let from = if status == "rejected" {
        "requested"
    } else {
        "approved"
    };
    let done = sqlx::query(
        "UPDATE one_support_grants SET status = $3, decided_by = $4, decided_at = now(),
                expires_at = CASE WHEN $3 = 'revoked' THEN LEAST(expires_at, now()) ELSE expires_at END
          WHERE workspace_id = $1 AND id = $2 AND status = $5",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(status)
    .bind(by)
    .bind(from)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM one_role_bindings WHERE workspace_id = $1 AND support_grant_id = $2")
        .bind(workspace.to_string())
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(done.rows_affected() == 1)
}
