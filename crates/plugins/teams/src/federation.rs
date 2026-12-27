//! Keyless CI federation (spec 044 / H23 decision 16): a service account's trust rules,
//! `/v1/teams/{team}/service-accounts/{account}/federation[/{rule}]`, and the exchange,
//! `POST /v1/teams/token-exchange` (RFC 8693's form), which turns a CI job's OIDC token into a
//! 15-minute key of the service account.
//!
//! The exchange checks, in order: the token is a JWT; the team's service account holds a rule for
//! its issuer; the issuer's keys (its discovery document's `jwks_uri`, fetched through
//! `ever_one_outbound::public` and cached an hour) verify its RS256 or ES256 signature; it is
//! within `exp` and `nbf` (60 s of skew); one rule's audience and claims match. Every refusal is
//! the same `invalid_grant` but for its description, so a caller learns what to fix in its own
//! token and nothing about the team's other rules.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr as _;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::{Form, Json};
use ever_one_auth::federation::{self as rules, FEDERATED_KEY_MINUTES, Rule};
use ever_one_auth::{api_keys, service_accounts};
use ever_one_core::{Principal, WorkspaceId};
use ever_one_crypto::jws::CompactJws;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_outbound::public;
use ever_one_tenancy::Access;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;

use crate::{Deps, audit_entry, db, pg, publish, require};

/// The grant type of RFC 8693.
const TOKEN_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";

/// How long an issuer's keys are kept.
const KEYS_TTL: Duration = Duration::from_secs(3600);

/// Keys older than this are fetched again when a signature does not verify (a rotated key).
const REFETCH_AFTER: Duration = Duration::from_secs(300);

/// The most issuers whose keys are kept.
const MAX_ISSUERS: usize = 100;

/// Clock skew allowed on `exp`, `nbf` and `iat`.
const SKEW_SECS: i64 = 60;

/// Exchanges per team per minute.
const EXCHANGES_PER_MINUTE: i32 = 120;

/// The claims an exchange's audit row keeps (who ran what, where): never the whole token.
const AUDITED_CLAIMS: [&str; 18] = [
    "iss",
    "sub",
    "aud",
    "repository",
    "repository_owner",
    "ref",
    "ref_type",
    "sha",
    "environment",
    "workflow_ref",
    "job_workflow_ref",
    "run_id",
    "run_attempt",
    "actor",
    "project_path",
    "pipeline_id",
    "job_id",
    "user_login",
];

/// Whether the installation answers on a loopback URL (development and tests may then name a
/// local issuer).
/// By the installation's own rule (`PublicUrl::is_loopback`): a user name in front of the host is
/// not loopback; any `127/8` address and a `.localhost` name are.
pub(crate) fn loopback(public_url: &ever_one_http_api::PublicUrl) -> bool {
    public_url.is_loopback()
}

// ── the issuers' keys ───────────────────────────────────────────────────────

struct Cached {
    at: Instant,
    keys: Vec<Value>,
}

/// Issuers' published keys, fetched through the public-only client and kept an hour.
pub(crate) struct KeyCache {
    entries: Mutex<HashMap<String, Cached>>,
    loopback: bool,
}

impl KeyCache {
    pub(crate) fn new(loopback: bool) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            loopback,
        }
    }

    /// `issuer`'s keys; `again` fetches them anew if they are older than [`REFETCH_AFTER`].
    async fn keys(&self, issuer: &str, again: bool) -> Result<Vec<Value>, String> {
        {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = entries.get(issuer) {
                let age = cached.at.elapsed();
                if age < KEYS_TTL && !(again && age >= REFETCH_AFTER) {
                    return Ok(cached.keys.clone());
                }
            }
        }
        let keys = self.fetch(issuer).await?;
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_ISSUERS && !entries.contains_key(issuer) {
            let oldest = entries
                .iter()
                .min_by_key(|(_, c)| c.at)
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            issuer.to_owned(),
            Cached {
                at: Instant::now(),
                keys: keys.clone(),
            },
        );
        Ok(keys)
    }

    async fn fetch(&self, issuer: &str) -> Result<Vec<Value>, String> {
        let client = public::client(self.loopback, Duration::from_secs(5))
            .map_err(|_| "no HTTP client".to_owned())?;
        let discovery = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let url = public::check_url(&discovery, self.loopback, false)
            .map_err(|e| format!("the issuer's discovery URL is refused: {e}"))?;
        let document = get_json(&client, url, 64 * 1024).await?;
        // OIDC Discovery §4.3: the document names the issuer it was fetched for.
        if document.get("issuer").and_then(Value::as_str) != Some(issuer) {
            return Err("the discovery document names another issuer".into());
        }
        let jwks_uri = document
            .get("jwks_uri")
            .and_then(Value::as_str)
            .ok_or_else(|| "the discovery document names no keys".to_owned())?;
        let url = public::check_url(jwks_uri, self.loopback, false)
            .map_err(|e| format!("the issuer's key URL is refused: {e}"))?;
        let jwks = get_json(&client, url, 256 * 1024).await?;
        jwks.get("keys")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| "the issuer's key set has no keys".to_owned())
    }
}

async fn get_json(client: &reqwest::Client, url: url::Url, max: usize) -> Result<Value, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("the issuer is unreachable: {}", public::reason(&e)))?;
    if !response.status().is_success() && !response.status().is_redirection() {
        return Err(format!(
            "the issuer answered {}",
            response.status().as_u16()
        ));
    }
    let body = public::read_capped(response, max)
        .await
        .map_err(|e| format!("the issuer's answer is refused: {e}"))?;
    serde_json::from_slice(&body).map_err(|_| "the issuer's answer is not JSON".to_owned())
}

// ── trust rules (routes and actions) ────────────────────────────────────────

/// `POST …/federation`.
#[derive(Debug, Deserialize)]
pub(crate) struct NewRule {
    pub(crate) issuer: String,
    #[serde(default)]
    pub(crate) audience: Option<String>,
    pub(crate) claims: BTreeMap<String, String>,
}

async fn account_of(
    conn: &mut PgConnection,
    access: &Access,
    id_or_name: &str,
) -> ApiResult<(ever_one_core::AccountId, String)> {
    service_accounts::find(conn, access.workspace, id_or_name)
        .await
        .map_err(db)?
        .ok_or_else(|| ApiError::not_found("service account"))
}

/// A service account's rules.
pub(crate) async fn list_in(deps: &Deps, access: &Access, account: &str) -> ApiResult<Vec<Rule>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let (account, _) = account_of(&mut conn, access, account).await?;
    rules::rules_of(&mut conn, access.workspace, account)
        .await
        .map_err(db)
}

/// Adds a rule.
pub(crate) async fn create_in(
    deps: &Deps,
    access: &Access,
    account: &str,
    body: NewRule,
) -> ApiResult<Rule> {
    let issuer = body.issuer.trim().to_owned();
    public::check_url(&issuer, deps.loopback, false)
        .map_err(|e| ApiError::invalid(format!("the issuer is refused: {e}")))?;
    let audience = body
        .audience
        .map(|a| a.trim().to_owned())
        .filter(|a| !a.is_empty());
    rules::check_rule(&issuer, audience.as_deref(), &body.claims).map_err(ApiError::invalid)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (account, name) = account_of(&mut tx, access, account).await?;
    let Some(rule) = rules::add_rule(
        &mut tx,
        access.workspace,
        account,
        &issuer,
        audience.as_deref(),
        &body.claims,
        &access.account.to_string(),
    )
    .await
    .map_err(db)?
    else {
        return Err(ApiError::conflict(format!(
            "a service account holds at most {} trust rules",
            rules::MAX_RULES
        )));
    };
    audit_entry(
        &mut tx,
        access,
        "access.federation_created",
        Some(format!("federation_rule:{}", rule.id)),
        json!({ "service_account": name, "issuer": issuer, "audience": audience,
                "claims": body.claims }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "service_account.federation_changed",
        json!({ "account_id": account.to_string(), "rule_id": rule.id, "change": "created" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(rule)
}

/// Removes a rule.
pub(crate) async fn delete_in(
    deps: &Deps,
    access: &Access,
    account: &str,
    rule: &str,
) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (account, name) = account_of(&mut tx, access, account).await?;
    if !rules::delete_rule(&mut tx, access.workspace, account, rule)
        .await
        .map_err(db)?
    {
        return Err(ApiError::not_found("trust rule"));
    }
    audit_entry(
        &mut tx,
        access,
        "access.federation_deleted",
        Some(format!("federation_rule:{rule}")),
        json!({ "service_account": name }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "service_account.federation_changed",
        json!({ "account_id": account.to_string(), "rule_id": rule, "change": "deleted" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
) -> ApiResult<Json<Vec<Rule>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(list_in(&deps, &access, &account).await?))
}

pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account)): Path<(String, String)>,
    Json(body): Json<NewRule>,
) -> ApiResult<(StatusCode, Json<Rule>)> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok((
        StatusCode::CREATED,
        Json(create_in(&deps, &access, &account, body).await?),
    ))
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, account, rule)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    delete_in(&deps, &access, &account, &rule).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── the exchange ────────────────────────────────────────────────────────────

/// `POST /v1/teams/token-exchange`, form-encoded.
#[derive(Debug, Deserialize)]
pub(crate) struct Exchange {
    grant_type: String,
    subject_token: String,
    subject_token_type: String,
    /// The team (workspace id).
    team: String,
    /// The service account's name or id.
    service_account: String,
}

/// An exchange refused: an OAuth error answer (RFC 6749 §5.2).
#[derive(Debug)]
struct Refusal {
    status: StatusCode,
    error: &'static str,
    description: String,
}

impl Refusal {
    fn new(status: StatusCode, error: &'static str, description: impl Into<String>) -> Self {
        Self {
            status,
            error,
            description: description.into(),
        }
    }

    fn invalid_grant(description: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_grant", description)
    }

    fn invalid_request(description: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", description)
    }

    fn internal<E>(_: E) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "try again",
        )
    }

    fn no_rule() -> Self {
        Self::invalid_grant("the token matches no trust rule of this service account")
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (
            self.status,
            [(CACHE_CONTROL, "no-store")],
            Json(json!({ "error": self.error, "error_description": self.description })),
        )
            .into_response()
    }
}

/// Whether `claims` are within their times at `now`.
fn timely(claims: &Value, now: i64) -> bool {
    let at = |name: &str| claims.get(name).and_then(Value::as_i64);
    let Some(exp) = at("exp") else {
        return false;
    };
    exp + SKEW_SECS > now
        && at("nbf").is_none_or(|nbf| nbf - SKEW_SECS <= now)
        && at("iat").is_none_or(|iat| iat - SKEW_SECS <= now)
}

/// Whether the token is for `audience`.
fn for_audience(claims: &Value, audience: &str) -> bool {
    match claims.get("aud") {
        Some(Value::String(aud)) => aud == audience,
        Some(Value::Array(all)) => all.iter().any(|a| a.as_str() == Some(audience)),
        _ => false,
    }
}

pub(crate) async fn exchange(State(deps): State<Deps>, Form(req): Form<Exchange>) -> Response {
    match exchange_in(&deps, req).await {
        Ok(answer) => (StatusCode::OK, [(CACHE_CONTROL, "no-store")], Json(answer)).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

/// The request's shape: the grant, the token type, the team and the token.
fn shape(req: &Exchange) -> Result<(WorkspaceId, CompactJws), Refusal> {
    if req.grant_type != TOKEN_EXCHANGE {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only token exchange",
        ));
    }
    if !matches!(
        req.subject_token_type.as_str(),
        "urn:ietf:params:oauth:token-type:jwt" | "urn:ietf:params:oauth:token-type:id_token"
    ) {
        return Err(Refusal::invalid_request("the subject token is a JWT"));
    }
    let workspace = WorkspaceId::from_str(req.team.trim())
        .map_err(|_| Refusal::invalid_request("`team` is a team id"))?;
    let jws = CompactJws::parse(req.subject_token.trim())
        .ok_or_else(|| Refusal::invalid_grant("the subject token is not a JWT"))?;
    Ok((workspace, jws))
}

/// The service account the exchange names, with its rules for the token's issuer.
struct Candidates {
    account: ever_one_core::AccountId,
    name: String,
    issuer: String,
    rules: Vec<Rule>,
}

async fn candidates(
    deps: &Deps,
    workspace: WorkspaceId,
    service_account: &str,
    jws: &CompactJws,
    now: OffsetDateTime,
) -> Result<Candidates, Refusal> {
    let mut conn = deps.pool.acquire().await.map_err(Refusal::internal)?;
    let bucket = format!("token_exchange:{workspace}");
    if !ever_one_auth::rate::hit_sliding(&mut conn, &bucket, 60, EXCHANGES_PER_MINUTE, now)
        .await
        .map_err(Refusal::internal)?
    {
        return Err(Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "too many exchanges for this team; try again in a minute",
        ));
    }
    let issuer = jws
        .claims
        .get("iss")
        .and_then(Value::as_str)
        .ok_or_else(Refusal::no_rule)?;
    let (account, name) = service_accounts::find(&mut conn, workspace, service_account)
        .await
        .map_err(Refusal::internal)?
        .ok_or_else(Refusal::no_rule)?;
    let rules: Vec<Rule> = rules::rules_of(&mut conn, workspace, account)
        .await
        .map_err(Refusal::internal)?
        .into_iter()
        .filter(|r| r.issuer == issuer)
        .collect();
    if rules.is_empty() {
        return Err(Refusal::no_rule());
    }
    Ok(Candidates {
        account,
        name,
        issuer: issuer.to_owned(),
        rules,
    })
}

/// The token's signature, by its issuer's keys (fetched again once if they may have rotated).
async fn verify(deps: &Deps, jws: &CompactJws, issuer: &str) -> Result<(), Refusal> {
    let keys = deps
        .keys
        .keys(issuer, false)
        .await
        .map_err(Refusal::invalid_grant)?;
    if jws.verified_by(&keys) {
        return Ok(());
    }
    let keys = deps
        .keys
        .keys(issuer, true)
        .await
        .map_err(Refusal::invalid_grant)?;
    if jws.verified_by(&keys) {
        Ok(())
    } else {
        Err(Refusal::invalid_grant(
            "the token's signature does not verify",
        ))
    }
}

async fn exchange_in(deps: &Deps, req: Exchange) -> Result<Value, Refusal> {
    let (workspace, jws) = shape(&req)?;
    let now = OffsetDateTime::now_utc();
    let found = candidates(deps, workspace, req.service_account.trim(), &jws, now).await?;
    verify(deps, &jws, &found.issuer).await?;
    if !timely(&jws.claims, now.unix_timestamp()) {
        return Err(Refusal::invalid_grant(
            "the token is expired or not yet valid",
        ));
    }
    let own_audience = deps.public_url.0.trim_end_matches('/').to_owned();
    let rule = found
        .rules
        .iter()
        .find(|rule| {
            for_audience(
                &jws.claims,
                rule.audience.as_deref().unwrap_or(&own_audience),
            ) && rule.matches(&jws.claims)
        })
        .ok_or_else(Refusal::no_rule)?;
    mint(deps, workspace, &found, &rule.id, &jws.claims, now).await
}

/// The 15-minute key, audited with the token's identifying claims.
async fn mint(
    deps: &Deps,
    workspace: WorkspaceId,
    found: &Candidates,
    rule: &str,
    claims: &Value,
    now: OffsetDateTime,
) -> Result<Value, Refusal> {
    let label = claims
        .get("repository")
        .or_else(|| claims.get("project_path"))
        .or_else(|| claims.get("sub"))
        .and_then(Value::as_str)
        .unwrap_or("CI");
    let key_name: String = format!("federated: {label}").chars().take(64).collect();
    let expires_at = now + time::Duration::minutes(FEDERATED_KEY_MINUTES);
    let mut tx = deps.pool.begin().await.map_err(Refusal::internal)?;
    // The team's sign-in requirement now (spec 011 D9): whoever wrote the rule satisfied it.
    let method = ever_one_tenancy::workspaces::sso_required(&mut tx, workspace)
        .await
        .map_err(Refusal::internal)?;
    let key = api_keys::issue_federated(
        &mut tx,
        found.account,
        workspace,
        &key_name,
        expires_at,
        method.as_deref(),
    )
    .await
    .map_err(Refusal::internal)?;
    let audited: serde_json::Map<String, Value> = AUDITED_CLAIMS
        .iter()
        .filter_map(|c| claims.get(*c).map(|v| ((*c).to_owned(), v.clone())))
        .collect();
    let actor = Principal::ApiKey {
        account: found.account,
        workspace,
        key: key.id.clone(),
        team_sso: false,
    };
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor, "access.token_exchanged")
            .in_workspace(workspace)
            .target(format!("api_key:{}", key.id))
            .data(json!({ "service_account": found.name, "rule": rule, "claims": audited })),
    )
    .await
    .map_err(Refusal::internal)?;
    tx.commit().await.map_err(Refusal::internal)?;
    Ok(json!({
        "access_token": key.key,
        "issued_token_type": "urn:ietf:params:oauth:token-type:access_token",
        "token_type": "Bearer",
        "expires_in": FEDERATED_KEY_MINUTES * 60,
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{for_audience, timely};

    fn loopback(public_url: &str) -> bool {
        super::loopback(&ever_one_http_api::PublicUrl(public_url.into()))
    }

    #[test]
    fn times_allow_a_minute_of_skew() {
        let now = 1_000_000;
        assert!(timely(&json!({ "exp": now + 1 }), now));
        assert!(timely(&json!({ "exp": now - 59 }), now));
        assert!(!timely(&json!({ "exp": now - 61 }), now));
        assert!(!timely(&json!({}), now), "exp is required");
        assert!(!timely(&json!({ "exp": now + 300, "nbf": now + 120 }), now));
        assert!(timely(&json!({ "exp": now + 300, "nbf": now + 30 }), now));
        assert!(!timely(&json!({ "exp": now + 300, "iat": now + 600 }), now));
    }

    #[test]
    fn the_audience_is_a_string_or_one_of_a_list() {
        assert!(for_audience(
            &json!({ "aud": "https://one.example" }),
            "https://one.example"
        ));
        assert!(for_audience(
            &json!({ "aud": ["x", "https://one.example"] }),
            "https://one.example"
        ));
        assert!(!for_audience(
            &json!({ "aud": "https://other.example" }),
            "https://one.example"
        ));
        assert!(!for_audience(&json!({}), "https://one.example"));
    }

    #[test]
    fn loopback_installations_are_recognised() {
        assert!(loopback("http://127.0.0.1:8970"));
        assert!(loopback("http://localhost:8970/"));
        assert!(!loopback("https://one.example"));
        assert!(!loopback("https://localhost.example"));
        // The installation's own rule.
        assert!(!loopback("http://localhost:80@evil.example.com"));
        assert!(!loopback("http://admin@localhost:8970"));
        assert!(loopback("http://127.0.0.2:8970"));
        assert!(loopback("http://one.localhost:8970"));
    }
}
