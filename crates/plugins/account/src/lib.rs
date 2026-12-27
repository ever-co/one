//! `account` — the signed-in person's own settings: `/v1/account/*`.
//!
//! - profile (name, avatar)
//! - sessions: list, revoke one, revoke all others
//! - linked identities: list, unlink (an email link always still works)
//! - API keys: issue (shown once; scoped to the active team and optionally to permissions), list,
//!   revoke
//! - delete the account (refused while it solely owns a team — transfer or delete those first)

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::{Path, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use ever_one_auth::{accounts, api_keys, cookies, identities, sessions};
use ever_one_core::{OneError, PendingEvent, Principal, SessionId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface, PublicUrl, SignedIn};
use ever_one_plugin_api::{
    Capability, JobHandler, JobOutcome, Migration, MigrationSet, Plugin, PluginContext, PluginId,
    PluginManifest, PluginResult, Registrar, Registration, Schedule, SealedColumn,
};
use ever_one_tenancy::{Access, TenancyAuthorizer, workspaces};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("account"),
    name: "Account",
    version: "0.1.0",
    description: "Profile, sessions, linked sign-ins, API keys, account deletion.",
    capabilities: &[Capability::PluginRoute, Capability::Page],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &["public/avatars/"],
};

mod factors;

/// `p_account`: second factors (spec 044 decision 26a).
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_122_200_000,
        name: "second_factors",
        sql: include_str!("../migrations/20261122200000_second_factors.sql"),
    },
    Migration {
        version: 20_261_123_100_000,
        name: "passkeys",
        sql: include_str!("../migrations/20261123100000_passkeys.sql"),
    },
];

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    storage: ever_one_storage_api::Storages,
    /// Seals TOTP secrets.
    sealer: Arc<ever_one_crypto::Sealer>,
    /// The name authenticator apps show (`Ever One (host)`).
    issuer: String,
    /// The installation as a `WebAuthn` relying party; `None` when its public URL names no host.
    rp: Option<ever_one_crypto::webauthn::RelyingParty>,
}

/// The plugin.
#[derive(Default)]
pub struct AccountPlugin {
    deps: OnceLock<Deps>,
}

impl AccountPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AccountPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// A person managing their own profile, sessions, identities and API keys (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::AccountSelf,
            ever_one_plugin_api::CoreAccess::ApiKeys,
            ever_one_plugin_api::CoreAccess::Directory,
        ]
    }

    /// The second factors' tables (spec 044 decision 26a).
    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_account",
            migrations: MIGRATIONS,
        })
    }

    /// TOTP secrets, sealed.
    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[factors::SECRET_COLUMN]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let public_url = r.get::<PublicUrl>();
        let rp = public_url
            .as_ref()
            .and_then(|u| ever_one_crypto::webauthn::RelyingParty::from_public_url(&u.0));
        let issuer = public_url
            .and_then(|u| {
                u.0.split("://")
                    .nth(1)
                    .map(|h| h.split('/').next().unwrap_or(h).to_owned())
            })
            .map_or_else(|| "Ever One".to_owned(), |h| format!("Ever One ({h})"));
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            storage: r
                .get::<ever_one_storage_api::Storages>()
                .unwrap_or_default(),
            sealer: r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
            issuer,
            rp,
        });
        Ok(())
    }

    /// Marks the accounts that confirmed a second factor before `has_second_factor` existed.
    async fn started(&self, _cx: &PluginContext) -> PluginResult<()> {
        if let Some(deps) = self.deps.get() {
            factors::backfill_flag(&deps.pool).await.map_err(|e| {
                ever_one_plugin_api::PluginError::init(
                    MANIFEST.id,
                    format_args!("second-factor flag: {e}"),
                )
            })?;
        }
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![registrar.page("/settings/account")?])
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(ExpiryWarn(d.pool.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![Schedule {
            kind: EXPIRY_WARN_JOB,
            every: std::time::Duration::from_hours(24),
            payload: serde_json::json!({}),
        }]
    }
}

/// The job that warns of keys about to expire (spec 044 / H23 decision 14, plan's
/// `tokens.expiry_warn`).
pub const EXPIRY_WARN_JOB: &str = "tokens.expiry_warn";

/// Warns of every live key that expires within 14 days, once per window: 14 days, 7 days and 1
/// day before. Each warning is an event `token.expiring` on the owner's own topic
/// (`user:<account>`, which the notifications plugin reads), and `expiry_warned_at` records it,
/// so a key enters each window once.
struct ExpiryWarn(PgPool);

#[async_trait]
impl JobHandler for ExpiryWarn {
    fn kind(&self) -> &'static str {
        EXPIRY_WARN_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> JobOutcome {
        match warn_expiring(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

/// One pass of [`ExpiryWarn`]; answers how many keys were warned of.
async fn warn_expiring(pool: &PgPool) -> Result<usize, DbError> {
    use sqlx::Row as _;
    let mut tx = pool.begin().await.map_err(DbError::sql)?;
    // The window a key is in: the smallest of 1, 7 and 14 days that still holds its expiry. It is
    // warned of when its last warning came before that window opened.
    let rows = sqlx::query(
        "WITH due AS (
             SELECT id, expires_at,
                    CASE WHEN expires_at <= now() + interval '1 day' THEN interval '1 day'
                         WHEN expires_at <= now() + interval '7 days' THEN interval '7 days'
                         ELSE interval '14 days' END AS window_len
               FROM one_api_keys
              WHERE revoked_at IS NULL AND expires_at > now()
                AND expires_at <= now() + interval '14 days')
         UPDATE one_api_keys k SET expiry_warned_at = now()
           FROM due
          WHERE k.id = due.id
            AND (k.expiry_warned_at IS NULL OR k.expiry_warned_at < due.expires_at - due.window_len)
         RETURNING k.id, k.account_id, k.workspace_id, k.name, k.prefix, k.kind, k.expires_at,
                   ceil(extract(epoch FROM k.expires_at - now()) / 86400)::int AS days_left",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(DbError::sql)?;
    for row in &rows {
        let account: String = row.try_get("account_id").map_err(DbError::sql)?;
        let expires_at: OffsetDateTime = row.try_get("expires_at").map_err(DbError::sql)?;
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("user:{account}"),
                "token.expiring",
                serde_json::json!({
                    "key_id": row.try_get::<String, _>("id").map_err(DbError::sql)?,
                    "name": row.try_get::<String, _>("name").map_err(DbError::sql)?,
                    "prefix": row.try_get::<String, _>("prefix").map_err(DbError::sql)?,
                    "kind": row.try_get::<String, _>("kind").map_err(DbError::sql)?,
                    "workspace_id": row.try_get::<String, _>("workspace_id").map_err(DbError::sql)?,
                    "expires_at": expires_at
                        .format(&time::format_description::well_known::Rfc3339)
                        .unwrap_or_default(),
                    "days_left": row.try_get::<i32, _>("days_left").map_err(DbError::sql)?,
                }),
            ),
        )
        .await?;
    }
    tx.commit().await.map_err(DbError::sql)?;
    Ok(rows.len())
}

impl HttpSurface for AccountPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route(
                "/",
                get(profile).patch(update_profile).delete(delete_account),
            )
            .route(
                "/avatar",
                put(upload_avatar).layer(DefaultBodyLimit::max(AVATAR_MAX_BYTES)),
            )
            .route("/sessions", get(list_sessions))
            .route("/sessions/others", delete(revoke_others))
            .route("/sessions/{id}", delete(revoke_session))
            .route("/identities", get(list_identities))
            .route("/identities/{id}", delete(unlink_identity))
            .route("/api-keys", get(list_keys).post(issue_key))
            .route("/api-keys/{id}", delete(revoke_key).post(key_op))
            .route("/api-keys/scopes", get(key_scopes))
            .route("/factors", get(factors::list))
            .route("/factors/totp", post(factors::enrol_totp))
            .route("/factors/passkey", post(factors::enrol_passkey))
            .route("/factors/{id}", delete(factors::remove))
            .route("/factors/{id}/confirm", post(factors::confirm))
            .route("/recovery-codes", post(factors::renew_recovery_codes))
            .route("/step-up", post(factors::step_up))
            .route("/step-up/passkey", post(factors::passkey_challenge))
            .with_state(deps)
    }
}

fn db(e: DbError) -> ApiError {
    ApiError::from(OneError::from(e))
}

fn pg(e: sqlx::Error) -> ApiError {
    db(DbError::sql(e))
}

/// The longest a key issued under a team's own SSO lives (spec 011 D9).
const SSO_KEY_LIFETIME: Duration = Duration::days(30);

/// Account settings are a browser concern: an API key cannot rewrite its own owner, and a team's
/// single sign-on session reaches that team only (spec 011 I4).
fn browser_only(signed_in: &SignedIn) -> ApiResult<SessionId> {
    match signed_in.principal {
        Principal::Account { session, .. } => Ok(session),
        Principal::WorkspaceSession { .. } => Err(ApiError::forbidden(
            "account settings need your full account: sign in with your usual method",
        )),
        _ => Err(ApiError::forbidden(
            "account settings need a browser session, not an API key",
        )),
    }
}

// ── profile ─────────────────────────────────────────────────────────────────

async fn profile(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<accounts::Account>> {
    // An API key still reads who it is; a team's SSO session reaches that team only (I4).
    if matches!(signed_in.principal, Principal::WorkspaceSession { .. }) {
        browser_only(&signed_in)?;
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    accounts::get(&mut conn, signed_in.account)
        .await
        .map_err(db)?
        .map(Json)
        .ok_or_else(ApiError::unauthenticated)
}

#[derive(Deserialize)]
struct ProfilePatch {
    name: Option<String>,
    /// `null` clears the avatar; absent leaves it.
    #[serde(default, deserialize_with = "serde_with_option::deserialize")]
    #[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
    avatar_url: Option<Option<String>>,
}

/// `Option<Option<T>>` that tells "absent" from "null".
mod serde_with_option {
    use serde::{Deserialize, Deserializer};

    #[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
    pub(crate) fn deserialize<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(d).map(Some)
    }
}

/// Whether `url` may be an avatar: an `https` URL, or plain `http` to this machine (a development
/// installation). The URL is judged by what a URL parser reads in it, as a browser loading it
/// does: a user name or password is refused, and plain `http` needs a host the installation's own
/// loopback rule takes ([`PublicUrl::is_loopback`]), so `http://localhost.evil.example.com` and
/// `http://localhost:80@evil.example.com` (whose host is `evil.example.com`) are refused.
fn valid_avatar(url: &str) -> bool {
    if url.len() > 2048 {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.host().is_none() {
        return false;
    }
    match parsed.scheme() {
        "https" => true,
        "http" => PublicUrl(url.to_owned()).is_loopback(),
        _ => false,
    }
}

async fn update_profile(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<ProfilePatch>,
) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    let name = body.name.as_deref().map(str::trim);
    if let Some(name) = name
        && name.chars().count() > 80
    {
        return Err(ApiError::invalid("a name is at most 80 characters"));
    }
    let avatar = body
        .avatar_url
        .as_ref()
        .map(|a| a.as_deref().map(str::trim).filter(|s| !s.is_empty()));
    if let Some(Some(url)) = avatar
        && !valid_avatar(url)
    {
        return Err(ApiError::invalid("an avatar is an https:// image URL"));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    accounts::update_profile(&mut tx, signed_in.account, name, avatar)
        .await
        .map_err(db)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("user:{}", signed_in.account),
            "account.updated",
            serde_json::json!({}),
        ),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_account(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Response> {
    browser_only(&signed_in)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let owned = workspaces::solely_owned(&mut tx, signed_in.account)
        .await
        .map_err(db)?;
    if !owned.is_empty() {
        return Err(ApiError::conflict(format!(
            "you own {} — transfer or delete {} first",
            owned.join(", "),
            if owned.len() == 1 { "it" } else { "them" }
        )));
    }
    if let Some(personal) = workspaces::personal_of(&mut tx, signed_in.account)
        .await
        .map_err(db)?
    {
        workspaces::delete(&mut tx, personal).await.map_err(db)?;
    }
    factors::erase(&mut tx, signed_in.account).await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "account.deleted")
            .target(format!("account:{}", signed_in.account)),
    )
    .await
    .map_err(db)?;
    accounts::delete(&mut tx, signed_in.account)
        .await
        .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    let mut response = StatusCode::NO_CONTENT.into_response();
    for value in cookies::clear() {
        if let Ok(v) = HeaderValue::from_str(&value) {
            response.headers_mut().append(SET_COOKIE, v);
        }
    }
    Ok(response)
}

/// The largest avatar accepted.
const AVATAR_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Serialize)]
struct AvatarView {
    avatar_url: String,
}

/// Uploads an avatar (the raw image as the body). The type is sniffed from the bytes — never
/// trusted from the client — and only PNG, JPEG, GIF and WebP are accepted (no SVG: it can carry
/// script). The previous uploaded avatar is deleted.
async fn upload_avatar(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    body: Bytes,
) -> ApiResult<Json<AvatarView>> {
    browser_only(&signed_in)?;
    let store = deps
        .storage
        .pick(crate::MANIFEST.storage, None)
        .ok_or_else(|| ApiError::not_configured("no file storage is configured"))?;
    let (content_type, ext) = ever_one_storage_api::sniff_image(&body)
        .ok_or_else(|| ApiError::invalid("upload a PNG, JPEG, GIF or WebP image"))?;
    let key = format!(
        "public/avatars/{}-{}.{ext}",
        signed_in.account.to_string().to_lowercase(),
        ulid::Ulid::new().to_string().to_lowercase()
    );
    let stored = store.put(&key, body.to_vec(), content_type).await?;
    let url = stored
        .public_url
        .ok_or_else(|| ApiError::not_configured("the file store cannot serve public files"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let previous = accounts::get(&mut tx, signed_in.account)
        .await
        .map_err(db)?
        .and_then(|a| a.avatar_url);
    accounts::update_profile(&mut tx, signed_in.account, None, Some(Some(&url)))
        .await
        .map_err(db)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("user:{}", signed_in.account),
            "account.updated",
            serde_json::json!({}),
        ),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    // Only an avatar this account uploaded is removed: the profile URL is the person's own input,
    // and may name anyone's file.
    let own = format!(
        "public/avatars/{}-",
        signed_in.account.to_string().to_lowercase()
    );
    if let Some(old) = previous
        .as_deref()
        .and_then(|u| u.split("/v1/storage-fs/").nth(1))
        .filter(|k| k.starts_with(&own) && *k != key)
    {
        let _ = store.delete(old).await;
    }
    Ok(Json(AvatarView { avatar_url: url }))
}

// ── sessions ────────────────────────────────────────────────────────────────

async fn list_sessions(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<Vec<sessions::Listed>>> {
    let current = browser_only(&signed_in)?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    Ok(Json(
        sessions::list(&mut conn, signed_in.account, current)
            .await
            .map_err(db)?,
    ))
}

async fn revoke_session(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    let id = SessionId::from_str(&id).map_err(|_| ApiError::not_found("session"))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !sessions::revoke(&mut tx, signed_in.account, id)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("session"));
    }
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("user:{}", signed_in.account),
            "session.revoked",
            serde_json::json!({ "session_id": id.to_string() }),
        ),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
struct Revoked {
    revoked: u64,
}

async fn revoke_others(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Revoked>> {
    let current = browser_only(&signed_in)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let result = sqlx::query(
        "UPDATE one_sessions SET revoked_at = now()
         WHERE account_id = $1 AND id <> $2 AND revoked_at IS NULL",
    )
    .bind(signed_in.account.to_string())
    .bind(current.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("user:{}", signed_in.account),
            "session.revoked",
            serde_json::json!({ "session_id": "*" }),
        ),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(Revoked {
        revoked: result.rows_affected(),
    }))
}

// ── identities ──────────────────────────────────────────────────────────────

async fn list_identities(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<Vec<identities::Listed>>> {
    if matches!(signed_in.principal, Principal::WorkspaceSession { .. }) {
        browser_only(&signed_in)?;
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    Ok(Json(
        identities::list(&mut conn, signed_in.account)
            .await
            .map_err(db)?,
    ))
}

async fn unlink_identity(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !identities::unlink(&mut tx, signed_in.account, &id)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("identity"));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "account.identity_unlinked")
            .target(format!("identity:{id}")),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── API keys ────────────────────────────────────────────────────────────────

async fn list_keys(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<Vec<api_keys::Listed>>> {
    browser_only(&signed_in)?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    Ok(Json(
        api_keys::list(&mut conn, signed_in.account)
            .await
            .map_err(db)?,
    ))
}

#[derive(Deserialize)]
struct IssueKey {
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
    expires_in_days: Option<i64>,
    /// The scopes the key may act in (spec 044 / H23 decision 15): `{"project": id}`,
    /// `{"environment": id, "project": id}`, `{"resource": id, "environment": id, "project": id}`
    /// or `{"target": id}`.
    #[serde(default)]
    restrict: Option<Vec<serde_json::Value>>,
    /// The networks it may be used from (decision 14), `a.b.c.d/n` or IPv6.
    #[serde(default)]
    allowed_cidrs: Vec<String>,
    /// Requests a minute, 1 to 100,000.
    rate_limit_per_minute: Option<i32>,
}

/// A key's limits from the request, checked (spec 044 / H23 decisions 14 and 15).
fn limits_of(body: &IssueKey) -> Result<api_keys::Limits, ApiError> {
    api_keys::Limits::checked(
        body.restrict.clone(),
        body.allowed_cidrs.clone(),
        body.rate_limit_per_minute,
    )
    .map_err(ApiError::invalid)
}

async fn issue_key(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<IssueKey>,
) -> ApiResult<(StatusCode, Json<api_keys::Issued>)> {
    browser_only(&signed_in)?;
    let access = Access::require(
        &deps.pool,
        &deps.tenancy,
        &signed_in.principal,
        "keys:create",
    )
    .await?;
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::invalid("a key name is 1–64 characters"));
    }
    let limits = limits_of(&body)?;
    // A key can never hold more than its creator: every scope must be one the creator holds.
    let held = deps
        .tenancy
        .permissions_of(access.workspace, access.account)
        .await?
        .unwrap_or_default();
    if let Some(bad) = body.scopes.iter().find(|s| !held.contains(s.as_str())) {
        return Err(ApiError::invalid(format!(
            "you cannot grant `{bad}`: your role does not include it"
        )));
    }
    let expires_at = match body.expires_in_days {
        None => None,
        Some(days) if (1..=3650).contains(&days) => {
            Some(OffsetDateTime::now_utc() + Duration::days(days))
        }
        Some(_) => return Err(ApiError::invalid("expiry is 1–3650 days")),
    };
    // The sign-in method the team requires, which this session satisfies (spec 011 D9).
    let method = deps
        .tenancy
        .satisfied_method(&signed_in.principal, access.workspace)
        .await?;
    // A key issued under a team's own SSO lives at most 30 days: until SCIM, that is what bounds
    // access after the person is turned off at the identity provider (spec 011 D9).
    let expires_at = if method.as_deref().is_some_and(|m| m.starts_with("sso:")) {
        let cap = OffsetDateTime::now_utc() + SSO_KEY_LIFETIME;
        Some(expires_at.map_or(cap, |e| e.min(cap)))
    } else {
        expires_at
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let issued = api_keys::issue(
        &mut tx,
        access.account,
        access.workspace,
        name,
        &body.scopes,
        expires_at,
        method.as_deref(),
    )
    .await
    .map_err(db)?;
    if limits != api_keys::Limits::default() {
        api_keys::set_limits(&mut tx, &issued.id, &limits)
            .await
            .map_err(db)?;
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "api_key.created")
            .in_workspace(access.workspace)
            .target(format!("api_key:{}", issued.id))
            .data(serde_json::json!({
                "name": name,
                "scopes": body.scopes,
                "restrict": limits.restrict,
                "allowed_cidrs": limits.allowed_cidrs,
                "rate_limit_per_minute": limits.rate_limit_per_minute,
            })),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok((StatusCode::CREATED, Json(issued)))
}

async fn revoke_key(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    browser_only(&signed_in)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !api_keys::revoke(&mut tx, signed_in.account, &id)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("API key"));
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "api_key.revoked")
            .target(format!("api_key:{id}")),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Roll {
    /// How long the old secret keeps working, 0 to 1,440 minutes (60 by default).
    overlap_minutes: Option<i64>,
}

/// `POST /api-keys/{id}:pause`, `:resume` and `:roll` (spec 044 / H23 decision 15): a paused key
/// answers 401 `key_paused`; a roll answers the new secret once, and the old one keeps working
/// until the overlap ends.
async fn key_op(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
    body: Option<Json<Roll>>,
) -> ApiResult<axum::response::Response> {
    browser_only(&signed_in)?;
    let Some((id, op)) = id.rsplit_once(':') else {
        return Err(ApiError::not_found("no such operation on an API key"));
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (action, answer) = match op {
        "pause" | "resume" => {
            if !api_keys::set_paused(&mut tx, signed_in.account, id, op == "pause")
                .await
                .map_err(db)?
            {
                return Err(ApiError::not_found("API key"));
            }
            let action = if op == "pause" {
                "api_key.paused"
            } else {
                "api_key.resumed"
            };
            (action, StatusCode::NO_CONTENT.into_response())
        }
        "roll" => {
            let minutes = body.and_then(|Json(b)| b.overlap_minutes).unwrap_or(60);
            if !(0..=1440).contains(&minutes) {
                return Err(ApiError::invalid("the overlap is 0 to 1,440 minutes"));
            }
            let Some(issued) =
                api_keys::roll(&mut tx, signed_in.account, id, Duration::minutes(minutes))
                    .await
                    .map_err(db)?
            else {
                return Err(ApiError::not_found("API key"));
            };
            (
                "api_key.rolled",
                Json(serde_json::json!({
                    "id": issued.id,
                    "key": issued.key,
                    "prefix": issued.prefix,
                    "overlap_minutes": minutes,
                }))
                .into_response(),
            )
        }
        _ => return Err(ApiError::not_found("no such operation on an API key")),
    };
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, action).target(format!("api_key:{id}")),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(answer)
}

#[derive(Serialize)]
struct Scopes {
    /// What a new key in the active team may be scoped to (what the creator holds).
    grantable: Vec<String>,
}

async fn key_scopes(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Scopes>> {
    let access = Access::require(
        &deps.pool,
        &deps.tenancy,
        &signed_in.principal,
        "keys:create",
    )
    .await?;
    Ok(Json(Scopes {
        grantable: deps
            .tenancy
            .permissions_of(access.workspace, access.account)
            .await?
            .unwrap_or_default()
            .into_iter()
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::valid_avatar;

    #[test]
    fn avatars_must_be_https() {
        assert!(valid_avatar("https://avatars.githubusercontent.com/u/1"));
        assert!(!valid_avatar("javascript:alert(1)"));
        assert!(!valid_avatar("http://evil.example/x.png"));
    }

    #[test]
    fn a_plain_http_avatar_must_be_on_a_host_that_parses_as_loopback() {
        for elsewhere in [
            "http://localhost.evil.example.com/a.png",
            "http://localhost.evil.example.com:8970/a.png",
            "http://localhosted.example.com/a.png",
            "http://127.0.0.1.evil.example.com/a.png",
        ] {
            assert!(!valid_avatar(elsewhere), "{elsewhere}");
        }
        for local in [
            "http://localhost:8970/a.png",
            "http://LOCALHOST:8970/a.png",
            "http://127.0.0.1:8970/a.png",
            "http://[::1]:8970/a.png",
            "http://one.localhost:8970/a.png",
        ] {
            assert!(valid_avatar(local), "{local}");
        }
    }

    #[test]
    fn an_avatar_url_with_a_user_name_is_refused() {
        // The host is what follows the `@`.
        for url in [
            "http://localhost@evil.example.com/a.png",
            "http://localhost:80@evil.example.com/a.png",
            "http://admin@localhost:8970/a.png",
            "https://user:secret@avatars.example.com/a.png",
        ] {
            assert!(!valid_avatar(url), "{url}");
        }
    }
}
