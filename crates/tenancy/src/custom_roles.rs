//! Tenant-defined custom roles.

use ever_one_core::WorkspaceId;
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};

/// A custom role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomRole {
    /// Name, unique in the workspace.
    pub name: String,
    /// Display label.
    pub label: Option<String>,
    /// Permission tokens.
    pub permissions: Vec<String>,
}

/// A workspace's custom roles.
///
/// # Errors
/// Storage failures.
pub async fn list(conn: &mut PgConnection, workspace: WorkspaceId) -> DbResult<Vec<CustomRole>> {
    let rows = sqlx::query(
        "SELECT name, label, permissions FROM one_roles WHERE workspace_id = $1 ORDER BY name",
    )
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|r| {
            Ok(CustomRole {
                name: r.try_get("name").map_err(DbError::sql)?,
                label: r.try_get("label").map_err(DbError::sql)?,
                permissions: r.try_get("permissions").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// One custom role's permissions.
///
/// # Errors
/// Storage failures.
pub async fn permissions(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    name: &str,
) -> DbResult<Option<Vec<String>>> {
    let row =
        sqlx::query("SELECT permissions FROM one_roles WHERE workspace_id = $1 AND name = $2")
            .bind(workspace.to_string())
            .bind(name)
            .fetch_optional(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    row.map(|r| r.try_get("permissions").map_err(DbError::sql))
        .transpose()
}

/// Creates or replaces a custom role.
///
/// # Errors
/// Storage failures.
pub async fn upsert(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    role: &CustomRole,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO one_roles (workspace_id, name, label, permissions) VALUES ($1, $2, $3, $4)
         ON CONFLICT (workspace_id, name) DO UPDATE SET label = EXCLUDED.label, permissions = EXCLUDED.permissions",
    )
    .bind(workspace.to_string())
    .bind(&role.name)
    .bind(&role.label)
    .bind(&role.permissions)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Deletes a custom role. Refused (returns `false`) while a member still holds it.
///
/// # Errors
/// Storage failures.
pub async fn delete(conn: &mut PgConnection, workspace: WorkspaceId, name: &str) -> DbResult<bool> {
    let in_use: i64 = sqlx::query(
        "SELECT count(*) AS n FROM one_memberships WHERE workspace_id = $1 AND role = $2",
    )
    .bind(workspace.to_string())
    .bind(name)
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .try_get("n")
    .map_err(DbError::sql)?;
    if in_use > 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM one_roles WHERE workspace_id = $1 AND name = $2")
        .bind(workspace.to_string())
        .bind(name)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(true)
}
