//! Browser sessions.

use ever_one_core::{AccountId, SessionId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};

use crate::tokens;

/// How long a session lives without being revoked.
pub const SESSION_TTL: Duration = Duration::days(30);

/// A freshly created session: the raw token goes into the cookie and nowhere else.
#[derive(Debug, Clone)]
pub struct NewSession {
    /// The session id.
    pub id: SessionId,
    /// The raw cookie value.
    pub token: String,
    /// The CSRF token (double-submit cookie).
    pub csrf: String,
    /// When it expires.
    pub expires_at: OffsetDateTime,
}

/// How a session is created: the method it signed in with, the one workspace it is bound to
/// (a team's own SSO, spec 011 I4; `None` reaches the whole account) and how long it lives.
#[derive(Debug, Clone, Copy)]
pub struct Kind<'a> {
    /// `email`, a login provider id, or `sso:<config_id>`.
    pub auth_method: &'a str,
    /// The only workspace the session may act in.
    pub scope: Option<WorkspaceId>,
    /// Lifetime.
    pub ttl: Duration,
}

impl<'a> Kind<'a> {
    /// An account-wide session for `auth_method`, living [`SESSION_TTL`].
    #[must_use]
    pub const fn account_wide(auth_method: &'a str) -> Self {
        Self {
            auth_method,
            scope: None,
            ttl: SESSION_TTL,
        }
    }
}

/// Creates a session.
///
/// # Errors
/// Storage failures.
pub async fn create(
    tx: &mut PgConnection,
    account: AccountId,
    workspace: Option<WorkspaceId>,
    kind: Kind<'_>,
    user_agent: Option<&str>,
    ip: Option<&str>,
    now: OffsetDateTime,
) -> DbResult<NewSession> {
    let id = SessionId::new();
    let token = tokens::generate();
    let expires_at = now + kind.ttl;
    // A bound session's active workspace is its scope, whatever the caller asked.
    let workspace = kind.scope.or(workspace);
    sqlx::query(
        "INSERT INTO one_sessions
             (id, token_hash, account_id, active_workspace_id, auth_method, user_agent, ip, expires_at,
              scope_workspace_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id.to_string())
    .bind(tokens::hash(&token))
    .bind(account.to_string())
    .bind(workspace.map(|w| w.to_string()))
    .bind(kind.auth_method)
    .bind(user_agent.map(|ua| ua.chars().take(255).collect::<String>()))
    .bind(ip)
    .bind(expires_at)
    .bind(kind.scope.map(|w| w.to_string()))
    .execute(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    Ok(NewSession {
        id,
        token,
        csrf: tokens::short(24),
        expires_at,
    })
}

/// A live session as the resolver sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    /// Session id.
    pub id: SessionId,
    /// Its account.
    pub account: AccountId,
    /// The active workspace, if one is set.
    pub workspace: Option<WorkspaceId>,
    /// The one workspace a team's SSO session is bound to (spec 011 I4).
    pub scope: Option<WorkspaceId>,
    /// Last activity.
    pub last_seen_at: OffsetDateTime,
}

/// Resolves a raw cookie token to a live session.
///
/// # Errors
/// Storage failures.
pub async fn resolve(
    conn: &mut PgConnection,
    token: &str,
    now: OffsetDateTime,
) -> DbResult<Option<Live>> {
    let row = sqlx::query(
        "SELECT s.id, s.account_id, s.active_workspace_id, s.scope_workspace_id, s.last_seen_at
         FROM one_sessions s JOIN one_accounts a ON a.id = s.account_id
         WHERE s.token_hash = $1 AND s.revoked_at IS NULL AND s.expires_at > $2
           AND a.deleted_at IS NULL AND a.kind = 'person'",
    )
    .bind(tokens::hash(token))
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    row.map(|row| {
        let id: String = row.try_get("id").map_err(DbError::sql)?;
        let account: String = row.try_get("account_id").map_err(DbError::sql)?;
        let workspace: Option<String> = row.try_get("active_workspace_id").map_err(DbError::sql)?;
        let scope: Option<String> = row.try_get("scope_workspace_id").map_err(DbError::sql)?;
        // A scope that does not parse is a session that reaches nothing, never one that
        // reaches everything.
        let scope = match scope {
            Some(s) => Some(
                s.parse()
                    .map_err(|e| DbError::Sql(format!("bad session scope: {e}")))?,
            ),
            None => None,
        };
        Ok(Live {
            id: id
                .parse()
                .map_err(|e| DbError::Sql(format!("bad session id: {e}")))?,
            account: account
                .parse()
                .map_err(|e| DbError::Sql(format!("bad account id: {e}")))?,
            workspace: workspace.and_then(|w| w.parse().ok()),
            scope,
            last_seen_at: row.try_get("last_seen_at").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Records activity (callers throttle this to once a minute).
///
/// # Errors
/// Storage failures.
pub async fn touch(conn: &mut PgConnection, id: SessionId, now: OffsetDateTime) -> DbResult<()> {
    sqlx::query("UPDATE one_sessions SET last_seen_at = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Makes a workspace active for this session.
///
/// # Errors
/// Storage failures.
pub async fn set_workspace(
    conn: &mut PgConnection,
    id: SessionId,
    workspace: WorkspaceId,
) -> DbResult<()> {
    sqlx::query("UPDATE one_sessions SET active_workspace_id = $2 WHERE id = $1")
        .bind(id.to_string())
        .bind(workspace.to_string())
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// Revokes one session of an account. Returns whether a session was revoked.
///
/// # Errors
/// Storage failures.
pub async fn revoke(conn: &mut PgConnection, account: AccountId, id: SessionId) -> DbResult<bool> {
    let result = sqlx::query(
        "UPDATE one_sessions SET revoked_at = now()
         WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL",
    )
    .bind(id.to_string())
    .bind(account.to_string())
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}

/// Records that a live session proved `method` (spec 011 D6): it then satisfies a team that
/// requires that method, until `expires_at`. Proving it again extends it.
///
/// # Errors
/// Storage failures.
pub async fn add_proof(
    conn: &mut PgConnection,
    session: SessionId,
    method: &str,
    expires_at: OffsetDateTime,
) -> DbResult<()> {
    sqlx::query(
        "INSERT INTO one_session_proofs (session_id, method, expires_at) VALUES ($1, $2, $3)
         ON CONFLICT (session_id, method)
           DO UPDATE SET proven_at = now(), expires_at = EXCLUDED.expires_at",
    )
    .bind(session.to_string())
    .bind(method)
    .bind(expires_at)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// The method a session signed in with.
///
/// # Errors
/// Storage failures.
pub async fn method_of(conn: &mut PgConnection, session: SessionId) -> DbResult<Option<String>> {
    sqlx::query_scalar("SELECT auth_method FROM one_sessions WHERE id = $1")
        .bind(session.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::sql)
}

/// Whether a live session satisfies `method`: it signed in with it, or holds an unexpired proof.
///
/// # Errors
/// Storage failures.
pub async fn satisfies(
    conn: &mut PgConnection,
    session: SessionId,
    method: &str,
) -> DbResult<bool> {
    sqlx::query_scalar(
        "SELECT s.auth_method = $2 OR EXISTS (
                    SELECT 1 FROM one_session_proofs p
                     WHERE p.session_id = s.id AND p.method = $2 AND p.expires_at > now())
           FROM one_sessions s WHERE s.id = $1",
    )
    .bind(session.to_string())
    .bind(method)
    .fetch_optional(&mut *conn)
    .await
    .map(Option::unwrap_or_default)
    .map_err(DbError::sql)
}

fn ids(rows: &[sqlx::postgres::PgRow]) -> DbResult<Vec<(AccountId, SessionId)>> {
    rows.iter()
        .map(|r| {
            let account: String = r.try_get("account_id").map_err(DbError::sql)?;
            let id: String = r.try_get("id").map_err(DbError::sql)?;
            Ok((
                account
                    .parse()
                    .map_err(|e| DbError::Sql(format!("bad account id: {e}")))?,
                id.parse()
                    .map_err(|e| DbError::Sql(format!("bad session id: {e}")))?,
            ))
        })
        .collect()
}

/// Revokes every live session that signed in with `method` (of one account, or of all), and
/// deletes the proofs of `method` on theirs (spec 011 I7). Returns the sessions revoked, so the
/// caller can tell each person's open streams.
///
/// # Errors
/// Storage failures.
pub async fn revoke_by_method(
    conn: &mut PgConnection,
    method: &str,
    account: Option<AccountId>,
) -> DbResult<Vec<(AccountId, SessionId)>> {
    let account = account.map(|a| a.to_string());
    sqlx::query(
        "DELETE FROM one_session_proofs p USING one_sessions s
          WHERE p.session_id = s.id AND p.method = $1 AND ($2::text IS NULL OR s.account_id = $2)",
    )
    .bind(method)
    .bind(&account)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    let rows = sqlx::query(
        "UPDATE one_sessions SET revoked_at = now()
          WHERE auth_method = $1 AND revoked_at IS NULL AND ($2::text IS NULL OR account_id = $2)
          RETURNING id, account_id",
    )
    .bind(method)
    .bind(&account)
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    ids(&rows)
}

/// Revokes an account's sessions bound to `workspace` (a member removed from a team: spec 011 I7).
///
/// # Errors
/// Storage failures.
pub async fn revoke_scoped(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    account: AccountId,
) -> DbResult<Vec<(AccountId, SessionId)>> {
    let rows = sqlx::query(
        "UPDATE one_sessions SET revoked_at = now()
          WHERE scope_workspace_id = $1 AND account_id = $2 AND revoked_at IS NULL
          RETURNING id, account_id",
    )
    .bind(workspace.to_string())
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    ids(&rows)
}

/// A session as listed in account settings.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    /// Id.
    pub id: SessionId,
    /// How it signed in: `email`, a provider id, or `sso:<config>`.
    pub method: String,
    /// The one team a team-SSO session is bound to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_workspace_id: Option<String>,
    /// Browser user agent.
    pub user_agent: Option<String>,
    /// Client IP at sign-in.
    pub ip: Option<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last activity.
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen_at: OffsetDateTime,
    /// Whether this is the session making the request.
    pub current: bool,
}

/// An account's live sessions, newest first.
///
/// # Errors
/// Storage failures.
pub async fn list(
    conn: &mut PgConnection,
    account: AccountId,
    current: SessionId,
) -> DbResult<Vec<Listed>> {
    let rows = sqlx::query(
        "SELECT id, auth_method, scope_workspace_id, user_agent, ip, created_at, last_seen_at
           FROM one_sessions
         WHERE account_id = $1 AND revoked_at IS NULL AND expires_at > now()
         ORDER BY last_seen_at DESC LIMIT 100",
    )
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|row| {
            let id: String = row.try_get("id").map_err(DbError::sql)?;
            let id: SessionId = id
                .parse()
                .map_err(|e| DbError::Sql(format!("bad session id: {e}")))?;
            Ok(Listed {
                id,
                method: row.try_get("auth_method").map_err(DbError::sql)?,
                scope_workspace_id: row.try_get("scope_workspace_id").map_err(DbError::sql)?,
                user_agent: row.try_get("user_agent").map_err(DbError::sql)?,
                ip: row.try_get("ip").map_err(DbError::sql)?,
                created_at: row.try_get("created_at").map_err(DbError::sql)?,
                last_seen_at: row.try_get("last_seen_at").map_err(DbError::sql)?,
                current: id == current,
            })
        })
        .collect()
}
