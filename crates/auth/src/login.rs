//! One-shot sign-in links.

use ever_one_db::{DbError, DbResult};
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};

use crate::tokens;

/// How long a sign-in link stays valid.
pub const LINK_TTL: Duration = Duration::minutes(15);

/// Issues a link token for `email` ([`LINK_PREFIX`] and 32 random bytes); returns the raw token
/// (it goes into the email, nowhere else).
///
/// # Errors
/// Storage failures.
pub async fn issue(
    tx: &mut PgConnection,
    email: &str,
    redirect: Option<&str>,
    now: OffsetDateTime,
) -> DbResult<String> {
    let token = link_token();
    sqlx::query(
        "INSERT INTO one_login_tokens (token_hash, email, redirect, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(tokens::hash(&token))
    .bind(email)
    .bind(redirect)
    .bind(now + LINK_TTL)
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok(token)
}

/// What every sign-in link's token starts with (spec 081): the assistant's scrubbing hides it by
/// its whole shape (`ever_one_secrets_api::redact`), inside the link too. A link without the prefix
/// keeps working until it expires: a link is found by the hash of its whole token.
pub const LINK_PREFIX: &str = "osin_";

/// A new link's token: [`LINK_PREFIX`] and 32 random bytes.
fn link_token() -> String {
    format!("{LINK_PREFIX}{}", tokens::generate())
}

/// What a consumed link proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proven {
    /// The email the link was sent to.
    pub email: String,
    /// Where to land after sign-in.
    pub redirect: Option<String>,
}

/// Consumes a link token. `None` when unknown, expired or already used. Exactly one of two
/// concurrent consumers wins: the consuming UPDATE is the gate.
///
/// # Errors
/// Storage failures.
pub async fn consume(
    tx: &mut PgConnection,
    token: &str,
    now: OffsetDateTime,
) -> DbResult<Option<Proven>> {
    let row = sqlx::query(
        "UPDATE one_login_tokens SET consumed_at = $2
         WHERE token_hash = $1 AND consumed_at IS NULL AND expires_at > $2
         RETURNING email, redirect",
    )
    .bind(tokens::hash(token))
    .bind(now)
    .fetch_optional(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        Ok(Proven {
            email: row.try_get("email").map_err(DbError::sql)?,
            redirect: row.try_get("redirect").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// The address a still-valid link would sign in — so the verify page can ask "continue as …?"
/// before consuming it (a page that consumed on load would let an attacker sign a victim into
/// the attacker's account by sending them a link).
///
/// # Errors
/// Storage failures.
pub async fn peek(
    conn: &mut PgConnection,
    token: &str,
    now: OffsetDateTime,
) -> DbResult<Option<String>> {
    let row = sqlx::query(
        "SELECT email FROM one_login_tokens WHERE token_hash = $1 AND consumed_at IS NULL AND expires_at > $2",
    )
    .bind(tokens::hash(token))
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|r| r.try_get("email").map_err(DbError::sql))
        .transpose()
}

/// Deletes expired sign-in links and OAuth states (scheduled).
///
/// # Errors
/// Storage failures.
pub async fn prune(conn: &mut PgConnection, now: OffsetDateTime) -> DbResult<u64> {
    let links =
        sqlx::query("DELETE FROM one_login_tokens WHERE expires_at < $1 - interval '1 day'")
            .bind(now)
            .execute(&mut *conn)
            .await
            .map_err(DbError::sql)?
            .rows_affected();
    let states = sqlx::query("DELETE FROM one_oauth_states WHERE expires_at < $1")
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?
        .rows_affected();
    Ok(links + states)
}

/// Only same-site relative paths are honoured as post-sign-in redirects (no open redirect).
#[must_use]
pub fn safe_redirect(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    // Browsers drop tabs/newlines and treat `\\` as `/` when parsing a Location, so `/\t/evil`
    // or `/\\evil` would become `//evil` — refuse any control character or backslash anywhere.
    let ok = value.starts_with('/')
        && !value.starts_with("//")
        && !value.chars().any(|c| c.is_control() || c == '\\')
        && !value.contains("://")
        && value.len() <= 512;
    ok.then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{link_token, safe_redirect};

    /// Spec 081: a new link's token carries its prefix and is 32 random bytes after it, and the
    /// assistant's scrubbing hides it by its whole shape, inside the link too.
    #[test]
    fn a_new_link_token_is_prefixed_and_scrubbed_by_its_shape() {
        use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

        let token = link_token();
        assert!(token.starts_with("osin_"), "{token}");
        assert_eq!(token.len(), "osin_".len() + 43, "{token}");
        assert_ne!(link_token(), token);
        assert_eq!(
            scrub_key_shapes(&format!(
                "my link: https://one.example/auth/verify?token={token} thanks"
            )),
            format!("my link: https://one.example/auth/verify?token={KEY_LABEL} thanks")
        );
    }

    #[test]
    fn only_relative_paths_survive() {
        assert_eq!(
            safe_redirect(Some("/projects/new")),
            Some("/projects/new".into())
        );
        assert_eq!(safe_redirect(Some("https://evil.example")), None);
        assert_eq!(safe_redirect(Some("//evil.example")), None);
        assert_eq!(safe_redirect(Some("/\\evil.example")), None);
        assert_eq!(safe_redirect(Some("projects")), None);
        assert_eq!(safe_redirect(Some("/\t/evil.example")), None);
        assert_eq!(safe_redirect(Some("/x\\y")), None);
        assert_eq!(safe_redirect(Some("/\n/evil.example")), None);
        assert_eq!(safe_redirect(None), None);
    }
}
