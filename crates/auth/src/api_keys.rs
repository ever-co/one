//! API keys: `one_<prefix>_<secret>` (personal) or `oned_<prefix>_<secret>` (a service account's
//! deploy token, spec 044 / H23 decision 14), scoped to one workspace. A key may be paused, and
//! rolled to a new secret while the old one still works for an overlap (decision 15).

use ever_one_core::{AccountId, WorkspaceId};
use ever_one_db::{DbError, DbResult};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use ulid::Ulid;

use crate::tokens;

/// How every key the MCP OAuth flow issues is named (`MCP: <client>`): such a key acts for a
/// third-party client, so `ever-auth` never hands it the person's GitHub token (spec 009). A
/// person who names a personal key this way only gives up that one thing.
pub const MCP_NAME_PREFIX: &str = "MCP: ";

/// A key as created: the raw value is shown once.
#[derive(Debug, Clone, Serialize)]
pub struct Issued {
    /// Row id.
    pub id: String,
    /// The full key. Never stored, never shown again.
    pub key: String,
    /// The visible prefix.
    pub prefix: String,
}

/// A key as resolved for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The key's row id.
    pub id: String,
    /// The owning account.
    pub account: AccountId,
    /// The only workspace the key may act in.
    pub workspace: WorkspaceId,
    /// Narrowing scopes (empty = the member's full permissions).
    pub scopes: Vec<String>,
    /// Approved from a team's single sign-on session.
    pub team_sso: bool,
}

/// What a raw key looked up to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// A live key.
    Live(Resolved),
    /// A key that exists and is paused (spec 044 / H23 decision 15): 401 `key_paused`.
    Paused,
    /// A key used from outside its `allowed_cidrs` (decision 14).
    AddressRefused,
    /// A key over its `rate_limit_per_minute` (decision 14; deploy tokens: 600 by default).
    RateLimited,
    /// No such key, or a revoked or expired one.
    Unknown,
}

/// The printed form of a key of `kind`: `one_` for personal and federated keys, `oned_` for deploy
/// tokens.
#[must_use]
pub fn scheme_of(kind: &str) -> &'static str {
    if kind == "deploy" { "oned" } else { "one" }
}

/// The lookup prefix of a raw key, whichever scheme it is printed in.
fn prefix_of(raw: &str) -> Option<&str> {
    raw.strip_prefix("oned_")
        .or_else(|| raw.strip_prefix("one_"))
        .and_then(|rest| rest.split_once('_'))
        .map(|(p, _)| p)
}

/// Marks a key as approved from a team's single sign-on session (spec 011 T-b).
///
/// # Errors
/// Storage failures.
pub async fn mark_team_sso(conn: &mut PgConnection, id: &str) -> DbResult<()> {
    sqlx::query("UPDATE one_api_keys SET team_sso = true WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    Ok(())
}

/// A key's narrowing scopes, by id.
///
/// # Errors
/// Storage failures.
pub async fn scopes(conn: &mut PgConnection, id: &str) -> DbResult<Vec<String>> {
    let row = sqlx::query("SELECT scopes FROM one_api_keys WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    row.map(|r| r.try_get("scopes").map_err(DbError::sql))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// What a key says about itself (never its secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// Display name.
    pub name: String,
    /// Narrowing scopes (empty = the member's full permissions).
    pub scopes: Vec<String>,
    /// Expiry.
    pub expires_at: Option<OffsetDateTime>,
}

/// A key's name, scopes and expiry, by id (revoked or not: the caller resolved it first).
///
/// # Errors
/// Storage failures.
pub async fn describe(conn: &mut PgConnection, id: &str) -> DbResult<Option<KeyInfo>> {
    let row = sqlx::query("SELECT name, scopes, expires_at FROM one_api_keys WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(DbError::sql)?;
    row.map(|r| {
        Ok(KeyInfo {
            name: r.try_get("name").map_err(DbError::sql)?,
            scopes: r.try_get("scopes").map_err(DbError::sql)?,
            expires_at: r.try_get("expires_at").map_err(DbError::sql)?,
        })
    })
    .transpose()
}

/// Creates a key.
///
/// # Errors
/// Storage failures.
#[allow(
    clippy::too_many_arguments,
    reason = "one row: who, where, what for, how long, and under which sign-in method"
)]
pub async fn issue(
    conn: &mut PgConnection,
    account: AccountId,
    workspace: WorkspaceId,
    name: &str,
    scopes: &[String],
    expires_at: Option<OffsetDateTime>,
    auth_method: Option<&str>,
) -> DbResult<Issued> {
    insert(
        conn,
        &NewKey {
            account,
            workspace,
            name,
            scopes,
            expires_at,
            auth_method,
            kind: "personal",
        },
    )
    .await
}

/// Issues a deploy token (`oned_…`, spec 044 / H23 decision 14) for service account `account` in
/// `workspace`: no narrowing scopes (the account's bindings are its rights). `auth_method` is the
/// sign-in method its issuer satisfied (spec 011 D9), so a team that requires one accepts it.
///
/// # Errors
/// Storage failures.
pub async fn issue_deploy(
    conn: &mut PgConnection,
    account: AccountId,
    workspace: WorkspaceId,
    name: &str,
    expires_at: OffsetDateTime,
    auth_method: Option<&str>,
) -> DbResult<Issued> {
    insert(
        conn,
        &NewKey {
            account,
            workspace,
            name,
            scopes: &[],
            expires_at: Some(expires_at),
            auth_method,
            kind: "deploy",
        },
    )
    .await
}

/// Issues a federated key (spec 044 / H23 decision 16) for service account `account`: what a CI
/// job's OIDC token is exchanged for, printed `one_…`, living until `expires_at` (15 minutes).
/// `auth_method` is the team's sign-in requirement at the exchange (spec 011 D9).
///
/// # Errors
/// Storage failures.
pub async fn issue_federated(
    conn: &mut PgConnection,
    account: AccountId,
    workspace: WorkspaceId,
    name: &str,
    expires_at: OffsetDateTime,
    auth_method: Option<&str>,
) -> DbResult<Issued> {
    insert(
        conn,
        &NewKey {
            account,
            workspace,
            name,
            scopes: &[],
            expires_at: Some(expires_at),
            auth_method,
            kind: "federated",
        },
    )
    .await
}

/// One key row to write.
struct NewKey<'a> {
    account: AccountId,
    workspace: WorkspaceId,
    name: &'a str,
    scopes: &'a [String],
    expires_at: Option<OffsetDateTime>,
    auth_method: Option<&'a str>,
    kind: &'static str,
}

async fn insert(conn: &mut PgConnection, new: &NewKey<'_>) -> DbResult<Issued> {
    let prefix: String = tokens::short(6)
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let key = format!("{}_{prefix}_{}", scheme_of(new.kind), tokens::generate());
    let id = Ulid::new().to_string();
    sqlx::query(
        "INSERT INTO one_api_keys (id, prefix, key_hash, account_id, workspace_id, name, scopes,
                expires_at, auth_method, kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(&id)
    .bind(&prefix)
    .bind(tokens::hash(&key))
    .bind(new.account.to_string())
    .bind(new.workspace.to_string())
    .bind(new.name)
    .bind(new.scopes)
    .bind(new.expires_at)
    .bind(new.auth_method)
    .bind(new.kind)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(Issued { id, key, prefix })
}

/// The sign-in method the key's issuer satisfied in its workspace (spec 011 D9); `None` for keys
/// issued before methods were recorded.
///
/// # Errors
/// Storage failures.
pub async fn method_of(conn: &mut PgConnection, id: &str) -> DbResult<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT auth_method FROM one_api_keys WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .flatten())
}

/// Revokes the live keys issued under `method` (of one account, or of all). Returns how many.
///
/// # Errors
/// Storage failures.
pub async fn revoke_by_method(
    conn: &mut PgConnection,
    method: &str,
    account: Option<AccountId>,
) -> DbResult<u64> {
    Ok(sqlx::query(
        "UPDATE one_api_keys SET revoked_at = now()
          WHERE auth_method = $1 AND revoked_at IS NULL AND ($2::text IS NULL OR account_id = $2)",
    )
    .bind(method)
    .bind(account.map(|a| a.to_string()))
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?
    .rows_affected())
}

/// What a deploy token may make of requests a minute when it names no limit (decision 14).
pub const DEPLOY_RATE_LIMIT: i32 = 600;

/// Resolves a raw key used from `client`: live, paused, outside its networks, over its rate limit,
/// or unknown (also revoked or expired). After a roll, the previous secret resolves too until
/// `overlap_until`. A live key's use counts toward its rate limit.
///
/// # Errors
/// Storage failures.
pub async fn resolve(
    conn: &mut PgConnection,
    raw: &str,
    now: OffsetDateTime,
    client: Option<std::net::IpAddr>,
) -> DbResult<Lookup> {
    let Some(prefix) = prefix_of(raw) else {
        return Ok(Lookup::Unknown);
    };
    let hash = tokens::hash(raw);
    let found = sqlx::query(
        "SELECT id, paused_at IS NOT NULL AS paused,
                (allowed_cidrs IS NULL OR cardinality(allowed_cidrs) = 0
                 OR ($4::inet IS NOT NULL AND $4::inet <<= ANY(allowed_cidrs))) AS address_ok,
                COALESCE(rate_limit_per_minute, CASE WHEN kind = 'deploy' THEN $5 END) AS rate_limit
           FROM one_api_keys
          WHERE prefix = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > $3)
            AND (key_hash = $2 OR (rolled_hash = $2 AND overlap_until > $3))",
    )
    .bind(prefix)
    .bind(&hash)
    .bind(now)
    .bind(client.map(|ip| ip.to_string()))
    .bind(DEPLOY_RATE_LIMIT)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    let Some(found) = found else {
        return Ok(Lookup::Unknown);
    };
    if found.try_get::<bool, _>("paused").map_err(DbError::sql)? {
        return Ok(Lookup::Paused);
    }
    if !found
        .try_get::<bool, _>("address_ok")
        .map_err(DbError::sql)?
    {
        return Ok(Lookup::AddressRefused);
    }
    if let Some(limit) = found
        .try_get::<Option<i32>, _>("rate_limit")
        .map_err(DbError::sql)?
    {
        let id: String = found.try_get("id").map_err(DbError::sql)?;
        if !crate::rate::hit_sliding(conn, &format!("api_key:{id}"), 60, limit, now).await? {
            return Ok(Lookup::RateLimited);
        }
    }
    let row = sqlx::query(
        "UPDATE one_api_keys SET last_used_at = $2 WHERE prefix = $1
         RETURNING id, account_id, workspace_id, scopes, team_sso",
    )
    .bind(prefix)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    let Some(row) = row else {
        return Ok(Lookup::Unknown);
    };
    let account: String = row.try_get("account_id").map_err(DbError::sql)?;
    let workspace: String = row.try_get("workspace_id").map_err(DbError::sql)?;
    Ok(Lookup::Live(Resolved {
        id: row.try_get("id").map_err(DbError::sql)?,
        account: account
            .parse()
            .map_err(|e| DbError::Sql(format!("bad account id: {e}")))?,
        workspace: workspace
            .parse()
            .map_err(|e| DbError::Sql(format!("bad workspace id: {e}")))?,
        scopes: row.try_get("scopes").map_err(DbError::sql)?,
        team_sso: row.try_get("team_sso").map_err(DbError::sql)?,
    }))
}

/// Pauses (`true`) or resumes (`false`) one of an account's live keys. Returns whether it changed.
///
/// # Errors
/// Storage failures.
pub async fn set_paused(
    conn: &mut PgConnection,
    account: AccountId,
    id: &str,
    paused: bool,
) -> DbResult<bool> {
    let result = sqlx::query(
        "UPDATE one_api_keys
            SET paused_at = CASE WHEN $3 THEN COALESCE(paused_at, now()) ELSE NULL END
          WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(account.to_string())
    .bind(paused)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}

/// What narrows a key beyond its token scopes (spec 044 / H23 decisions 14 and 15).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limits {
    /// The scopes it may act in (`restrict`): a JSON array of `{"project": …}`,
    /// `{"environment": …, "project": …}`, `{"resource": …, "environment": …, "project": …}` or
    /// `{"target": …}`; `None` = everywhere its owner may act.
    pub restrict: Option<serde_json::Value>,
    /// The networks it may be used from (`a.b.c.d/n`, IPv6 too); empty = any.
    pub allowed_cidrs: Vec<String>,
    /// Requests a minute; `None` = no limit (a deploy token's default is 600).
    pub rate_limit_per_minute: Option<i32>,
}

/// The keys of a `restrict` entry.
const RESTRICT_KEYS: [&str; 4] = ["project", "environment", "resource", "target"];

impl Limits {
    /// Limits from a request, checked: 1 to 50 `restrict` entries, each `{project}`,
    /// `{environment, project}`, `{resource, environment, project}` or `{target}`; at most 20
    /// networks (`address/bits`); a rate limit of 1 to 100,000 requests a minute.
    ///
    /// # Errors
    /// What is wrong, for the person.
    pub fn checked(
        restrict: Option<Vec<serde_json::Value>>,
        allowed_cidrs: Vec<String>,
        rate_limit_per_minute: Option<i32>,
    ) -> Result<Self, String> {
        if let Some(restrict) = &restrict {
            if restrict.is_empty() || restrict.len() > 50 {
                return Err("`restrict` names 1 to 50 scopes".into());
            }
            if !restrict.iter().all(restrict_entry_shaped) {
                return Err("a `restrict` entry is {project}, {environment, project},                      {resource, environment, project} or {target}"
                    .into());
            }
        }
        if allowed_cidrs.len() > 20 {
            return Err("at most 20 networks".into());
        }
        for cidr in &allowed_cidrs {
            let (ip, bits) = cidr.split_once('/').unwrap_or((cidr.as_str(), ""));
            let max = match ip.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(_)) => 32,
                Ok(std::net::IpAddr::V6(_)) => 128,
                Err(_) => return Err(format!("`{cidr}` is not a network")),
            };
            if !bits.parse::<u8>().is_ok_and(|b| b <= max) {
                return Err(format!("`{cidr}` is not a network (address/bits)"));
            }
        }
        if rate_limit_per_minute.is_some_and(|n| !(1..=100_000).contains(&n)) {
            return Err("a rate limit is 1 to 100,000 requests a minute".into());
        }
        Ok(Self {
            restrict: restrict.map(serde_json::Value::Array),
            allowed_cidrs,
            rate_limit_per_minute,
        })
    }
}

fn restrict_entry_shaped(entry: &serde_json::Value) -> bool {
    let ids = RESTRICT_KEYS
        .iter()
        .filter_map(|k| entry.get(*k).and_then(serde_json::Value::as_str))
        .count();
    let known = entry
        .as_object()
        .is_some_and(|o| o.keys().all(|k| RESTRICT_KEYS.contains(&k.as_str())));
    let shaped = match (
        entry.get("resource").is_some(),
        entry.get("environment").is_some(),
        entry.get("project").is_some(),
        entry.get("target").is_some(),
    ) {
        (true, true, true, false) => ids == 3,
        (false, true, true, false) => ids == 2,
        (false, false, true, false) | (false, false, false, true) => ids == 1,
        _ => false,
    };
    known && shaped
}

/// Sets a key's [`Limits`].
///
/// # Errors
/// Storage failures; a network Postgres cannot read as `cidr`.
pub async fn set_limits(conn: &mut PgConnection, id: &str, limits: &Limits) -> DbResult<()> {
    sqlx::query(
        "UPDATE one_api_keys
            SET restrict = $2,
                allowed_cidrs = CASE WHEN cardinality($3::text[]) = 0 THEN NULL
                                     ELSE $3::text[]::cidr[] END,
                rate_limit_per_minute = $4
          WHERE id = $1",
    )
    .bind(id)
    .bind(&limits.restrict)
    .bind(&limits.allowed_cidrs)
    .bind(limits.rate_limit_per_minute)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(())
}

/// The longest overlap a roll may keep the old secret for (decision 15: 0–24 hours).
pub const MAX_OVERLAP: Duration = Duration::hours(24);

/// Rolls one of an account's live keys to a new secret (decision 15). The old secret keeps
/// working until `overlap` has passed (0 ends it at once); the prefix, scopes and expiry stay.
/// `None` when the key is not the account's, or not live.
///
/// # Errors
/// Storage failures.
pub async fn roll(
    conn: &mut PgConnection,
    account: AccountId,
    id: &str,
    overlap: Duration,
) -> DbResult<Option<Issued>> {
    let row = sqlx::query(
        "SELECT prefix, kind FROM one_api_keys
          WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(account.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let prefix: String = row.try_get("prefix").map_err(DbError::sql)?;
    let kind: String = row.try_get("kind").map_err(DbError::sql)?;
    let key = format!("{}_{prefix}_{}", scheme_of(&kind), tokens::generate());
    let overlap = overlap.clamp(Duration::ZERO, MAX_OVERLAP);
    sqlx::query(
        // No overlap keeps no old secret at all (not one valid until "now", which another
        // clock could still see as the future).
        "UPDATE one_api_keys
            SET rolled_hash = CASE WHEN $3 > interval '0' THEN key_hash END,
                overlap_until = CASE WHEN $3 > interval '0' THEN now() + $3 END,
                key_hash = $2
          WHERE id = $1",
    )
    .bind(id)
    .bind(tokens::hash(&key))
    .bind(overlap)
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(Some(Issued {
        id: id.to_owned(),
        key,
        prefix,
    }))
}

/// A key as listed.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    /// Row id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Visible prefix (`one_<prefix>_…`, or `oned_<prefix>_…` for a deploy token).
    pub prefix: String,
    /// The workspace it acts in.
    pub workspace_id: String,
    /// Narrowing scopes.
    pub scopes: Vec<String>,
    /// Created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Last used.
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
    /// Expiry.
    #[serde(with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    /// `personal`, `deploy` or `federated`.
    pub kind: String,
    /// When it was paused (a paused key answers 401 `key_paused`).
    #[serde(with = "time::serde::rfc3339::option")]
    pub paused_at: Option<OffsetDateTime>,
    /// After a roll, until when the previous secret still works.
    #[serde(with = "time::serde::rfc3339::option")]
    pub overlap_until: Option<OffsetDateTime>,
}

/// An account's live keys.
///
/// # Errors
/// Storage failures.
pub async fn list(conn: &mut PgConnection, account: AccountId) -> DbResult<Vec<Listed>> {
    let rows = sqlx::query(
        "SELECT id, name, prefix, workspace_id, scopes, created_at, last_used_at, expires_at,
                kind, paused_at, overlap_until
         FROM one_api_keys WHERE account_id = $1 AND revoked_at IS NULL ORDER BY created_at DESC",
    )
    .bind(account.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    rows.iter()
        .map(|row| {
            Ok(Listed {
                id: row.try_get("id").map_err(DbError::sql)?,
                name: row.try_get("name").map_err(DbError::sql)?,
                prefix: row.try_get("prefix").map_err(DbError::sql)?,
                workspace_id: row.try_get("workspace_id").map_err(DbError::sql)?,
                scopes: row.try_get("scopes").map_err(DbError::sql)?,
                created_at: row.try_get("created_at").map_err(DbError::sql)?,
                last_used_at: row.try_get("last_used_at").map_err(DbError::sql)?,
                expires_at: row.try_get("expires_at").map_err(DbError::sql)?,
                kind: row.try_get("kind").map_err(DbError::sql)?,
                paused_at: row.try_get("paused_at").map_err(DbError::sql)?,
                overlap_until: row.try_get("overlap_until").map_err(DbError::sql)?,
            })
        })
        .collect()
}

/// Revokes one of an account's keys.
///
/// # Errors
/// Storage failures.
pub async fn revoke(conn: &mut PgConnection, account: AccountId, id: &str) -> DbResult<bool> {
    let result = sqlx::query(
        "UPDATE one_api_keys SET revoked_at = now()
         WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL",
    )
    .bind(id)
    .bind(account.to_string())
    .execute(&mut *conn)
    .await
    .map_err(DbError::sql)?;
    Ok(result.rows_affected() > 0)
}
