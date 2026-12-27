//! Service accounts and their deploy tokens (spec 044 / H23 decisions 13 and 14):
//! `/v1/teams/{team}/service-accounts[/{account}[/tokens[/{token}]]]`, and the
//! `access.service_accounts.*` and `access.tokens.*` actions through the same functions.
//!
//! A service account is a `guest` of one team with no sign-in: what it may do comes from the role
//! bindings named after it. Its tokens print `oned_…`, live 365 days unless asked otherwise (730
//! at most), and are paused, rolled and revoked like personal keys. Reading them takes
//! `access:read`; everything else `access:manage`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ever_one_auth::api_keys;
use ever_one_auth::service_accounts::{
    self as accounts, DEPLOY_TOKEN_DAYS, DEPLOY_TOKEN_MAX_DAYS, ServiceAccount,
};
use ever_one_core::AccountId;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_tenancy::Access;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::{Duration, OffsetDateTime};

use crate::{Deps, audit_entry, db, pg, publish, require};

/// `POST /service-accounts`.
#[derive(Debug, Deserialize)]
pub(crate) struct NewAccount {
    /// `^[a-z][a-z0-9-]{1,40}$`, unique in the team.
    pub(crate) name: String,
}

/// `POST /service-accounts/{account}/tokens`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NewToken {
    /// 1–64 characters.
    pub(crate) name: String,
    /// 1–730; 365 when absent.
    pub(crate) expires_in_days: Option<i64>,
    /// The scopes it may act in, inside the account's bindings (as a personal key's `restrict`).
    #[serde(default)]
    pub(crate) restrict: Option<Vec<Value>>,
    /// The networks it may be used from.
    #[serde(default)]
    pub(crate) allowed_cidrs: Vec<String>,
    /// Requests a minute (600 when absent).
    pub(crate) rate_limit_per_minute: Option<i32>,
}

/// A token as created: the raw value is shown once.
#[derive(Debug, Serialize)]
pub(crate) struct IssuedToken {
    id: String,
    key: String,
    prefix: String,
    account_id: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

/// A roll's body.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Roll {
    /// How long the old secret keeps working, 0–1,440 minutes (60 when absent).
    pub(crate) overlap_minutes: Option<i64>,
}

/// What can be done to a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenOp {
    Pause,
    Resume,
    Roll,
    Revoke,
}

impl TokenOp {
    pub(crate) fn parse(op: &str) -> Option<Self> {
        match op {
            "pause" => Some(Self::Pause),
            "resume" => Some(Self::Resume),
            "roll" => Some(Self::Roll),
            "revoke" => Some(Self::Revoke),
            _ => None,
        }
    }

    const fn change(self) -> &'static str {
        match self {
            Self::Pause => "paused",
            Self::Resume => "resumed",
            Self::Roll => "rolled",
            Self::Revoke => "revoked",
        }
    }
}

/// The team's service account `id_or_name`, or 404.
async fn find(
    conn: &mut PgConnection,
    access: &Access,
    id_or_name: &str,
) -> ApiResult<(AccountId, String)> {
    accounts::find(conn, access.workspace, id_or_name)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("service account"))
}

// ── operations (routes and actions) ─────────────────────────────────────────

/// The team's service accounts.
pub(crate) async fn list_in(deps: &Deps, access: &Access) -> ApiResult<Vec<ServiceAccount>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    accounts::list(&mut conn, access.workspace)
        .await
        .map_err(db)
}

/// Creates a service account.
pub(crate) async fn create_in(
    deps: &Deps,
    access: &Access,
    name: &str,
) -> ApiResult<ServiceAccount> {
    let name = name.trim();
    if !accounts::valid_name(name) {
        return Err(ApiError::invalid(
            "a service account name is 2 to 41 lower-case letters, digits and dashes, \
             starting with a letter",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let Some(created) = accounts::create(&mut tx, access.workspace, name)
        .await
        .map_err(db)?
    else {
        return Err(ApiError::conflict(format!(
            "a service account named `{name}` exists in this team"
        )));
    };
    let fact = json!({ "id": created.id, "name": name });
    audit_entry(
        &mut tx,
        access,
        "access.service_account_created",
        Some(format!("service_account:{}", created.id)),
        fact.clone(),
    )
    .await?;
    publish(&mut tx, access.workspace, "service_account.created", fact).await?;
    tx.commit().await.map_err(pg)?;
    Ok(created)
}

/// Deletes a service account: its tokens are revoked, its bindings and group places removed.
pub(crate) async fn delete_in(deps: &Deps, access: &Access, id_or_name: &str) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (account, name) = find(&mut tx, access, id_or_name).await?;
    let bindings =
        ever_one_tenancy::bindings::forget_account(&mut tx, access.workspace, &account.to_string())
            .await
            .map_err(pg)?;
    if !accounts::delete(&mut tx, access.workspace, account)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("service account"));
    }
    let fact = json!({ "id": account.to_string(), "name": name });
    audit_entry(
        &mut tx,
        access,
        "access.service_account_deleted",
        Some(format!("service_account:{account}")),
        json!({ "id": account.to_string(), "name": name, "bindings_removed": bindings }),
    )
    .await?;
    publish(&mut tx, access.workspace, "service_account.deleted", fact).await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// A service account's live tokens.
pub(crate) async fn tokens_of(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
) -> ApiResult<Vec<api_keys::Listed>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let (account, _) = find(&mut conn, access, id_or_name).await?;
    api_keys::list(&mut conn, account).await.map_err(db)
}

/// Issues a deploy token.
pub(crate) async fn issue_in(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
    body: NewToken,
) -> ApiResult<IssuedToken> {
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(ApiError::invalid("a token name is 1–64 characters"));
    }
    let days = body.expires_in_days.unwrap_or(DEPLOY_TOKEN_DAYS);
    if !(1..=DEPLOY_TOKEN_MAX_DAYS).contains(&days) {
        return Err(ApiError::invalid(format!(
            "a deploy token lives 1 to {DEPLOY_TOKEN_MAX_DAYS} days"
        )));
    }
    let limits = api_keys::Limits::checked(
        body.restrict,
        body.allowed_cidrs,
        body.rate_limit_per_minute,
    )
    .map_err(ApiError::invalid)?;
    let expires_at = OffsetDateTime::now_utc() + Duration::days(days);
    // The sign-in method the issuer satisfies (spec 011 D9): a team that requires one accepts
    // the token, and stops accepting it if it requires another later.
    let method = deps
        .tenancy
        .satisfied_method(&access.principal, access.workspace)
        .await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (account, account_name) = find(&mut tx, access, id_or_name).await?;
    let issued = api_keys::issue_deploy(
        &mut tx,
        account,
        access.workspace,
        name,
        expires_at,
        method.as_deref(),
    )
    .await
    .map_err(db)?;
    let limited = limits.restrict.is_some()
        || !limits.allowed_cidrs.is_empty()
        || limits.rate_limit_per_minute.is_some();
    if limited {
        api_keys::set_limits(&mut tx, &issued.id, &limits)
            .await
            .map_err(db)?;
    }
    audit_entry(
        &mut tx,
        access,
        "access.token_created",
        Some(format!("api_key:{}", issued.id)),
        json!({
            "service_account": account_name,
            "name": name,
            "prefix": issued.prefix,
            "expires_in_days": days,
            "restricted": limits.restrict.is_some(),
            "networks": limits.allowed_cidrs.len(),
        }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "service_account.token_changed",
        json!({ "account_id": account.to_string(), "token_id": issued.id, "change": "created" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(IssuedToken {
        id: issued.id,
        key: issued.key,
        prefix: issued.prefix,
        account_id: account.to_string(),
        expires_at,
    })
}

/// Pauses, resumes, rolls or revokes a token. A roll answers the new secret (shown once).
pub(crate) async fn token_op_in(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
    token: &str,
    op: TokenOp,
    roll: Roll,
) -> ApiResult<Option<Value>> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (account, account_name) = find(&mut tx, access, id_or_name).await?;
    let mut data = json!({ "service_account": account_name });
    let answer = match op {
        TokenOp::Pause | TokenOp::Resume => {
            if !api_keys::set_paused(&mut tx, account, token, op == TokenOp::Pause)
                .await
                .map_err(db)?
            {
                return Err(ApiError::not_found("token"));
            }
            None
        }
        TokenOp::Revoke => {
            if !api_keys::revoke(&mut tx, account, token)
                .await
                .map_err(db)?
            {
                return Err(ApiError::not_found("token"));
            }
            None
        }
        TokenOp::Roll => {
            let minutes = roll.overlap_minutes.unwrap_or(60);
            if !(0..=1440).contains(&minutes) {
                return Err(ApiError::invalid("the overlap is 0 to 1,440 minutes"));
            }
            let Some(issued) = api_keys::roll(&mut tx, account, token, Duration::minutes(minutes))
                .await
                .map_err(db)?
            else {
                return Err(ApiError::not_found("token"));
            };
            data["overlap_minutes"] = json!(minutes);
            Some(json!({
                "id": issued.id,
                "key": issued.key,
                "prefix": issued.prefix,
                "overlap_minutes": minutes,
            }))
        }
    };
    audit_entry(
        &mut tx,
        access,
        &format!("access.token_{}", op.change()),
        Some(format!("api_key:{token}")),
        data,
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "service_account.token_changed",
        json!({ "account_id": account.to_string(), "token_id": token, "change": op.change() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(answer)
}

// ── routes ──────────────────────────────────────────────────────────────────

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<ServiceAccount>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(list_in(&deps, &access).await?))
}

pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<NewAccount>,
) -> ApiResult<(StatusCode, Json<ServiceAccount>)> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok((
        StatusCode::CREATED,
        Json(create_in(&deps, &access, &body.name).await?),
    ))
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    delete_in(&deps, &access, &account).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn tokens(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
) -> ApiResult<Json<Vec<api_keys::Listed>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(tokens_of(&deps, &access, &account).await?))
}

pub(crate) async fn issue(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
    Json(body): Json<NewToken>,
) -> ApiResult<(StatusCode, Json<IssuedToken>)> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok((
        StatusCode::CREATED,
        Json(issue_in(&deps, &access, &account, body).await?),
    ))
}

pub(crate) async fn revoke(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account, token)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    token_op_in(
        &deps,
        &access,
        &account,
        &token,
        TokenOp::Revoke,
        Roll::default(),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST …/tokens/{id}:pause|:resume|:roll`.
pub(crate) async fn token_op(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account, token)): Path<(String, String, String)>,
    body: Option<Json<Roll>>,
) -> ApiResult<Response> {
    let Some((token, op)) = token.rsplit_once(':') else {
        return Err(ApiError::not_found("no such operation on a token"));
    };
    let op = TokenOp::parse(op)
        .filter(|op| *op != TokenOp::Revoke)
        .ok_or_else(|| ApiError::not_found("no such operation on a token"))?;
    let access = require(&deps, &principal, &team, "access:manage").await?;
    let roll = body.map(|Json(b)| b).unwrap_or_default();
    Ok(
        match token_op_in(&deps, &access, &account, token, op, roll).await? {
            Some(answer) => Json(answer).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
    )
}
