//! Invitations: an email, a role, a single-use token (hashed), seven days.

use ever_one_auth::tokens;
use ever_one_core::{AccountId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use ulid::Ulid;

/// How long an invitation stays valid.
pub const INVITATION_TTL: Duration = Duration::days(7);

/// A pending invitation as listed.
#[derive(Debug, Clone, Serialize)]
pub struct Pending {
    /// Id.
    pub id: String,
    /// Invited address.
    pub email: String,
    /// Role on acceptance.
    pub role: String,
    /// Sent.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Expires.
    #[serde(with = "time::serde::rfc3339")]
    pub expires_at: OffsetDateTime,
}

/// Creates (or re-issues) an invitation; returns `(id, raw token)`.
///
/// # Errors
/// Storage failures.
pub async fn create(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    email: &str,
    role: &str,
    invited_by: AccountId,
    now: OffsetDateTime,
) -> DbResult<(String, String)> {
    // Re-inviting replaces the pending invitation (a fresh token, a fresh expiry).
    sqlx::query(
        "UPDATE one_invitations SET revoked_at = now()
         WHERE workspace_id = $1 AND email = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(email)
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    let id = Ulid::new().to_string();
    let token = tokens::generate();
    sqlx::query(
        "INSERT INTO one_invitations (id, workspace_id, email, role, token_hash, invited_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(email)
    .bind(role)
    .bind(tokens::hash(&token))
    .bind(invited_by.to_string())
    .bind(now + INVITATION_TTL)
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok((id, token))
}

/// Pending invitations of a workspace.
///
/// # Errors
/// Storage failures.
pub async fn pending(conn: &mut PgConnection, workspace: WorkspaceId) -> DbResult<Vec<Pending>> {
    let rows = sqlx::query(
        "SELECT id, email, role, created_at, expires_at FROM one_invitations
         WHERE workspace_id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()
         ORDER BY created_at DESC",
    )
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| {
            Ok(Pending {
                id: r.try_get("id").map_err(DbError::sql)?,
                email: r.try_get("email").map_err(DbError::sql)?,
                role: r.try_get("role").map_err(DbError::sql)?,
                created_at: r.try_get("created_at").map_err(DbError::sql)?,
                expires_at: r.try_get("expires_at").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// The email and role of a pending invitation, by id (for resend).
///
/// # Errors
/// Storage failures.
pub async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> DbResult<Option<(String, String)>> {
    let row = sqlx::query(
        "SELECT email, role FROM one_invitations
         WHERE id = $1 AND workspace_id = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| {
        Ok((
            r.try_get("email").map_err(DbError::sql)?,
            r.try_get("role").map_err(DbError::sql)?,
        ))
    })
    .transpose()
}

/// The newest pending invitation of `email` to a workspace, as `(id, role)`: single sign-on
/// admits an invited person by their verified address (spec 011 R6).
///
/// # Errors
/// Storage failures.
pub async fn pending_for_email(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    email: &str,
) -> DbResult<Option<(String, String)>> {
    let row = sqlx::query(
        "SELECT id, role FROM one_invitations
         WHERE workspace_id = $1 AND lower(email) = lower($2)
           AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(workspace.to_string())
    .bind(email)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| {
        Ok((
            r.try_get("id").map_err(DbError::sql)?,
            r.try_get("role").map_err(DbError::sql)?,
        ))
    })
    .transpose()
}

/// Revokes a pending invitation.
///
/// # Errors
/// Storage failures.
pub async fn revoke(conn: &mut PgConnection, workspace: WorkspaceId, id: &str) -> DbResult<bool> {
    let result = sqlx::query(
        "UPDATE one_invitations SET revoked_at = now()
         WHERE id = $1 AND workspace_id = $2 AND accepted_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(workspace.to_string())
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}

/// What an invitation token resolves to, before acceptance.
#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    /// Invitation id.
    pub id: String,
    /// Workspace id.
    pub workspace_id: String,
    /// Workspace name.
    pub workspace_name: String,
    /// Invited address.
    pub email: String,
    /// Role on acceptance.
    pub role: String,
}

/// Looks an invitation up by its raw token (valid and pending only).
///
/// # Errors
/// Storage failures.
pub async fn preview(conn: &mut PgConnection, token: &str) -> DbResult<Option<Preview>> {
    let row = sqlx::query(
        "SELECT i.id, i.workspace_id, w.name, i.email, i.role FROM one_invitations i
         JOIN one_workspaces w ON w.id = i.workspace_id AND w.deleted_at IS NULL
         WHERE i.token_hash = $1 AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at > now()",
    )
    .bind(tokens::hash(token))
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| {
        Ok(Preview {
            id: r.try_get("id").map_err(DbError::sql)?,
            workspace_id: r.try_get("workspace_id").map_err(DbError::sql)?,
            workspace_name: r.try_get("name").map_err(DbError::sql)?,
            email: r.try_get("email").map_err(DbError::sql)?,
            role: r.try_get("role").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Marks an invitation accepted (the caller adds the membership in the same transaction).
///
/// # Errors
/// Storage failures.
pub async fn mark_accepted(tx: &mut PgConnection, id: &str) -> DbResult<bool> {
    let result = sqlx::query(
        "UPDATE one_invitations SET accepted_at = now()
         WHERE id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}
