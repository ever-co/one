//! Service accounts (spec 044 / H23 decision 13): `one_accounts` rows with `kind = 'service'` that
//! belong to one workspace (`service_workspace_id`). They have no email, identity or session (the
//! session resolver reads people only), and one membership with base role `guest`, so every right
//! they hold comes from role bindings. Their keys are deploy tokens (`oned_…`, decision 14).

use ever_one_core::{AccountId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// A deploy token's lifetime when none is asked for (decision 14).
pub const DEPLOY_TOKEN_DAYS: i64 = 365;

/// The longest a deploy token may live.
pub const DEPLOY_TOKEN_MAX_DAYS: i64 = 730;

/// A service account as listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServiceAccount {
    /// Its account id.
    pub id: String,
    /// Its name, unique among the workspace's service accounts.
    pub name: String,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Its live tokens (not revoked, not expired).
    pub tokens: i64,
}

/// Whether `name` is a service account name: `^[a-z][a-z0-9-]{1,40}$`.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (2..=41).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn parse_account(id: &str) -> DbResult<AccountId> {
    id.parse()
        .map_err(|e| DbError::Sql(format!("bad account id: {e}")))
}

/// Creates a service account in `workspace`, with its `guest` membership. `None` when the name is
/// taken there.
///
/// # Errors
/// Storage failures.
pub async fn create(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    name: &str,
) -> DbResult<Option<ServiceAccount>> {
    let id = AccountId::new();
    let created: Option<OffsetDateTime> = sqlx::query_scalar(
        "INSERT INTO one_accounts (id, name, kind, service_workspace_id)
         VALUES ($1, $2, 'service', $3)
         ON CONFLICT (service_workspace_id, name) WHERE kind = 'service' AND deleted_at IS NULL
         DO NOTHING
         RETURNING created_at",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    let Some(created_at) = created else {
        return Ok(None);
    };
    sqlx::query(
        "INSERT INTO one_memberships (workspace_id, account_id, role) VALUES ($1, $2, 'guest')",
    )
    .bind(workspace.to_string())
    .bind(id.to_string())
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(Some(ServiceAccount {
        id: id.to_string(),
        name: name.to_owned(),
        created_at,
        tokens: 0,
    }))
}

/// The live service accounts of `workspace`, by name.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
) -> DbResult<Vec<ServiceAccount>> {
    let rows = sqlx::query(
        "SELECT a.id, a.name, a.created_at,
                (SELECT count(*) FROM one_api_keys k
                  WHERE k.account_id = a.id AND k.revoked_at IS NULL
                    AND (k.expires_at IS NULL OR k.expires_at > now())) AS tokens
           FROM one_accounts a
          WHERE a.kind = 'service' AND a.service_workspace_id = $1 AND a.deleted_at IS NULL
          ORDER BY a.name",
    )
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|row| {
            Ok(ServiceAccount {
                id: row.try_get("id").map_err(DbError::sql)?,
                name: row.try_get("name").map_err(DbError::sql)?,
                created_at: row.try_get("created_at").map_err(DbError::sql)?,
                tokens: row.try_get("tokens").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// A live service account of `workspace` by id or name.
///
/// # Errors
/// Storage failures.
pub async fn find(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id_or_name: &str,
) -> DbResult<Option<(AccountId, String)>> {
    let row = sqlx::query(
        "SELECT id, name FROM one_accounts
          WHERE kind = 'service' AND service_workspace_id = $1 AND deleted_at IS NULL
            AND (id = $2 OR name = $2)",
    )
    .bind(workspace.to_string())
    .bind(id_or_name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        let id: String = row.try_get("id").map_err(DbError::sql)?;
        Ok((
            parse_account(&id)?,
            row.try_get("name").map_err(DbError::sql)?,
        ))
    })
    .transpose()
}

/// The name of service account `account`, `None` for a person (the audit actor reads
/// `service:<name>`, decision 13).
///
/// # Errors
/// Storage failures.
pub async fn name_of(conn: &mut PgConnection, account: AccountId) -> DbResult<Option<String>> {
    sqlx::query_scalar("SELECT name FROM one_accounts WHERE id = $1 AND kind = 'service'")
        .bind(account.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::sql)
}

/// Deletes a service account of `workspace`: its tokens are revoked, its membership and trust
/// rules removed and the account marked deleted (its role bindings are the tenancy layer's to
/// remove). Whether there was one.
///
/// # Errors
/// Storage failures.
pub async fn delete(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<bool> {
    let done = sqlx::query(
        "UPDATE one_accounts SET deleted_at = now()
          WHERE id = $1 AND kind = 'service' AND service_workspace_id = $2 AND deleted_at IS NULL",
    )
    .bind(account.to_string())
    .bind(workspace.to_string())
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    for sql in [
        "UPDATE one_api_keys SET revoked_at = now()
          WHERE account_id = $1 AND workspace_id = $2 AND revoked_at IS NULL",
        "DELETE FROM one_memberships WHERE account_id = $1 AND workspace_id = $2",
        "DELETE FROM one_federation_rules WHERE account_id = $1 AND workspace_id = $2",
    ] {
        sqlx::query(sql)
            .bind(account.to_string())
            .bind(workspace.to_string())
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_short_lower_case_slugs() {
        assert!(super::valid_name("ci-shop"));
        assert!(super::valid_name("a1"));
        assert!(!super::valid_name("a"));
        assert!(!super::valid_name("1ci"));
        assert!(!super::valid_name("CI"));
        assert!(!super::valid_name("ci_shop"));
        assert!(!super::valid_name(&"a".repeat(42)));
        assert!(super::valid_name(&"a".repeat(41)));
    }
}
