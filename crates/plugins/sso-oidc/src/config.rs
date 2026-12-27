//! A team's identity provider (spec 011 §1.7): the config (issuer and client fixed once created,
//! D2; the secret sealed and write-only, D12), its enforcement (D8), the linked identities, and
//! the two person-facing reads (`/required` for the app's gate, `/mine` for account settings).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_oauth::oidc::{self, Metadata, OidcError};
use ever_one_tenancy::{Access, workspaces};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::{Deps, audit, db, domains, mail, pg, publish, revoke, team_of, text};

/// A new config id (a ULID).
pub(crate) fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// The sign-in method a config stands for.
pub(crate) fn method(config: &str) -> String {
    format!("sso:{config}")
}

/// The config a method names, when it is a team's own (`sso:<id>`).
pub(crate) fn config_of_method(method: &str) -> Option<&str> {
    method.strip_prefix("sso:").filter(|id| !id.is_empty())
}

/// The associated data the client secret is sealed under: its row (D12).
pub(crate) fn secret_aad(workspace: &str, id: &str) -> String {
    format!("sso-oidc:{workspace}:{id}")
}

/// One config row.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub(crate) id: String,
    pub(crate) workspace: WorkspaceId,
    pub(crate) label: String,
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) secret_sealed: Option<String>,
    pub(crate) token_auth: String,
    pub(crate) meta: Option<Metadata>,
    pub(crate) status: String,
    pub(crate) email_trust: String,
    pub(crate) jit_role: Option<String>,
    pub(crate) session_hours: i32,
    /// The ID token claim that names the member's groups (spec 044 / H23 decision 8); `None`:
    /// sign-ins leave group places alone.
    pub(crate) groups_claim: Option<String>,
    pub(crate) metadata_checked_at: Option<OffsetDateTime>,
    pub(crate) created_at: OffsetDateTime,
}

const COLUMNS: &str = "id, workspace_id, label, issuer, client_id, client_secret_sealed, token_auth, \
    authorization_endpoint, token_endpoint, userinfo_endpoint, signing_algs, iss_param_supported, \
    status, email_trust, jit_role, session_hours, groups_claim, metadata_checked_at, created_at";

fn row(r: &sqlx::postgres::PgRow) -> Result<Config, sqlx::Error> {
    let workspace: String = r.try_get("workspace_id")?;
    let issuer: String = r.try_get("issuer")?;
    let meta = match (text(r, "authorization_endpoint"), text(r, "token_endpoint")) {
        (Some(authorization_endpoint), Some(token_endpoint)) => Some(Metadata {
            issuer: issuer.clone(),
            authorization_endpoint,
            token_endpoint,
            userinfo_endpoint: text(r, "userinfo_endpoint"),
            signing_algs: r.try_get("signing_algs")?,
            iss_param_supported: r.try_get("iss_param_supported")?,
        }),
        _ => None,
    };
    Ok(Config {
        id: r.try_get("id")?,
        workspace: workspace
            .parse()
            .map_err(|_| sqlx::Error::Decode("bad workspace id".into()))?,
        label: r.try_get("label")?,
        issuer,
        client_id: r.try_get("client_id")?,
        secret_sealed: r.try_get("client_secret_sealed")?,
        token_auth: r.try_get("token_auth")?,
        meta,
        status: r.try_get("status")?,
        email_trust: r.try_get("email_trust")?,
        jit_role: r.try_get("jit_role")?,
        session_hours: r.try_get("session_hours")?,
        groups_claim: r.try_get("groups_claim")?,
        metadata_checked_at: r.try_get("metadata_checked_at")?,
        created_at: r.try_get("created_at")?,
    })
}

/// A team's config, if it has one.
pub(crate) async fn of_team(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
) -> ApiResult<Option<Config>> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sso_oidc.configs WHERE workspace_id = $1"
    )))
    .bind(workspace.to_string())
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(row)
    .transpose()
    .map_err(pg)
}

/// A config by id.
pub(crate) async fn by_id(conn: &mut sqlx::PgConnection, id: &str) -> ApiResult<Option<Config>> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sso_oidc.configs WHERE id = $1"
    )))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(row)
    .transpose()
    .map_err(pg)
}

/// The config as the API shows it: never the secret (`has_secret` only).
#[derive(Debug, Serialize)]
pub(crate) struct ConfigView {
    id: String,
    label: String,
    issuer: String,
    client_id: String,
    has_secret: bool,
    token_auth: String,
    status: String,
    jit_role: Option<String>,
    session_hours: i32,
    email_trust: String,
    groups_claim: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    metadata_checked_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl From<&Config> for ConfigView {
    fn from(c: &Config) -> Self {
        Self {
            id: c.id.clone(),
            label: c.label.clone(),
            issuer: c.issuer.clone(),
            client_id: c.client_id.clone(),
            has_secret: c.secret_sealed.is_some(),
            token_auth: c.token_auth.clone(),
            status: c.status.clone(),
            jit_role: c.jit_role.clone(),
            session_hours: c.session_hours,
            email_trust: c.email_trust.clone(),
            groups_claim: c.groups_claim.clone(),
            metadata_checked_at: c.metadata_checked_at,
            created_at: c.created_at,
        }
    }
}

/// `sso-oidc:manage` in the named team (under its own sign-in rule).
async fn manage(deps: &Deps, principal: &Principal, team: &str) -> ApiResult<Access> {
    let workspace = team_of(deps, principal, team).await?;
    Ok(Access::require_in(&deps.tenancy, principal, workspace, "sso-oidc:manage").await?)
}

/// Configuring takes a secret: a person in a browser, never a key (§1.7).
fn browser(principal: &Principal) -> ApiResult<()> {
    if principal.is_browser() {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "single sign-on is set up in the browser, not with an API key",
        ))
    }
}

fn coarse(e: &OidcError) -> ApiError {
    ApiError::invalid(e.to_string())
}

/// A discovery made on behalf of a team is rate-limited per team (D14).
async fn discover_limited(
    deps: &Deps,
    workspace: WorkspaceId,
    issuer: &str,
) -> ApiResult<Result<Metadata, OidcError>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    if !ever_one_auth::rate::hit(
        &mut conn,
        &format!("sso:discover:ws:{workspace}"),
        3600,
        20,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?
    {
        return Err(ApiError::too_many(
            "too many identity provider checks; try again later",
        ));
    }
    drop(conn);
    Ok(oidc::discover(&deps.http, issuer, deps.loopback, deps.allow_private()).await)
}

// ── GET / POST / PATCH / DELETE /teams/{team} ────────────────────────────────

#[derive(Serialize)]
pub(crate) struct Overview {
    config: Option<ConfigView>,
    redirect_uri: Option<String>,
    domains: Vec<domains::DomainView>,
    enforced: bool,
    required: Option<String>,
    linked: i64,
    members: i64,
    /// This session signed in with the team's provider, or holds an unexpired proof of it: the
    /// requirement can be turned on from here.
    session_satisfies: bool,
}

pub(crate) async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Overview>> {
    let a = manage(&deps, &p, &team).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let config = of_team(&mut conn, a.workspace).await?;
    let required = workspaces::sso_required(&mut conn, a.workspace)
        .await
        .map_err(db)?;
    let linked: i64 = match &config {
        Some(c) => sqlx::query_scalar(
            "SELECT count(*) FROM p_sso_oidc.identities WHERE config_id = $1 AND removed_at IS NULL",
        )
        .bind(&c.id)
        .fetch_one(&mut *conn)
        .await
        .map_err(pg)?,
        None => 0,
    };
    let members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM one_memberships WHERE workspace_id = $1")
            .bind(a.workspace.to_string())
            .fetch_one(&mut *conn)
            .await
            .map_err(pg)?;
    let session_satisfies = match (&config, p.session()) {
        (Some(c), Some(session)) => {
            ever_one_auth::sessions::satisfies(&mut conn, session, &method(&c.id))
                .await
                .map_err(db)?
        }
        _ => false,
    };
    drop(conn);
    let enforced = match (&config, &required) {
        (Some(c), Some(r)) => *r == method(&c.id),
        _ => false,
    };
    Ok(Json(Overview {
        redirect_uri: config.as_ref().map(|c| deps.redirect_uri(&c.id)),
        config: config.as_ref().map(ConfigView::from),
        domains: domains::of_team(&deps, a.workspace).await?,
        enforced,
        required,
        linked,
        members,
        session_satisfies,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Create {
    label: String,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    token_auth: Option<String>,
}

fn valid_token_auth(v: &str) -> bool {
    matches!(v, "client_secret_basic" | "client_secret_post" | "none")
}

#[derive(Serialize)]
pub(crate) struct Created {
    id: String,
    redirect_uri: String,
}

#[allow(
    clippy::too_many_lines,
    reason = "one creation: the gates, the checks, discovery, the sealed secret and the record"
)]
pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Create>,
) -> ApiResult<(StatusCode, Json<Created>)> {
    browser(&p)?;
    let a = manage(&deps, &p, &team).await?;
    deps.gates
        .check(a.workspace, ever_one_billing_api::GatedWork::Sso)
        .await?;
    {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let w = workspaces::get_for(&mut conn, a.workspace, a.account)
            .await
            .map_err(db)?
            .ok_or_else(|| ApiError::not_found("workspace"))?;
        if w.personal {
            return Err(ApiError::invalid(
                "single sign-on is for teams, not personal workspaces",
            ));
        }
        if of_team(&mut conn, a.workspace).await?.is_some() {
            return Err(ApiError::conflict(
                "this team already has an identity provider: delete it to connect another",
            ));
        }
    }
    let label = body.label.trim();
    if label.is_empty() || label.chars().count() > 64 {
        return Err(ApiError::invalid("a label is 1–64 characters"));
    }
    let issuer = body.issuer.trim();
    ever_one_outbound::public::check_url(issuer, deps.loopback, deps.allow_private())
        .map_err(|e| ApiError::invalid(format!("the issuer URL is not usable: {e}")))?;
    let client_id = body.client_id.trim();
    if client_id.is_empty() || client_id.len() > 255 {
        return Err(ApiError::invalid("a client id is 1–255 characters"));
    }
    let secret = body
        .client_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let token_auth = body.token_auth.as_deref().unwrap_or(if secret.is_some() {
        "client_secret_basic"
    } else {
        "none"
    });
    if !valid_token_auth(token_auth) {
        return Err(ApiError::invalid("unknown client authentication"));
    }
    if token_auth != "none" && secret.is_none() {
        return Err(ApiError::invalid(
            "a client secret is needed for that client authentication",
        ));
    }
    let meta = discover_limited(&deps, a.workspace, issuer)
        .await?
        .map_err(|e| coarse(&e))?;
    let id = new_id();
    let sealed = match secret {
        Some(s) => Some(
            deps.sealer
                .seal_str(s, &secret_aad(&a.workspace.to_string(), &id))
                .map_err(OneError::internal)?,
        ),
        None => None,
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let inserted = sqlx::query(
        "INSERT INTO p_sso_oidc.configs
             (id, workspace_id, label, issuer, client_id, client_secret_sealed, token_auth,
              authorization_endpoint, token_endpoint, userinfo_endpoint, signing_algs,
              iss_param_supported, metadata_checked_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now(), $13)
         ON CONFLICT (workspace_id) DO NOTHING",
    )
    .bind(&id)
    .bind(a.workspace.to_string())
    .bind(label)
    .bind(issuer)
    .bind(client_id)
    .bind(&sealed)
    .bind(token_auth)
    .bind(&meta.authorization_endpoint)
    .bind(&meta.token_endpoint)
    .bind(&meta.userinfo_endpoint)
    .bind(&meta.signing_algs)
    .bind(meta.iss_param_supported)
    .bind(a.account.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if inserted == 0 {
        return Err(ApiError::conflict(
            "this team already has an identity provider: delete it to connect another",
        ));
    }
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.config_created",
        Some(format!("sso-config:{id}")),
        json!({ "config": id, "issuer": issuer, "client_id": client_id, "token_auth": token_auth }),
    )
    .await?;
    publish(
        &mut tx,
        a.workspace,
        "sso.config_changed",
        json!({ "status": "draft" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok((
        StatusCode::CREATED,
        Json(Created {
            redirect_uri: deps.redirect_uri(&id),
            id,
        }),
    ))
}

/// Base roles JIT may or may not give (`None`: a custom role, decided by what the admin holds).
/// Whether `claim` may name the groups claim: 1 to 100 letters, digits and `_ - . : /` (a
/// namespaced claim such as `https://acme.example/groups` included).
fn groups_claim_ok(claim: &str) -> bool {
    (1..=100).contains(&claim.len())
        && claim
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
}

fn jit_base_role(role: &str) -> Option<bool> {
    match role {
        "owner" | "admin" => Some(false),
        "viewer" | "member" => Some(true),
        _ => None,
    }
}

/// The roles JIT may give: viewer, member, or a custom role the configuring admin may grant
/// (never owner or admin, D7).
async fn jit_role_ok(deps: &Deps, a: &Access, role: &str) -> ApiResult<bool> {
    if let Some(allowed) = jit_base_role(role) {
        return Ok(allowed);
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let Some(granted) = ever_one_tenancy::custom_roles::permissions(&mut conn, a.workspace, role)
        .await
        .map_err(db)?
    else {
        return Ok(false);
    };
    drop(conn);
    let held = deps
        .tenancy
        .permissions_of(a.workspace, a.account)
        .await?
        .unwrap_or_default();
    Ok(granted.iter().all(|t| held.contains(t)))
}

#[allow(
    clippy::too_many_lines,
    reason = "one validated patch, applied and audited in one transaction"
)]
pub(crate) async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<ConfigView>> {
    browser(&p)?;
    let a = manage(&deps, &p, &team).await?;
    deps.gates
        .check(a.workspace, ever_one_billing_api::GatedWork::Sso)
        .await?;
    let Some(fields) = body.as_object() else {
        return Err(ApiError::invalid("a JSON object of changes"));
    };
    // D2: a new issuer or client is a new identity provider, never an edit.
    if fields.contains_key("issuer") || fields.contains_key("client_id") {
        return Err(ApiError::invalid(
            "the issuer and client id never change: delete this identity provider and connect a new one",
        ));
    }
    if let Some(unknown) = fields.keys().find(|k| {
        !matches!(
            k.as_str(),
            "label"
                | "client_secret"
                | "jit_role"
                | "session_hours"
                | "email_trust"
                | "groups_claim"
        )
    }) {
        return Err(ApiError::invalid(format!("unknown field `{unknown}`")));
    }
    // Checked before the transaction: the check reads through a connection of its own, and a
    // plugin's pool may hold one.
    let jit_role = match fields.get("jit_role") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(r)) if jit_role_ok(&deps, &a, r).await? => Some(Some(r.clone())),
        Some(_) => {
            return Err(ApiError::invalid(
                "JIT can give viewer, member, or a custom role you may grant; never owner or admin",
            ));
        }
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let config = of_team(&mut tx, a.workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    let mut changed: Vec<&str> = Vec::new();
    if let Some(label) = fields.get("label") {
        let label = label.as_str().map(str::trim).unwrap_or_default();
        if label.is_empty() || label.chars().count() > 64 {
            return Err(ApiError::invalid("a label is 1–64 characters"));
        }
        sqlx::query("UPDATE p_sso_oidc.configs SET label = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(label)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        changed.push("label");
    }
    let mut secret_rotated = false;
    if let Some(secret) = fields.get("client_secret") {
        let secret = secret
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::invalid("a client secret is a non-empty string"))?;
        let sealed = deps
            .sealer
            .seal_str(secret, &secret_aad(&a.workspace.to_string(), &config.id))
            .map_err(OneError::internal)?;
        sqlx::query("UPDATE p_sso_oidc.configs SET client_secret_sealed = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(sealed)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        secret_rotated = true;
    }
    if let Some(role) = jit_role {
        sqlx::query("UPDATE p_sso_oidc.configs SET jit_role = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(&role)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        audit(
            &mut tx,
            &p,
            a.workspace,
            "sso.jit_changed",
            Some(format!("sso-config:{}", config.id)),
            json!({ "role": role }),
        )
        .await?;
        changed.push("jit_role");
    }
    if let Some(hours) = fields.get("session_hours") {
        let hours = hours
            .as_i64()
            .filter(|h| (1..=720).contains(h))
            .ok_or_else(|| ApiError::invalid("sessions last 1 to 720 hours"))?;
        sqlx::query("UPDATE p_sso_oidc.configs SET session_hours = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(i32::try_from(hours).unwrap_or(12))
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        changed.push("session_hours");
    }
    if let Some(trust) = fields.get("email_trust") {
        let trust = trust
            .as_str()
            .filter(|t| matches!(*t, "claim" | "domain"))
            .ok_or_else(|| ApiError::invalid("email trust is `claim` or `domain`"))?;
        sqlx::query("UPDATE p_sso_oidc.configs SET email_trust = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(trust)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        changed.push("email_trust");
    }
    if let Some(claim) = fields.get("groups_claim") {
        let claim = match claim {
            Value::Null => None,
            Value::String(c) if groups_claim_ok(c) => Some(c.as_str()),
            _ => {
                return Err(ApiError::invalid(
                    "the groups claim is a claim name (letters, digits, `_ - . : /`, up to 100), or null for none",
                ));
            }
        };
        sqlx::query("UPDATE p_sso_oidc.configs SET groups_claim = $2 WHERE id = $1")
            .bind(&config.id)
            .bind(claim)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
        changed.push("groups_claim");
    }
    sqlx::query("UPDATE p_sso_oidc.configs SET updated_at = now() WHERE id = $1")
        .bind(&config.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.config_updated",
        Some(format!("sso-config:{}", config.id)),
        json!({ "config": config.id, "changed": changed, "secret_rotated": secret_rotated }),
    )
    .await?;
    let fresh = by_id(&mut tx, &config.id)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    publish(
        &mut tx,
        a.workspace,
        "sso.config_changed",
        json!({ "status": fresh.status }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(ConfigView::from(&fresh)))
}

/// Stores a discovery result (or its failure).
async fn record_metadata(deps: &Deps, id: &str, meta: &Metadata) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE p_sso_oidc.configs
            SET authorization_endpoint = $2, token_endpoint = $3, userinfo_endpoint = $4,
                signing_algs = $5, iss_param_supported = $6, metadata_checked_at = now()
          WHERE id = $1",
    )
    .bind(id)
    .bind(&meta.authorization_endpoint)
    .bind(&meta.token_endpoint)
    .bind(&meta.userinfo_endpoint)
    .bind(&meta.signing_algs)
    .bind(meta.iss_param_supported)
    .execute(&deps.pool)
    .await
    .map(|_| ())
}

pub(crate) async fn refresh(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = manage(&deps, &p, &team).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let config = of_team(&mut conn, a.workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    drop(conn);
    let answer = match discover_limited(&deps, a.workspace, &config.issuer).await? {
        Ok(meta) => {
            record_metadata(&deps, &config.id, &meta)
                .await
                .map_err(pg)?;
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false, "reason": e.to_string() }),
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.config_refreshed",
        Some(format!("sso-config:{}", config.id)),
        json!({ "config": config.id, "ok": answer["ok"], "reason": answer.get("reason") }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(answer))
}

/// The scheduled refresh: each config's discovery document daily. A failure keeps the endpoints
/// it had and is retried the next day.
pub(crate) async fn refresh_due(deps: &Deps) -> Result<(), OneError> {
    let due: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, issuer FROM p_sso_oidc.configs
          WHERE metadata_checked_at IS NULL OR metadata_checked_at < now() - interval '1 day'
          ORDER BY metadata_checked_at NULLS FIRST LIMIT 50",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(|e| OneError::from(ever_one_db::DbError::sql(e)))?;
    for (id, issuer) in due {
        match oidc::discover(&deps.http, &issuer, deps.loopback, deps.allow_private()).await {
            Ok(meta) => {
                if let Err(e) = record_metadata(deps, &id, &meta).await {
                    tracing::warn!(config = %id, error = %e, "sso-oidc: discovery not recorded");
                }
            }
            Err(e) => {
                tracing::warn!(config = %id, reason = %e, "sso-oidc: discovery refresh failed");
                let _ = sqlx::query(
                    "UPDATE p_sso_oidc.configs SET metadata_checked_at = now() WHERE id = $1",
                )
                .bind(&id)
                .execute(&deps.pool)
                .await;
            }
        }
    }
    Ok(())
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<StatusCode> {
    browser(&p)?;
    let a = manage(&deps, &p, &team).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let config = of_team(&mut tx, a.workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    // Locked before revoking: a callback holding it finishes first (and its session is revoked
    // below); one that comes after finds no config.
    sqlx::query("SELECT 1 FROM p_sso_oidc.configs WHERE id = $1 FOR UPDATE")
        .bind(&config.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let method = method(&config.id);
    let identities: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_sso_oidc.identities WHERE config_id = $1")
            .bind(&config.id)
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
    let revoked = revoke::method(&mut tx, &method, None).await?;
    let required = workspaces::sso_required(&mut tx, a.workspace)
        .await
        .map_err(db)?;
    let cleared = required.as_deref() == Some(method.as_str());
    if cleared {
        workspaces::set_sso(&mut tx, a.workspace, None)
            .await
            .map_err(db)?;
    }
    sqlx::query("DELETE FROM p_sso_oidc.configs WHERE id = $1")
        .bind(&config.id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    audit(
        &mut tx,
        &p,
        a.workspace,
        "sso.config_deleted",
        Some(format!("sso-config:{}", config.id)),
        json!({ "config": config.id, "sessions_revoked": revoked.sessions,
                "keys_revoked": revoked.keys, "identities_removed": identities }),
    )
    .await?;
    if cleared {
        publish(
            &mut tx,
            a.workspace,
            "team.sso_changed",
            json!({ "provider": Value::Null }),
        )
        .await?;
    }
    publish(
        &mut tx,
        a.workspace,
        "sso.config_changed",
        json!({ "status": "deleted" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── enforcement ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Enforcement {
    enforced: bool,
}

#[allow(
    clippy::too_many_lines,
    reason = "on and off are one rule set: the gate, the lockout guard and the owner's way out"
)]
pub(crate) async fn enforcement(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<Enforcement>,
) -> ApiResult<StatusCode> {
    let workspace = team_of(&deps, &p, &team).await?;
    // D8: when the normal check fails (the IdP is down, say), the owner can still turn it off.
    let as_owner = match Access::require_in(&deps.tenancy, &p, workspace, "sso-oidc:manage").await {
        Ok(_) => false,
        Err(e) => {
            if !body.enforced
                && deps
                    .tenancy
                    .may_lift_sign_in_requirement(&p, workspace)
                    .await?
            {
                true
            } else {
                return Err(e.into());
            }
        }
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let config = of_team(&mut tx, workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    let method = method(&config.id);
    let current = workspaces::sso_required(&mut tx, workspace)
        .await
        .map_err(db)?;
    if body.enforced {
        browser(&p)?;
        deps.gates
            .check(workspace, ever_one_billing_api::GatedWork::Sso)
            .await?;
        if config.status != "active" {
            return Err(ApiError::invalid(
                "connect your own account through this identity provider first (Test and connect)",
            ));
        }
        let session = p.session().ok_or_else(ApiError::unauthenticated)?;
        if !ever_one_auth::sessions::satisfies(&mut tx, session, &method)
            .await
            .map_err(db)?
        {
            return Err(ApiError::invalid(
                "sign in with this identity provider first: requiring it now would lock you out",
            ));
        }
        if current.as_deref() == Some(method.as_str()) {
            return Ok(StatusCode::NO_CONTENT);
        }
        workspaces::set_sso(&mut tx, workspace, Some(&method))
            .await
            .map_err(db)?;
    } else {
        if current.as_deref() != Some(method.as_str()) {
            return Ok(StatusCode::NO_CONTENT);
        }
        workspaces::set_sso(&mut tx, workspace, None)
            .await
            .map_err(db)?;
    }
    let via = if as_owner {
        "owner-without-sso"
    } else {
        "settings"
    };
    audit(
        &mut tx,
        &p,
        workspace,
        "sso.enforcement_changed",
        Some(format!("sso-config:{}", config.id)),
        json!({ "config": config.id, "enforced": body.enforced, "via": via }),
    )
    .await?;
    publish(
        &mut tx,
        workspace,
        "team.sso_changed",
        json!({ "provider": body.enforced.then_some(method.as_str()) }),
    )
    .await?;
    if via == "owner-without-sso" {
        // D8, loudly: every admin hears about it.
        let team_name: String = sqlx::query_scalar("SELECT name FROM one_workspaces WHERE id = $1")
            .bind(workspace.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
        let admins: Vec<String> = sqlx::query_scalar(
            "SELECT e.email FROM one_memberships m
               JOIN one_emails e ON e.account_id = m.account_id AND e.is_primary
              WHERE m.workspace_id = $1 AND m.role IN ('owner', 'admin')",
        )
        .bind(workspace.to_string())
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        for to in admins {
            mail::queue(&mut tx, &deps, &mail::lifted(&to, &team_name)).await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── identities ──────────────────────────────────────────────────────────────

#[derive(Serialize)]
#[allow(clippy::struct_field_names, reason = "`linked_at` is the wire name")]
pub(crate) struct Linked {
    account_id: String,
    name: String,
    email: Option<String>,
    via: String,
    #[serde(with = "time::serde::rfc3339")]
    linked_at: OffsetDateTime,
    removed: bool,
}

pub(crate) async fn identities(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<Linked>>> {
    let a = manage(&deps, &p, &team).await?;
    let rows = sqlx::query(
        "SELECT i.account_id, i.via, i.created_at, i.removed_at IS NOT NULL AS removed,
                a.name, e.email
           FROM p_sso_oidc.identities i
           JOIN p_sso_oidc.configs c ON c.id = i.config_id
           LEFT JOIN one_accounts a ON a.id = i.account_id
           LEFT JOIN one_emails e ON e.account_id = i.account_id AND e.is_primary
          WHERE c.workspace_id = $1
          ORDER BY i.created_at",
    )
    .bind(a.workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Linked {
                account_id: r.try_get("account_id")?,
                name: r.try_get::<Option<String>, _>("name")?.unwrap_or_default(),
                email: r.try_get("email")?,
                via: r.try_get("via")?,
                linked_at: r.try_get("created_at")?,
                removed: r.try_get("removed")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(pg)
}

/// Unlinks one account's identity at a config, revoking what it gave (I7).
async fn unlink_account(
    deps: &Deps,
    principal: &Principal,
    config: &Config,
    account: AccountId,
    by: &str,
) -> ApiResult<bool> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let removed =
        sqlx::query("DELETE FROM p_sso_oidc.identities WHERE config_id = $1 AND account_id = $2")
            .bind(&config.id)
            .bind(account.to_string())
            .execute(&mut *tx)
            .await
            .map_err(pg)?
            .rows_affected()
            > 0;
    if !removed {
        return Ok(false);
    }
    let revoked = revoke::method(&mut tx, &method(&config.id), Some(account)).await?;
    // The account's full sessions lost their proof: where the team requires this provider, its
    // open streams and consoles re-check now rather than at their next timer.
    if workspaces::sso_required(&mut tx, config.workspace)
        .await
        .map_err(db)?
        .is_some_and(|r| r == method(&config.id))
    {
        publish(
            &mut tx,
            config.workspace,
            "team.sso_changed",
            json!({ "provider": method(&config.id) }),
        )
        .await?;
    }
    audit(
        &mut tx,
        principal,
        config.workspace,
        "sso.identity_unlinked",
        Some(format!("account:{account}")),
        json!({ "account": account.to_string(), "by": by,
                "sessions_revoked": revoked.sessions, "keys_revoked": revoked.keys }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(true)
}

pub(crate) async fn unlink(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let a = manage(&deps, &p, &team).await?;
    let account: AccountId = account
        .parse()
        .map_err(|_| ApiError::not_found("identity"))?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let config = of_team(&mut conn, a.workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("no identity provider"))?;
    drop(conn);
    if unlink_account(&deps, &p, &config, account, "admin").await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("identity"))
    }
}

// ── /required: the app's gate ───────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct RequiredQuery {
    team: Option<String>,
}

#[derive(Serialize)]
struct Required {
    method: String,
    kind: &'static str,
    label: String,
    satisfied: bool,
    start_url: String,
    connect_url: String,
}

/// What a team requires, for its members (membership only: the gate exists for those who do not
/// pass the requirement, so this cannot sit behind it).
pub(crate) async fn required(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<RequiredQuery>,
) -> ApiResult<Response> {
    let account = p.account().ok_or_else(ApiError::unauthenticated)?;
    let workspace = team_of(&deps, &p, q.team.as_deref().unwrap_or("current")).await?;
    if p.bound_workspace().is_some_and(|bound| bound != workspace)
        || deps
            .tenancy
            .permissions_of(workspace, account)
            .await?
            .is_none()
    {
        return Err(ApiError::not_found("workspace"));
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let Some(method) = workspaces::sso_required(&mut conn, workspace)
        .await
        .map_err(db)?
    else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let satisfied = match p.session() {
        Some(session) => ever_one_auth::sessions::satisfies(&mut conn, session, &method)
            .await
            .map_err(db)?,
        None => false,
    };
    let answer = if let Some(id) = config_of_method(&method) {
        let label = by_id(&mut conn, id)
            .await?
            .map_or_else(|| "single sign-on".to_owned(), |c| c.label);
        Required {
            kind: "workspace",
            label,
            satisfied,
            start_url: format!("/v1/sso-oidc/start?config={id}"),
            connect_url: format!("/v1/sso-oidc/start?config={id}&link=1"),
            method,
        }
    } else {
        Required {
            kind: "installation",
            label: method.clone(),
            satisfied,
            start_url: format!("/v1/auth/oauth/{method}/start"),
            connect_url: format!("/v1/auth/oauth/{method}/start?link=1"),
            method,
        }
    };
    Ok(Json(answer).into_response())
}

// ── /mine: the IdPs that can sign me in ─────────────────────────────────────

#[derive(Serialize)]
pub(crate) struct Mine {
    config_id: String,
    workspace_id: String,
    team_name: String,
    label: String,
    #[serde(with = "time::serde::rfc3339")]
    linked_at: OffsetDateTime,
}

fn account_wide(p: &Principal) -> ApiResult<AccountId> {
    match p {
        Principal::Account { account, .. } => Ok(*account),
        Principal::WorkspaceSession { .. } => Err(ApiError::forbidden(
            "this needs your full account: sign in with your usual method",
        )),
        _ => Err(ApiError::forbidden("this needs a browser session")),
    }
}

pub(crate) async fn mine(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
) -> ApiResult<Json<Vec<Mine>>> {
    let account = account_wide(&p)?;
    let rows = sqlx::query(
        "SELECT c.id, c.workspace_id, c.label, w.name, i.created_at
           FROM p_sso_oidc.identities i
           JOIN p_sso_oidc.configs c ON c.id = i.config_id
           JOIN one_workspaces w ON w.id = c.workspace_id AND w.deleted_at IS NULL
          WHERE i.account_id = $1
          ORDER BY i.created_at",
    )
    .bind(account.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Mine {
                config_id: r.try_get("id")?,
                workspace_id: r.try_get("workspace_id")?,
                team_name: r.try_get("name")?,
                label: r.try_get("label")?,
                linked_at: r.try_get("created_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map(Json)
        .map_err(pg)
}

pub(crate) async fn unlink_mine(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(config): Path<String>,
) -> ApiResult<StatusCode> {
    let account = account_wide(&p)?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let config = by_id(&mut conn, &config)
        .await?
        .ok_or_else(|| ApiError::not_found("identity"))?;
    drop(conn);
    if unlink_account(&deps, &p, &config, account, "self").await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("identity"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_secret_aad_names_its_row() {
        assert_eq!(super::secret_aad("ws1", "c1"), "sso-oidc:ws1:c1");
        assert_ne!(
            super::secret_aad("ws1", "c1"),
            super::secret_aad("ws2", "c1")
        );
    }

    #[test]
    fn groups_claims_are_claim_names() {
        for ok in [
            "groups",
            "roles",
            "https://acme.example/groups",
            "cognito:groups",
        ] {
            assert!(super::groups_claim_ok(ok), "{ok}");
        }
        for bad in [
            "",
            "a b",
            "groups
",
            &"g".repeat(101),
        ] {
            assert!(!super::groups_claim_ok(bad), "{bad}");
        }
    }

    #[test]
    fn jit_roles_exclude_owner_and_admin() {
        assert_eq!(super::jit_base_role("owner"), Some(false));
        assert_eq!(super::jit_base_role("admin"), Some(false));
        assert_eq!(super::jit_base_role("viewer"), Some(true));
        assert_eq!(super::jit_base_role("member"), Some(true));
        assert_eq!(
            super::jit_base_role("dev"),
            None,
            "custom: by what the admin holds"
        );
        assert!(super::valid_token_auth("client_secret_basic"));
        assert!(super::valid_token_auth("none"));
        assert!(!super::valid_token_auth("private_key_jwt"));
    }
}
