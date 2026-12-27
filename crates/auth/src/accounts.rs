//! Accounts and their verified emails.

use ever_one_core::AccountId;
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// An account as the API shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    /// Id.
    pub id: AccountId,
    /// Primary email.
    pub email: String,
    /// Display name (may be empty).
    pub name: String,
    /// Avatar URL, if any.
    pub avatar_url: Option<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Whether [`find_or_create_by_email`] created the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Created {
    /// An existing account owns the email.
    Existing,
    /// A new account was created.
    New,
}

fn parse_id(raw: &str) -> DbResult<AccountId> {
    raw.parse()
        .map_err(|e| DbError::Sql(format!("bad account id `{raw}`: {e}")))
}

/// Finds the account owning a verified email, or creates one (with the email as primary).
///
/// Race-safe: two concurrent first sign-ins for one email both try to insert the email row; the
/// primary key makes exactly one win, and the loser re-reads.
///
/// # Errors
/// Storage failures.
pub async fn find_or_create_by_email(
    tx: &mut PgConnection,
    email: &str,
    name: Option<&str>,
    avatar_url: Option<&str>,
) -> DbResult<(AccountId, Created)> {
    if let Some(row) = sqlx::query("SELECT account_id FROM one_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::sql)?
    {
        let id: String = row.try_get("account_id").map_err(DbError::sql)?;
        return Ok((parse_id(&id)?, Created::Existing));
    }
    let id = AccountId::new();
    sqlx::query("INSERT INTO one_accounts (id, name, avatar_url) VALUES ($1, $2, $3)")
        .bind(id.to_string())
        .bind(name.unwrap_or(""))
        .bind(avatar_url)
        .execute(&mut *tx)
        .await
        .map_err(DbError::sql)?;
    let inserted = sqlx::query(
        "INSERT INTO one_emails (email, account_id, is_primary) VALUES ($1, $2, true)
         ON CONFLICT (email) DO NOTHING",
    )
    .bind(email)
    .bind(id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    if inserted.rows_affected() == 0 {
        // Lost the race: another transaction created the account first.
        sqlx::query("DELETE FROM one_accounts WHERE id = $1")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(DbError::sql)?;
        let row = sqlx::query("SELECT account_id FROM one_emails WHERE email = $1")
            .bind(email)
            .fetch_one(&mut *tx)
            .await
            .map_err(DbError::sql)?;
        let existing: String = row.try_get("account_id").map_err(DbError::sql)?;
        return Ok((parse_id(&existing)?, Created::Existing));
    }
    Ok((id, Created::New))
}

/// Loads an account (primary email included). `None` for unknown or deleted accounts.
///
/// # Errors
/// Storage failures.
pub async fn get(conn: &mut PgConnection, id: AccountId) -> DbResult<Option<Account>> {
    let row = sqlx::query(
        "SELECT a.id, a.name, a.avatar_url, a.created_at, e.email
         FROM one_accounts a
         JOIN one_emails e ON e.account_id = a.id AND e.is_primary
         WHERE a.id = $1 AND a.deleted_at IS NULL",
    )
    .bind(id.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        let id: String = row.try_get("id").map_err(DbError::sql)?;
        Ok(Account {
            id: parse_id(&id)?,
            email: row.try_get("email").map_err(DbError::sql)?,
            name: row.try_get("name").map_err(DbError::sql)?,
            avatar_url: row.try_get("avatar_url").map_err(DbError::sql)?,
            created_at: row.try_get("created_at").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Updates the display name and/or avatar.
///
/// # Errors
/// Storage failures.
pub async fn update_profile(
    conn: &mut PgConnection,
    id: AccountId,
    name: Option<&str>,
    avatar_url: Option<Option<&str>>,
) -> DbResult<()> {
    if let Some(name) = name {
        sqlx::query("UPDATE one_accounts SET name = $2 WHERE id = $1")
            .bind(id.to_string())
            .bind(name)
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    }
    if let Some(avatar) = avatar_url {
        sqlx::query("UPDATE one_accounts SET avatar_url = $2 WHERE id = $1")
            .bind(id.to_string())
            .bind(avatar)
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?;
    }
    Ok(())
}

/// Fills in name/avatar when they are still empty (first social sign-in after an email sign-in).
///
/// # Errors
/// Storage failures.
pub async fn backfill_profile(
    conn: &mut PgConnection,
    id: AccountId,
    name: Option<&str>,
    avatar_url: Option<&str>,
) -> DbResult<()> {
    sqlx::query(
        "UPDATE one_accounts
         SET name = CASE WHEN name = '' AND $2::text IS NOT NULL THEN $2 ELSE name END,
             avatar_url = COALESCE(avatar_url, $3)
         WHERE id = $1",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(avatar_url)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// Soft-deletes an account: revokes every session and key, removes emails and identities so
/// the addresses can be reused, and marks the row deleted. Workspaces it solely owns are the
/// tenancy tier's concern (it refuses deletion while the account is a sole owner).
///
/// # Errors
/// Storage failures.
pub async fn delete(tx: &mut PgConnection, id: AccountId) -> DbResult<()> {
    let id = id.to_string();
    for sql in [
        "UPDATE one_sessions SET revoked_at = now() WHERE account_id = $1 AND revoked_at IS NULL",
        "UPDATE one_api_keys SET revoked_at = now() WHERE account_id = $1 AND revoked_at IS NULL",
        "DELETE FROM one_emails WHERE account_id = $1",
        "DELETE FROM one_identities WHERE account_id = $1",
        "UPDATE one_accounts SET deleted_at = now(), name = '', avatar_url = NULL WHERE id = $1",
    ] {
        sqlx::query(sql)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(DbError::sql)?;
    }
    Ok(())
}
