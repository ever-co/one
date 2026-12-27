//! OAuth/OIDC round-trip state: CSRF state + PKCE verifier, single use, ten minutes.

use ever_one_core::AccountId;
use ever_one_db::{DbError, DbResult};
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};

use crate::tokens;

/// What a callback recovers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    /// The provider the flow started with.
    pub provider: String,
    /// The PKCE verifier.
    pub verifier: String,
    /// Where to land afterwards.
    pub redirect: Option<String>,
    /// When set, link the identity to this account instead of signing in.
    pub link_account: Option<AccountId>,
}

/// Starts a flow; returns `(state, verifier)`.
///
/// # Errors
/// Storage failures.
pub async fn put(
    conn: &mut PgConnection,
    provider: &str,
    redirect: Option<&str>,
    link_account: Option<AccountId>,
    now: OffsetDateTime,
) -> DbResult<(String, String)> {
    let state = tokens::generate();
    let verifier = tokens::generate();
    sqlx::query(
        "INSERT INTO one_oauth_states (state, provider, verifier, redirect, link_account_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&state)
    .bind(provider)
    .bind(&verifier)
    .bind(redirect)
    .bind(link_account.map(|a| a.to_string()))
    .bind(now + Duration::minutes(10))
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok((state, verifier))
}

/// Takes (and deletes) a state. `None` when unknown or expired.
///
/// # Errors
/// Storage failures.
pub async fn take(
    conn: &mut PgConnection,
    state: &str,
    now: OffsetDateTime,
) -> DbResult<Option<Taken>> {
    let row = sqlx::query(
        "DELETE FROM one_oauth_states WHERE state = $1 AND expires_at > $2
         RETURNING provider, verifier, redirect, link_account_id",
    )
    .bind(state)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        let link: Option<String> = row.try_get("link_account_id").map_err(DbError::sql)?;
        Ok(Taken {
            provider: row.try_get("provider").map_err(DbError::sql)?,
            verifier: row.try_get("verifier").map_err(DbError::sql)?,
            redirect: row.try_get("redirect").map_err(DbError::sql)?,
            link_account: link.and_then(|l| l.parse().ok()),
        })
    })
    .transpose()
}
