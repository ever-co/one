//! `admin` — the staff side of the platform (spec 006; plan phase 7: "`admin` app, staff scopes +
//! TOTP").
//!
//! - **Staff** are accounts listed in `p_admin.staff` with scopes (`admin:read`, `admin:staff`).
//!   The first staff come from `ONE_ADMIN_EMAILS` (primary emails, comma-separated), enrolled with
//!   every scope on their first visit.
//! - **Step-up:** every staff endpoint except `/me` and TOTP enrolment needs an **elevated browser
//!   session**: a TOTP code (RFC 6238, enrolled on first use) elevates the current session for 30
//!   minutes. API keys and the assistant are never staff. A code works once.
//! - **What staff can do (v1):** search accounts and workspaces, read a workspace's members, search
//!   the audit log across workspaces, and manage other staff. Every staff request is audited with
//!   the staff member's identity.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

/// RFC 6238 codes, shared with the account plugin's second factors (spec 044 decision 26a).
pub use ever_one_crypto::totp;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use ever_one_core::{AccountId, OneError, Principal};
use ever_one_crypto::Sealer;
use ever_one_db::{DbError, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Capability, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("admin"),
    name: "Admin",
    version: "0.1.0",
    description: "Staff tools behind TOTP step-up: directory, audit search, staff management.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::SecretsRead,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_ADMIN_EMAILS"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_023_200_000,
        name: "admin",
        sql: include_str!("../migrations/20261023200000_admin.sql"),
    },
    Migration {
        version: 20_261_023_210_000,
        name: "attempts",
        sql: include_str!("../migrations/20261023210000_attempts.sql"),
    },
];

/// Every staff scope.
pub const SCOPES: [&str; 6] = [
    "admin:read",
    "admin:staff",
    "admin:flags",
    "admin:billing",
    "admin:abuse",
    // Spec 021: register and replace apps in the catalogue (`PUT /v1/apps/{id}`).
    "admin:apps",
];
/// How long a step-up lasts.
const ELEVATION_MINUTES: i64 = 30;

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    sealer: Arc<Sealer>,
    issuer: String,
    bootstrap: Arc<Vec<String>>,
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

fn ts(t: Option<OffsetDateTime>) -> Value {
    t.and_then(|t| {
        t.format(&time::format_description::well_known::Rfc3339)
            .ok()
    })
    .map_or(Value::Null, Value::String)
}

/// The staff record of `account`, enrolling a bootstrap address on first sight.
async fn staff_of(deps: &Deps, account: AccountId) -> Result<Option<Staff>, OneError> {
    let id = account.to_string();
    let row = sqlx::query(
        "SELECT scopes, totp_confirmed, totp_secret_sealed IS NOT NULL AS has_secret
           FROM p_admin.staff WHERE account_id = $1",
    )
    .bind(&id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    if let Some(r) = row {
        return Ok(Some(Staff {
            account,
            scopes: r.try_get("scopes").map_err(pg)?,
            totp_confirmed: r.try_get("totp_confirmed").map_err(pg)?,
            has_secret: r.try_get("has_secret").map_err(pg)?,
        }));
    }
    if deps.bootstrap.is_empty() {
        return Ok(None);
    }
    // `ONE_ADMIN_EMAILS` seeds the first staff only: once anyone is staff, staff are managed in
    // the app (removing a bootstrap admin never re-enrols them).
    let any_staff = sqlx::query("SELECT 1 FROM p_admin.staff LIMIT 1")
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?
        .is_some();
    if any_staff {
        return Ok(None);
    }
    let email: Option<String> =
        sqlx::query("SELECT email FROM one_emails WHERE account_id = $1 AND is_primary LIMIT 1")
            .bind(&id)
            .fetch_optional(&deps.pool)
            .await
            .map_err(pg)?
            .and_then(|r| r.try_get("email").ok());
    let Some(email) = email.filter(|e| deps.bootstrap.iter().any(|b| b == e)) else {
        return Ok(None);
    };
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, 'bootstrap')
         ON CONFLICT (account_id) DO NOTHING",
    )
    .bind(&id)
    .bind(SCOPES.map(str::to_owned).to_vec())
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    tracing::info!(%email, "admin: bootstrap staff enrolled from ONE_ADMIN_EMAILS");
    Ok(Some(Staff {
        account,
        scopes: SCOPES.map(str::to_owned).to_vec(),
        totp_confirmed: false,
        has_secret: false,
    }))
}

struct Staff {
    account: AccountId,
    scopes: Vec<String>,
    totp_confirmed: bool,
    has_secret: bool,
}

/// The browser session a request came on; staff work never runs on keys or the assistant.
fn session_of(signed_in: &SignedIn) -> ApiResult<String> {
    match &signed_in.principal {
        Principal::Account { session, .. } => Ok(session.to_string()),
        _ => Err(ApiError::forbidden(
            "staff tools need a signed-in browser session",
        )),
    }
}

async fn elevated_until(deps: &Deps, session: &str) -> Result<Option<OffsetDateTime>, OneError> {
    Ok(sqlx::query(
        "SELECT expires_at FROM p_admin.elevations WHERE session_id = $1 AND expires_at > now()",
    )
    .bind(session)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .and_then(|r| r.try_get("expires_at").ok()))
}

/// Staff with `scope`, on an elevated session, or a refusal that says what is missing.
async fn require(deps: &Deps, signed_in: &SignedIn, scope: &str) -> ApiResult<Staff> {
    let session = session_of(signed_in)?;
    let Some(staff) = staff_of(deps, signed_in.account).await? else {
        return Err(ApiError::not_found("not found"));
    };
    if !staff.scopes.iter().any(|s| s == scope) {
        return Err(ApiError::forbidden(format!(
            "needs the `{scope}` staff scope"
        )));
    }
    if elevated_until(deps, &session).await?.is_none() {
        return Err(ApiError::forbidden(
            "step-up required: enter a TOTP code (POST /v1/admin/elevate)",
        ));
    }
    Ok(staff)
}

/// Records a staff request, failing closed: a request whose audit row cannot be written is
/// refused, so nothing a staff member reads or does goes unrecorded (security walkthrough T6).
async fn audit(
    deps: &Deps,
    signed_in: &SignedIn,
    action: &str,
    target: &str,
    data: Value,
) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(api)?;
    record(&mut tx, signed_in, action, target, data).await?;
    tx.commit().await.map_err(api)
}

/// Records a staff change in the change's own transaction.
async fn record(
    tx: &mut sqlx::PgConnection,
    signed_in: &SignedIn,
    action: &str,
    target: &str,
    data: Value,
) -> ApiResult<()> {
    let entry = ever_one_audit::Entry::new(&signed_in.principal, action)
        .target(target.to_owned())
        .data(data);
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(|e| ApiError::from(OneError::from(e)))
}

/// Answers the `staff` slot for other plugins (flags, contact, analytics).
struct Directory(Deps);

#[async_trait]
impl ever_one_staff_api::StaffDirectory for Directory {
    async fn standing(
        &self,
        principal: &Principal,
        scope: &str,
    ) -> Result<ever_one_staff_api::StaffStanding, OneError> {
        use ever_one_staff_api::StaffStanding;
        let Principal::Account { account, session } = principal else {
            return Ok(StaffStanding::None);
        };
        let Some(staff) = staff_of(&self.0, *account).await? else {
            return Ok(StaffStanding::None);
        };
        if !staff.scopes.iter().any(|s| s == scope) {
            return Ok(StaffStanding::None);
        }
        Ok(
            if elevated_until(&self.0, &session.to_string())
                .await?
                .is_some()
            {
                StaffStanding::Elevated
            } else {
                StaffStanding::NeedsStepUp
            },
        )
    }
}

// ── identity and step-up ────────────────────────────────────────────────────

async fn me(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Value>> {
    let Some(staff) = staff_of(&deps, signed_in.account).await? else {
        return Ok(Json(json!({ "staff": false })));
    };
    let until = match &signed_in.principal {
        Principal::Account { session, .. } => elevated_until(&deps, &session.to_string()).await?,
        _ => None,
    };
    Ok(Json(json!({
        "staff": true,
        "scopes": staff.scopes,
        "totp": if staff.totp_confirmed { "enabled" } else if staff.has_secret { "pending" } else { "none" },
        "elevated_until": ts(until),
    })))
}

/// Enrolling or confirming TOTP needs a sign-in from the last ten minutes: a stolen older session
/// cannot plant its own authenticator.
async fn require_fresh(deps: &Deps, session: &str) -> ApiResult<()> {
    let fresh = sqlx::query(
        "SELECT 1 FROM one_sessions WHERE id = $1 AND created_at > now() - interval '10 minutes'",
    )
    .bind(session)
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .is_some();
    if fresh {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "sign in again (within the last ten minutes) to set up two-step verification",
        ))
    }
}

async fn enroll(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Value>> {
    let session = session_of(&signed_in)?;
    require_fresh(&deps, &session).await?;
    let Some(staff) = staff_of(&deps, signed_in.account).await? else {
        return Err(ApiError::not_found("not found"));
    };
    if staff.totp_confirmed {
        return Err(ApiError::conflict(
            "TOTP is already enabled; another staff member with `admin:staff` can reset it",
        ));
    }
    let secret: [u8; 20] = rand::random();
    let sealed = deps
        .sealer
        .seal(&secret, &format!("admin:totp:{}", staff.account))
        .map_err(|e| ApiError::from(OneError::internal(e.to_string())))?;
    sqlx::query("UPDATE p_admin.staff SET totp_secret_sealed = $2 WHERE account_id = $1")
        .bind(staff.account.to_string())
        .bind(&sealed)
        .execute(&deps.pool)
        .await
        .map_err(api)?;
    let encoded = totp::base32(&secret);
    let label = format!("{}:{}", deps.issuer, staff.account);
    Ok(Json(json!({
        "secret": encoded,
        "otpauth_url": format!(
            "otpauth://totp/{}?secret={encoded}&issuer={}&algorithm=SHA1&digits=6&period=30",
            urlencode(&label), urlencode(&deps.issuer)
        ),
    })))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Code {
    code: String,
}

/// Checks a code once (a used step is refused) and elevates the session.
#[allow(
    clippy::too_many_lines,
    reason = "one linear step-up: lock, secret, code, replay, elevation, audit"
)]
async fn step_up(
    deps: &Deps,
    signed_in: &SignedIn,
    code: &str,
    confirming: bool,
) -> ApiResult<Value> {
    let session = session_of(signed_in)?;
    let account = signed_in.account.to_string();
    if confirming {
        require_fresh(deps, &session).await?;
    }
    // Every attempt is counted before its code is checked, in one statement, so parallel guesses
    // cannot all slip past the limit (security walkthrough T10). A right code clears the count;
    // the sixth attempt in a row locks step-up for fifteen minutes.
    let locked: bool = sqlx::query_scalar(
        "INSERT INTO p_admin.attempts AS a (account_id, failures) VALUES ($1, 1)
         ON CONFLICT (account_id) DO UPDATE SET
             failures = CASE
                 WHEN a.locked_until > now() THEN a.failures
                 WHEN a.locked_until IS NOT NULL THEN 1
                 ELSE a.failures + 1 END,
             locked_until = CASE
                 WHEN a.locked_until > now() THEN a.locked_until
                 WHEN a.locked_until IS NULL AND a.failures + 1 > 5
                     THEN now() + interval '15 minutes'
                 ELSE NULL END
         RETURNING locked_until IS NOT NULL AND locked_until > now()",
    )
    .bind(&account)
    .fetch_one(&deps.pool)
    .await
    .map_err(api)?;
    if locked {
        return Err(ApiError::too_many(
            "too many wrong codes: step-up is locked for fifteen minutes",
        ));
    }
    let row = sqlx::query(
        "SELECT totp_secret_sealed, totp_confirmed FROM p_admin.staff WHERE account_id = $1",
    )
    .bind(&account)
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(|| ApiError::not_found("not found"))?;
    let sealed: Option<String> = row.try_get("totp_secret_sealed").map_err(api)?;
    let confirmed: bool = row.try_get("totp_confirmed").map_err(api)?;
    if confirming == confirmed {
        return Err(ApiError::conflict(if confirmed {
            "TOTP is already enabled: elevate instead"
        } else {
            "enrol TOTP first"
        }));
    }
    let sealed = sealed.ok_or_else(|| ApiError::conflict("enrol TOTP first"))?;
    let secret = deps
        .sealer
        .open(&sealed, &format!("admin:totp:{account}"))
        .map_err(|e| ApiError::from(OneError::internal(e.to_string())))?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let Some(step) = totp::verify(&secret, code, now) else {
        // Already counted above.
        audit(deps, signed_in, "admin.step_up_failed", "staff", json!({})).await?;
        return Err(ApiError::forbidden("that code is not valid"));
    };
    sqlx::query("DELETE FROM p_admin.attempts WHERE account_id = $1")
        .bind(&account)
        .execute(&deps.pool)
        .await
        .map_err(api)?;
    let fresh = sqlx::query(
        "INSERT INTO p_admin.used_codes (account_id, step) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(&account)
    .bind(step)
    .execute(&deps.pool)
    .await
    .map_err(api)?
    .rows_affected()
        == 1;
    if !fresh {
        return Err(ApiError::forbidden("that code was already used"));
    }
    let mut tx = deps.pool.begin().await.map_err(api)?;
    if confirming {
        sqlx::query("UPDATE p_admin.staff SET totp_confirmed = true WHERE account_id = $1")
            .bind(&account)
            .execute(&mut *tx)
            .await
            .map_err(api)?;
    }
    let until: OffsetDateTime = sqlx::query(
        "INSERT INTO p_admin.elevations (session_id, account_id, expires_at)
         VALUES ($1, $2, now() + make_interval(mins => $3))
         ON CONFLICT (session_id) DO UPDATE SET expires_at = EXCLUDED.expires_at
         RETURNING expires_at",
    )
    .bind(&session)
    .bind(&account)
    .bind(i32::try_from(ELEVATION_MINUTES).unwrap_or(30))
    .fetch_one(&mut *tx)
    .await
    .map_err(api)?
    .try_get("expires_at")
    .map_err(api)?;
    sqlx::query("DELETE FROM p_admin.used_codes WHERE step < $1")
        .bind(step - 10)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    record(&mut tx, signed_in, "admin.stepped_up", "staff", json!({})).await?;
    tx.commit().await.map_err(api)?;
    Ok(json!({ "elevated_until": ts(Some(until)) }))
}

async fn confirm(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<Code>,
) -> ApiResult<Json<Value>> {
    step_up(&deps, &signed_in, &body.code, true).await.map(Json)
}

async fn elevate(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<Code>,
) -> ApiResult<Json<Value>> {
    step_up(&deps, &signed_in, &body.code, false)
        .await
        .map(Json)
}

// ── directory and audit (admin:read) ────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct Search {
    q: Option<String>,
}

fn pattern(q: Option<&str>) -> String {
    let q = q.unwrap_or_default().trim().to_lowercase();
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

async fn accounts(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<Search>,
) -> ApiResult<Json<Vec<Value>>> {
    require(&deps, &signed_in, "admin:read").await?;
    let rows = sqlx::query(
        "SELECT a.id, a.name, a.created_at, a.deleted_at,
                (SELECT email FROM one_emails e WHERE e.account_id = a.id AND e.is_primary LIMIT 1)
                    AS email,
                (SELECT count(*) FROM one_memberships m WHERE m.account_id = a.id) AS workspaces
           FROM one_accounts a
          WHERE lower(a.name) LIKE $1 OR a.id = $2
             OR EXISTS (SELECT 1 FROM one_emails e WHERE e.account_id = a.id AND e.email LIKE $1)
          ORDER BY a.created_at DESC LIMIT 50",
    )
    .bind(pattern(q.q.as_deref()))
    .bind(q.q.clone().unwrap_or_default())
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    audit(
        &deps,
        &signed_in,
        "admin.searched",
        "accounts",
        json!({ "q": q.q }),
    )
    .await?;
    rows.iter()
        .map(|r| {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "name": r.try_get::<String, _>("name")?,
                "email": r.try_get::<Option<String>, _>("email")?,
                "workspaces": r.try_get::<i64, _>("workspaces")?,
                "created_at": ts(Some(r.try_get("created_at")?)),
                "deleted_at": ts(r.try_get("deleted_at")?),
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(api)
}

async fn workspaces(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<Search>,
) -> ApiResult<Json<Vec<Value>>> {
    require(&deps, &signed_in, "admin:read").await?;
    let rows = sqlx::query(
        "SELECT w.id, w.slug, w.name, w.personal, w.created_at, w.deleted_at,
                (SELECT email FROM one_emails e
                  WHERE e.account_id = w.owner_account_id AND e.is_primary LIMIT 1) AS owner_email,
                (SELECT count(*) FROM one_memberships m WHERE m.workspace_id = w.id) AS members
           FROM one_workspaces w
          WHERE lower(w.name) LIKE $1 OR w.slug LIKE $1 OR w.id = $2
          ORDER BY w.created_at DESC LIMIT 50",
    )
    .bind(pattern(q.q.as_deref()))
    .bind(q.q.clone().unwrap_or_default())
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    audit(
        &deps,
        &signed_in,
        "admin.searched",
        "workspaces",
        json!({ "q": q.q }),
    )
    .await?;
    rows.iter()
        .map(|r| {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "slug": r.try_get::<String, _>("slug")?,
                "name": r.try_get::<String, _>("name")?,
                "personal": r.try_get::<bool, _>("personal")?,
                "owner_email": r.try_get::<Option<String>, _>("owner_email")?,
                "members": r.try_get::<i64, _>("members")?,
                "created_at": ts(Some(r.try_get("created_at")?)),
                "deleted_at": ts(r.try_get("deleted_at")?),
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(api)
}

async fn workspace(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require(&deps, &signed_in, "admin:read").await?;
    let w = sqlx::query(
        "SELECT id, slug, name, personal, sso_provider, created_at, deleted_at
           FROM one_workspaces WHERE id = $1",
    )
    .bind(&id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(api)?
    .ok_or_else(|| ApiError::not_found("no such workspace"))?;
    let members = sqlx::query(
        "SELECT m.account_id, m.role, m.created_at, a.name,
                (SELECT email FROM one_emails e WHERE e.account_id = m.account_id AND e.is_primary
                  LIMIT 1) AS email
           FROM one_memberships m JOIN one_accounts a ON a.id = m.account_id
          WHERE m.workspace_id = $1 ORDER BY m.created_at",
    )
    .bind(&id)
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    audit(
        &deps,
        &signed_in,
        "admin.viewed",
        &format!("workspace:{id}"),
        json!({}),
    )
    .await?;
    let members: Vec<Value> = members
        .iter()
        .map(|m| {
            json!({
                "account_id": m.try_get::<String, _>("account_id").unwrap_or_default(),
                "name": m.try_get::<String, _>("name").unwrap_or_default(),
                "email": m.try_get::<Option<String>, _>("email").ok().flatten(),
                "role": m.try_get::<String, _>("role").unwrap_or_default(),
                "since": ts(m.try_get("created_at").ok()),
            })
        })
        .collect();
    Ok(Json(json!({
        "id": w.try_get::<String, _>("id").map_err(api)?,
        "slug": w.try_get::<String, _>("slug").map_err(api)?,
        "name": w.try_get::<String, _>("name").map_err(api)?,
        "personal": w.try_get::<bool, _>("personal").map_err(api)?,
        "sso_provider": w.try_get::<Option<String>, _>("sso_provider").map_err(api)?,
        "created_at": ts(Some(w.try_get("created_at").map_err(api)?)),
        "deleted_at": ts(w.try_get("deleted_at").map_err(api)?),
        "members": members,
    })))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    workspace: Option<String>,
    action: Option<String>,
    before: Option<String>,
}

async fn audit_search(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    require(&deps, &signed_in, "admin:read").await?;
    let before = match q.before.as_deref() {
        Some(b) => Some(
            OffsetDateTime::parse(b, &time::format_description::well_known::Rfc3339)
                .map_err(|_| ApiError::invalid("`before` is an RFC 3339 instant"))?,
        ),
        None => None,
    };
    let rows = sqlx::query(
        "SELECT id, at, workspace_id, actor, action, target, data FROM one_audit
          WHERE ($1::text IS NULL OR workspace_id = $1)
            AND ($2::text IS NULL OR action LIKE $2 || '%')
            AND ($3::timestamptz IS NULL OR at < $3)
          ORDER BY at DESC LIMIT 100",
    )
    .bind(q.workspace.as_deref())
    .bind(q.action.as_deref())
    .bind(before)
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    audit(
        &deps,
        &signed_in,
        "admin.searched",
        "audit",
        json!({ "workspace": q.workspace, "action": q.action }),
    )
    .await?;
    rows.iter()
        .map(|r| {
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "at": ts(Some(r.try_get("at")?)),
                "workspace_id": r.try_get::<Option<String>, _>("workspace_id")?,
                "actor": r.try_get::<Value, _>("actor")?,
                "action": r.try_get::<String, _>("action")?,
                "target": r.try_get::<Option<String>, _>("target")?,
                "data": r.try_get::<Option<Value>, _>("data")?,
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(api)
}

// ── staff management (admin:staff) ──────────────────────────────────────────

async fn staff_list(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Vec<Value>>> {
    require(&deps, &signed_in, "admin:staff").await?;
    let rows = sqlx::query(
        "SELECT s.account_id, s.scopes, s.totp_confirmed, s.created_at,
                (SELECT email FROM one_emails e WHERE e.account_id = s.account_id AND e.is_primary
                  LIMIT 1) AS email
           FROM p_admin.staff s ORDER BY s.created_at",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(api)?;
    audit(&deps, &signed_in, "admin.viewed", "staff", json!({})).await?;
    Ok(Json(
        rows.iter()
            .map(|r| {
                json!({
                    "account_id": r.try_get::<String, _>("account_id").unwrap_or_default(),
                    "email": r.try_get::<Option<String>, _>("email").ok().flatten(),
                    "scopes": r.try_get::<Vec<String>, _>("scopes").unwrap_or_default(),
                    "totp": r.try_get::<bool, _>("totp_confirmed").unwrap_or(false),
                    "since": ts(r.try_get("created_at").ok()),
                })
            })
            .collect(),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Scopes {
    scopes: Vec<String>,
    /// Clears the account's TOTP so it enrols again (a lost authenticator).
    #[serde(default)]
    reset_totp: bool,
}

async fn staff_put(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(account): Path<String>,
    Json(body): Json<Scopes>,
) -> ApiResult<StatusCode> {
    let me = require(&deps, &signed_in, "admin:staff").await?;
    if body.scopes.iter().any(|s| !SCOPES.contains(&s.as_str())) || body.scopes.is_empty() {
        return Err(ApiError::invalid(format!(
            "scopes are one or more of {}",
            SCOPES.join(", ")
        )));
    }
    if account == me.account.to_string() && !body.scopes.iter().any(|s| s == "admin:staff") {
        return Err(ApiError::invalid(
            "you cannot remove your own `admin:staff`",
        ));
    }
    let exists = sqlx::query("SELECT 1 FROM one_accounts WHERE id = $1 AND deleted_at IS NULL")
        .bind(&account)
        .fetch_optional(&deps.pool)
        .await
        .map_err(api)?
        .is_some();
    if !exists {
        return Err(ApiError::not_found("no such account"));
    }
    // The change and its audit row commit together, or neither does.
    let mut tx = deps.pool.begin().await.map_err(api)?;
    sqlx::query(
        "INSERT INTO p_admin.staff (account_id, scopes, created_by) VALUES ($1, $2, $3)
         ON CONFLICT (account_id) DO UPDATE SET scopes = EXCLUDED.scopes,
             totp_secret_sealed = CASE WHEN $4 THEN NULL ELSE p_admin.staff.totp_secret_sealed END,
             totp_confirmed = CASE WHEN $4 THEN false ELSE p_admin.staff.totp_confirmed END",
    )
    .bind(&account)
    .bind(&body.scopes)
    .bind(me.account.to_string())
    .bind(body.reset_totp)
    .execute(&mut *tx)
    .await
    .map_err(api)?;
    if body.reset_totp {
        sqlx::query("DELETE FROM p_admin.elevations WHERE account_id = $1")
            .bind(&account)
            .execute(&mut *tx)
            .await
            .map_err(api)?;
    }
    record(
        &mut tx,
        &signed_in,
        "admin.staff_set",
        &format!("account:{account}"),
        json!({ "scopes": body.scopes, "reset_totp": body.reset_totp }),
    )
    .await?;
    tx.commit().await.map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn staff_delete(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(account): Path<String>,
) -> ApiResult<StatusCode> {
    let me = require(&deps, &signed_in, "admin:staff").await?;
    if account == me.account.to_string() {
        return Err(ApiError::invalid("another staff member removes you"));
    }
    let mut tx = deps.pool.begin().await.map_err(api)?;
    sqlx::query("DELETE FROM p_admin.staff WHERE account_id = $1")
        .bind(&account)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    sqlx::query("DELETE FROM p_admin.elevations WHERE account_id = $1")
        .bind(&account)
        .execute(&mut *tx)
        .await
        .map_err(api)?;
    record(
        &mut tx,
        &signed_in,
        "admin.staff_removed",
        &format!("account:{account}"),
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(api)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The plugin.
#[derive(Default)]
pub struct AdminPlugin {
    deps: OnceLock<Deps>,
}

impl AdminPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AdminPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Staff look people and teams up and read the audit log (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Directory,
            ever_one_plugin_api::CoreAccess::AuditRead,
        ]
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_admin.staff",
            column: "totp_secret_sealed",
            key: &["account_id"],
            aad: "admin:totp:{account_id}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_admin",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let bootstrap: Vec<String> =
            ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_ADMIN_EMAILS")
                .unwrap_or_default()
                .split(',')
                .map(|e| e.trim().to_lowercase())
                .filter(|e| e.contains('@'))
                .collect();
        let issuer = r
            .get::<PublicUrl>()
            .and_then(|u| {
                u.0.split("://")
                    .nth(1)
                    .map(|h| h.split('/').next().unwrap_or(h).to_owned())
            })
            .map_or_else(|| "Ever One".to_owned(), |h| format!("Ever One ({h})"));
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            issuer,
            bootstrap: Arc::new(bootstrap),
        };
        if let Some(slot) = r.get::<ever_one_staff_api::Staff>() {
            slot.install(Arc::new(Directory(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/admin")?])
    }
}

impl HttpSurface for AdminPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/me", get(me))
            .route("/totp/enroll", post(enroll))
            .route("/totp/confirm", post(confirm))
            .route("/elevate", post(elevate))
            .route("/accounts", get(accounts))
            .route("/workspaces", get(workspaces))
            .route("/workspaces/{id}", get(workspace))
            .route("/audit", get(audit_search))
            .route("/staff", get(staff_list))
            .route("/staff/{account}", put(staff_put).delete(staff_delete))
            .with_state(deps)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_patterns_escape_wildcards() {
        assert_eq!(super::pattern(Some("Ac_me%")), "%ac\\_me\\%%");
        assert_eq!(super::pattern(None), "%%");
        assert_eq!(super::urlencode("Ever One:a@b"), "Ever%20One%3Aa%40b");
    }
}
