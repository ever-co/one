//! External identities linked to accounts.

use ever_one_core::AccountId;
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;
use ulid::Ulid;

/// The account an identity is linked to, if any.
///
/// # Errors
/// Storage failures.
pub async fn find(
    conn: &mut PgConnection,
    provider: &str,
    subject: &str,
) -> DbResult<Option<AccountId>> {
    let row = sqlx::query(
        "UPDATE one_identities SET last_used_at = now()
         WHERE provider = $1 AND subject = $2 RETURNING account_id",
    )
    .bind(provider)
    .bind(subject)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        let id: String = row.try_get("account_id").map_err(DbError::sql)?;
        id.parse()
            .map_err(|e| DbError::Sql(format!("bad account id: {e}")))
    })
    .transpose()
}

/// Links an identity to an account. Idempotent for the same account.
///
/// # Errors
/// [`DbError::Sql`] when the identity is already linked to a different account.
pub async fn link(
    conn: &mut PgConnection,
    account: AccountId,
    provider: &str,
    subject: &str,
    email: Option<&str>,
    username: Option<&str>,
) -> DbResult<()> {
    let result = sqlx::query(
        "INSERT INTO one_identities (id, account_id, provider, subject, email, username, last_used_at)
         VALUES ($1, $2, $3, $4, $5, $6, now())
         ON CONFLICT (provider, subject) DO UPDATE SET email = EXCLUDED.email,
             username = EXCLUDED.username, last_used_at = now()
         WHERE one_identities.account_id = EXCLUDED.account_id",
    )
    .bind(Ulid::new().to_string())
    .bind(account.to_string())
    .bind(provider)
    .bind(subject)
    .bind(email)
    .bind(username)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    if result.rows_affected() == 0 {
        return Err(DbError::Sql(
            "this identity is already linked to another account".into(),
        ));
    }
    Ok(())
}

/// The username of an account's identity with `provider` (the GitHub login of someone who signs
/// in with GitHub), when one is linked and has one.
///
/// # Errors
/// Storage failures.
pub async fn username_for(
    conn: &mut PgConnection,
    account: AccountId,
    provider: &str,
) -> DbResult<Option<String>> {
    let row = sqlx::query(
        "SELECT username FROM one_identities
          WHERE account_id = $1 AND provider = $2 AND username IS NOT NULL
          ORDER BY last_used_at DESC NULLS LAST LIMIT 1",
    )
    .bind(account.to_string())
    .bind(provider)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| r.try_get("username").map_err(DbError::sql))
        .transpose()
}

/// A linked identity as listed.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    /// Row id.
    pub id: String,
    /// Provider id (`github`, `google`, …).
    pub provider: String,
    /// The provider's username or email, for display.
    pub label: Option<String>,
    /// Linked at.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// An account's identities.
///
/// # Errors
/// Storage failures.
pub async fn list(conn: &mut PgConnection, account: AccountId) -> DbResult<Vec<Listed>> {
    let rows = sqlx::query(
        "SELECT id, provider, COALESCE(username, email) AS label, created_at
         FROM one_identities WHERE account_id = $1 ORDER BY created_at",
    )
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|row| {
            Ok(Listed {
                id: row.try_get("id").map_err(DbError::sql)?,
                provider: row.try_get("provider").map_err(DbError::sql)?,
                label: row.try_get("label").map_err(DbError::sql)?,
                created_at: row.try_get("created_at").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// Unlinks one identity of an account.
///
/// # Errors
/// Storage failures.
pub async fn unlink(conn: &mut PgConnection, account: AccountId, id: &str) -> DbResult<bool> {
    let result = sqlx::query("DELETE FROM one_identities WHERE id = $1 AND account_id = $2")
        .bind(id)
        .bind(account.to_string())
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}
