//! OAuth 2.1 for remote MCP clients (spec 006 decision 9; MCP authorization, 2025-06-18).
//!
//! - Discovery: `/.well-known/oauth-protected-resource` (RFC 9728) and
//!   `/.well-known/oauth-authorization-server` (RFC 8414).
//! - `POST /oauth/register`: dynamic registration (RFC 7591) of public clients only, rate-limited
//!   per address.
//! - `GET /oauth/authorize`: the client, the exact redirect URI and an S256 challenge are checked
//!   before anything else (an error before that point is never redirected), then the person
//!   approves on the app's consent page (`/oauth/consent`), which calls `/v1/mcp/oauth/*`.
//! - `POST /oauth/mcp/token` (the CLI's device grant owns `/oauth/token`): a single-use, 60-second code plus its PKCE verifier becomes an access
//!   token that is an ordinary API key (one hour, named `MCP: <client>`, limited to the team and to
//!   the approved scopes), so revocation, scopes, workspace and audit reuse the API-key machinery.
//!   Refresh tokens rotate on every use; presenting any spent one, or a used code, revokes the
//!   grant. Revoking the key in Settings ends the grant at its next refresh, and
//!   `POST /oauth/mcp/revoke` (RFC 7009) ends it at once.
//! - Errors are shown on our page, never redirected: only the person's Deny sends them back to
//!   a client (RFC 9700 §4.11.2).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration as StdDuration, Instant};

use axum::extract::{Query, RawQuery, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, SignedIn};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::Deps;

/// How long an authorization code lives.
const CODE_TTL: Duration = Duration::seconds(60);
/// How long an access token (an API key) lives.
const ACCESS_TTL: Duration = Duration::hours(1);
/// How long a grant may be refreshed for.
const REFRESH_TTL: Duration = Duration::days(30);
/// Registrations one address may make per hour.
const REGISTRATIONS_PER_HOUR: u32 = 20;
/// Registrations the whole installation takes per hour (a spread-out flood still stops).
const REGISTRATIONS_PER_HOUR_TOTAL: u32 = 500;
/// Addresses remembered at once; past it, new addresses wait for the hour to turn.
const ADDRESSES: usize = 10_000;

/// Registration counts per address and in total (in memory; a restart forgets them, which is fine
/// for a limit).
#[derive(Clone, Default)]
pub(crate) struct Registrations(Arc<Mutex<Counts>>);

#[derive(Default)]
pub(crate) struct Counts {
    by_address: HashMap<String, (u32, Instant)>,
    total: Option<(u32, Instant)>,
}

const HOUR: StdDuration = StdDuration::from_secs(3600);

impl Registrations {
    /// One address's own allowance: every attempt counts against it, valid or not, and nothing
    /// it sends touches anyone else's.
    fn admit_address(&self, address: &str) -> bool {
        let hour = HOUR;
        let mut c = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if c.by_address.len() >= ADDRESSES {
            c.by_address
                .retain(|_, (_, at)| now.duration_since(*at) < hour);
            if c.by_address.len() >= ADDRESSES && !c.by_address.contains_key(address) {
                return false;
            }
        }
        let entry = c.by_address.entry(address.to_owned()).or_insert((0, now));
        if now.duration_since(entry.1) >= hour {
            *entry = (0, now);
        }
        entry.0 += 1;
        entry.0 <= REGISTRATIONS_PER_HOUR
    }

    /// The installation's hourly total, taken only by a valid registration from an admitted
    /// address (so refused or malformed requests cannot use it up).
    fn admit_total(&self) -> bool {
        let mut c = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let total = c.total.get_or_insert((0, now));
        if now.duration_since(total.1) >= HOUR {
            *total = (0, now);
        }
        if total.0 >= REGISTRATIONS_PER_HOUR_TOTAL {
            return false;
        }
        total.0 += 1;
        true
    }
}

pub(crate) fn root_routes(deps: Deps) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/mcp/token", post(token))
        .route("/oauth/mcp/revoke", post(revoke_endpoint))
        .with_state(deps)
}

pub(crate) fn api_routes(deps: Deps) -> Router {
    Router::new()
        .route("/oauth/request", get(request))
        .route("/oauth/approve", post(approve))
        .with_state(deps)
}

/// The `WWW-Authenticate` value that sends an MCP client to the resource metadata.
pub(crate) fn challenge(public: &str) -> String {
    format!("Bearer resource_metadata=\"{public}/.well-known/oauth-protected-resource\"")
}

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

async fn protected_resource(State(deps): State<Deps>) -> Json<Value> {
    Json(json!({
        "resource": format!("{}/mcp", deps.public),
        "authorization_servers": [deps.public],
        "bearer_methods_supported": ["header"],
        "resource_name": "Ever One",
    }))
}

async fn metadata(State(deps): State<Deps>) -> Json<Value> {
    let p = &deps.public;
    Json(json!({
        "issuer": p,
        "authorization_endpoint": format!("{p}/oauth/authorize"),
        "token_endpoint": format!("{p}/oauth/mcp/token"),
        "revocation_endpoint": format!("{p}/oauth/mcp/revoke"),
        "registration_endpoint": format!("{p}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    }))
}

/// A redirect URI a public client may register: `https`, `http` on loopback, or a private-use
/// scheme with a dot (RFC 8252: `com.example.app:/callback`). Never a fragment.
pub(crate) fn valid_redirect(uri: &str) -> bool {
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    if url.fragment().is_some() || uri.len() > 512 {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")),
        "javascript" | "data" | "file" | "vbscript" => false,
        other => other.contains('.'),
    }
}

#[derive(Deserialize)]
struct Register {
    redirect_uris: Vec<String>,
    client_name: Option<String>,
    token_endpoint_auth_method: Option<String>,
}

fn oauth_error(status: StatusCode, error: &str, description: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "error": error, "error_description": description })),
    )
        .into_response()
}

/// Characters a name may not use to disguise itself: controls, and the invisible formatting ones
/// (bidirectional overrides, zero-width, soft hyphen).
fn plain_char(c: char) -> bool {
    !c.is_control()
        && !matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

async fn register(
    State(deps): State<Deps>,
    // The same address rule as sign-in (a forwarding header only from a trusted proxy, security
    // walkthrough T7); an IPv6 caller is its /64.
    ip: ever_one_http_api::ClientIp,
    Json(body): Json<Register>,
) -> Response {
    if !deps.registrations.admit_address(&ip.rate_key()) {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "too many registrations from this address",
        );
    }
    if body
        .token_endpoint_auth_method
        .as_deref()
        .is_some_and(|m| m != "none")
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "only public clients (token_endpoint_auth_method none) are registered",
        );
    }
    if body.redirect_uris.is_empty()
        || body.redirect_uris.len() > 5
        || !body.redirect_uris.iter().all(|u| valid_redirect(u))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "1–5 redirect URIs: https, http on loopback, or a private-use scheme",
        );
    }
    let name: String = body
        .client_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("MCP client")
        .chars()
        .filter(|c| plain_char(*c))
        .take(100)
        .collect();
    if !deps.registrations.admit_total() {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "registrations are paused for this hour; try again later",
        );
    }
    // Unused registrations and spent codes do not pile up.
    let _ = sqlx::query(
        "DELETE FROM p_mcp.codes WHERE code_hash IN (
             SELECT code_hash FROM p_mcp.codes WHERE expires_at < now() - interval '1 day' LIMIT 200)",
    )
    .execute(&deps.pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM p_mcp.clients WHERE id IN (
             SELECT c.id FROM p_mcp.clients c
              WHERE c.created_at < now() - interval '30 days'
                AND NOT EXISTS (SELECT 1 FROM p_mcp.grants g WHERE g.client_id = c.id)
              LIMIT 200)",
    )
    .execute(&deps.pool)
    .await;
    let id = format!("mcp_{}", ulid::Ulid::new().to_string().to_lowercase());
    let stored =
        sqlx::query("INSERT INTO p_mcp.clients (id, name, redirect_uris) VALUES ($1, $2, $3)")
            .bind(&id)
            .bind(&name)
            .bind(&body.redirect_uris)
            .execute(&deps.pool)
            .await;
    if stored.is_err() {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "the client could not be stored",
        );
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": id,
            "client_id_issued_at": OffsetDateTime::now_utc().unix_timestamp(),
            "client_name": name,
            "redirect_uris": body.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        })),
    )
        .into_response()
}

/// A registered client: its name and redirect URIs.
async fn client(deps: &Deps, id: &str) -> Result<Option<(String, Vec<String>)>, OneError> {
    let row = sqlx::query("SELECT name, redirect_uris FROM p_mcp.clients WHERE id = $1")
        .bind(id)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?;
    row.map(|r| -> Result<_, OneError> {
        Ok((
            r.try_get("name").map_err(pg)?,
            r.try_get("redirect_uris").map_err(pg)?,
        ))
    })
    .transpose()
}

#[derive(Deserialize)]
struct Authorize {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

fn with_params(base: &str, params: &[(&str, &str)]) -> String {
    let Ok(mut url) = url::Url::parse(base) else {
        return base.to_owned();
    };
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    url.to_string()
}

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, v);
    }
    response
}

fn valid_challenge(c: &str) -> bool {
    (43..=128).contains(&c.len())
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

async fn authorize(
    State(deps): State<Deps>,
    Query(q): Query<Authorize>,
    RawQuery(raw): RawQuery,
) -> Response {
    let refuse = |why: &str| {
        (
            StatusCode::BAD_REQUEST,
            Html(format!(
                "<!doctype html><meta charset=utf-8><title>Ever One</title>\
                 <p style=\"font-family:system-ui\">This sign-in link is not valid: {why}</p>"
            )),
        )
            .into_response()
    };
    // Until the client and its redirect URI are known, nothing is redirected anywhere.
    let (Some(client_id), Some(redirect)) = (q.client_id.as_deref(), q.redirect_uri.as_deref())
    else {
        return refuse("it names no client or redirect.");
    };
    let Ok(Some((_, uris))) = client(&deps, client_id).await else {
        return refuse("the client is not registered here.");
    };
    if !uris.iter().any(|u| u == redirect) {
        return refuse("the redirect address is not one the client registered.");
    }
    // Shown here, not redirected: anyone can register a client, so an automatic redirect to its
    // address would make this an open redirector (RFC 9700 §4.11.2).
    if q.response_type.as_deref() != Some("code") {
        return refuse("only the code flow is supported (response_type=code).");
    }
    if q.code_challenge_method.as_deref() != Some("S256")
        || !q.code_challenge.as_deref().is_some_and(valid_challenge)
    {
        return refuse("an S256 code_challenge is required.");
    }
    found(&format!("/oauth/consent?{}", raw.unwrap_or_default()))
}

#[derive(Deserialize)]
struct Request {
    client_id: String,
    redirect_uri: String,
}

/// What the consent page shows: the client's name and the team it would act in.
async fn request(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Query(q): Query<Request>,
) -> ApiResult<Json<Value>> {
    let Some((name, uris)) = client(&deps, &q.client_id).await? else {
        return Err(ApiError::not_found("no such client"));
    };
    if !uris.contains(&q.redirect_uri) {
        return Err(ApiError::not_found("no such client"));
    }
    let workspace = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let team: Option<String> = sqlx::query_scalar("SELECT name FROM one_workspaces WHERE id = $1")
        .bind(workspace.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
    // Where the code will be sent: the name is the client's own claim, the address is not.
    let destination = url::Url::parse(&q.redirect_uri)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(str::to_owned)
                .or_else(|| Some(u.scheme().to_owned()))
        })
        .unwrap_or_default();
    Ok(Json(json!({
        "client": { "id": q.client_id, "name": name, "verified": false, "destination": destination },
        "workspace": { "id": workspace.to_string(), "name": team.unwrap_or_default() },
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    scope: Option<String>,
    resource: Option<String>,
    /// The team the consent page named (it is granted, not whichever team is active by now).
    workspace: String,
    approve: bool,
}

/// The one resource these tokens are for (RFC 8707): this installation's MCP endpoint.
fn resource_ok(deps: &Deps, resource: Option<&str>) -> bool {
    resource.is_none_or(|r| r.trim_end_matches('/') == format!("{}/mcp", deps.public))
}

/// Permissions no MCP client is ever granted, whatever it asks for: `ever-auth:*` hands out the
/// person's own GitHub token, which goes to their own `0` only (spec 009 decision 7).
const NEVER_FOR_MCP: &[&str] = &["ever-auth:"];

/// Whether an MCP client may hold `scope` at all.
fn mcp_may_hold(scope: &str) -> bool {
    !NEVER_FOR_MCP.iter().any(|p| scope.starts_with(p))
}

/// What a stored grant may still carry into a key (a grant made before a scope was withheld).
fn mcp_grantable(scopes: &[String]) -> Vec<String> {
    scopes.iter().filter(|s| mcp_may_hold(s)).cloned().collect()
}

/// Requested scopes that look like permission tokens (`projects:read`) and that an MCP client may
/// hold; anything else is dropped.
fn scopes(requested: Option<&str>) -> Vec<String> {
    requested
        .unwrap_or_default()
        .split_whitespace()
        .filter(|s| {
            s.len() <= 64
                && s.split_once(':').is_some_and(|(a, b)| {
                    !a.is_empty()
                        && !b.is_empty()
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || matches!(c, b':' | b'_' | b'-'))
                })
                && mcp_may_hold(s)
        })
        .map(str::to_owned)
        .take(32)
        .collect()
}

/// The person's answer on the consent page: a code for the client, or `access_denied`.
async fn approve(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<Decision>,
) -> ApiResult<Json<Value>> {
    // Only a person in a browser grants access, never another token (a team's SSO session too:
    // it approves for its own team only).
    if !signed_in.principal.is_browser() {
        return Err(ApiError::forbidden("approve in the browser, signed in"));
    }
    let Some((name, uris)) = client(&deps, &body.client_id).await? else {
        return Err(ApiError::not_found("no such client"));
    };
    if !uris.contains(&body.redirect_uri) || !valid_challenge(&body.code_challenge) {
        return Err(ApiError::invalid("this request does not match the client"));
    }
    let state = body.state.as_deref().unwrap_or_default();
    if !body.approve {
        return Ok(Json(json!({ "redirect": with_params(
            &body.redirect_uri,
            &[("error", "access_denied"), ("state", state)],
        ) })));
    }
    if !resource_ok(&deps, body.resource.as_deref()) {
        return Err(ApiError::invalid(
            "invalid_target: these tokens are for this installation's /mcp",
        ));
    }
    let workspace: WorkspaceId = body
        .workspace
        .parse()
        .map_err(|_| ApiError::not_found("workspace"))?;
    // A member of the team the page named (under its SSO rule).
    deps.tenancy
        .effective_permissions(&signed_in.principal, workspace)
        .await?
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    // The grant's keys record the method the team requires (spec 011 D9); under a team's own SSO
    // the grant ends when this session's sign-in with it does.
    let method = deps
        .tenancy
        .satisfied_method(&signed_in.principal, workspace)
        .await?;
    let until = match method.as_deref() {
        Some(m) if m.starts_with("sso:") => {
            deps.tenancy.method_expiry(&signed_in.principal, m).await?
        }
        _ => None,
    };
    let code = ever_one_auth::tokens::generate();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_mcp.codes
             (code_hash, client_id, account_id, workspace_id, redirect_uri, challenge, scopes,
              resource, expires_at, auth_method, method_until, session_id, team_sso)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(ever_one_auth::tokens::hash(&code))
    .bind(&body.client_id)
    .bind(signed_in.account.to_string())
    .bind(workspace.to_string())
    .bind(&body.redirect_uri)
    .bind(&body.code_challenge)
    .bind(scopes(body.scope.as_deref()))
    .bind(&body.resource)
    .bind(OffsetDateTime::now_utc() + CODE_TTL)
    .bind(&method)
    .bind(until)
    .bind(signed_in.principal.session().map(|s| s.to_string()))
    .bind(signed_in.principal.team_sso())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&signed_in.principal, "mcp.client_approved")
            .target(format!("mcp-client:{}", body.client_id))
            .data(json!({ "client": name, "workspace": workspace.to_string() })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(json!({ "redirect": with_params(
        &body.redirect_uri,
        &[("code", &code), ("state", state)],
    ) })))
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

struct Grant {
    id: String,
    client_id: String,
    client_name: String,
    account: AccountId,
    workspace: WorkspaceId,
    scopes: Vec<String>,
    access_key: Option<String>,
    /// The sign-in method its approval satisfied (spec 011 D9).
    auth_method: Option<String>,
    /// A grant approved under a team's SSO ends with that sign-in.
    until: Option<OffsetDateTime>,
    /// Approved from a team's SSO session: its keys are marked so (spec 011 T-b).
    team_sso: bool,
}

async fn token(State(deps): State<Deps>, Form(form): Form<TokenForm>) -> Response {
    let result = match form.grant_type.as_str() {
        "authorization_code" => exchange(&deps, &form).await,
        "refresh_token" => refresh(&deps, &form).await,
        _ => Err((
            "unsupported_grant_type",
            "use authorization_code or refresh_token",
        )),
    };
    match result {
        Ok(body) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(body),
        )
            .into_response(),
        Err((error, description)) => oauth_error(StatusCode::BAD_REQUEST, error, description),
    }
}

type Refusal = (&'static str, &'static str);

/// A code approved under a team's SSO is exchanged only while the approving sign-in still holds
/// (spec 011 D9): an identity unlinked, or a provider removed, in between mints nothing.
async fn approval_holds(deps: &Deps, row: &sqlx::postgres::PgRow) -> bool {
    let method: Option<String> = row.try_get("auth_method").unwrap_or_default();
    let Some(method) = method.filter(|m| m.starts_with("sso:")) else {
        return true;
    };
    let session: Option<String> = row.try_get("session_id").unwrap_or_default();
    match session.and_then(|s| s.parse().ok()) {
        Some(session) => deps
            .tenancy
            .session_satisfies(session, &method)
            .await
            .unwrap_or(false),
        None => false,
    }
}

async fn exchange(deps: &Deps, form: &TokenForm) -> Result<Value, Refusal> {
    let invalid = (
        "invalid_grant",
        "the code is unknown, used, expired or mismatched",
    );
    let (Some(code), Some(verifier), Some(client_id), Some(redirect)) = (
        form.code.as_deref(),
        form.code_verifier.as_deref(),
        form.client_id.as_deref(),
        form.redirect_uri.as_deref(),
    ) else {
        return Err((
            "invalid_request",
            "code, code_verifier, client_id and redirect_uri are required",
        ));
    };
    if !resource_ok(deps, form.resource.as_deref()) {
        return Err((
            "invalid_target",
            "these tokens are for this installation's /mcp",
        ));
    }
    let code_hash = ever_one_auth::tokens::hash(code);
    let row = sqlx::query(
        "SELECT client_id, account_id, workspace_id, redirect_uri, challenge, scopes,
                auth_method, method_until, session_id, team_sso,
                used_at IS NOT NULL AS used, expires_at <= now() AS expired
           FROM p_mcp.codes WHERE code_hash = $1",
    )
    .bind(&code_hash)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|_| ("server_error", "try again"))?
    .ok_or(invalid)?;
    if row.try_get::<bool, _>("used").unwrap_or(true) {
        replayed(deps, &code_hash).await;
        return Err(invalid);
    }
    if row.try_get::<bool, _>("expired").unwrap_or(true) {
        return Err(invalid);
    }
    let text = |k: &str| row.try_get::<String, _>(k).unwrap_or_default();
    let challenge = ever_one_auth::tokens::pkce_challenge(verifier);
    let parsed = (
        text("account_id").parse::<AccountId>(),
        text("workspace_id").parse::<WorkspaceId>(),
    );
    let name = client(deps, client_id).await.ok().flatten().map(|(n, _)| n);
    let (true, true, (Ok(account), Ok(workspace)), Some(name)) = (
        text("client_id") == client_id && text("redirect_uri") == redirect,
        ever_one_auth::tokens::constant_time_eq(&challenge, &text("challenge")),
        parsed,
        name,
    ) else {
        // One attempt per code: a wrong verifier or a mismatch spends it.
        let _ = sqlx::query(
            "UPDATE p_mcp.codes SET used_at = now() WHERE code_hash = $1 AND used_at IS NULL",
        )
        .bind(&code_hash)
        .execute(&deps.pool)
        .await;
        return Err(invalid);
    };
    if !approval_holds(deps, &row).await {
        let _ = sqlx::query(
            "UPDATE p_mcp.codes SET used_at = now() WHERE code_hash = $1 AND used_at IS NULL",
        )
        .bind(&code_hash)
        .execute(&deps.pool)
        .await;
        return Err(invalid);
    }
    let grant = Grant {
        id: format!("mcg_{}", ulid::Ulid::new().to_string().to_lowercase()),
        client_id: client_id.to_owned(),
        client_name: name,
        account,
        workspace,
        scopes: row.try_get("scopes").unwrap_or_default(),
        access_key: None,
        auth_method: row.try_get("auth_method").unwrap_or_default(),
        until: row.try_get("method_until").unwrap_or_default(),
        team_sso: row.try_get("team_sso").unwrap_or(true),
    };
    match issue(deps, &grant, Issue::Code(&code_hash)).await {
        Err(refusal) if refusal == CODE_RACED => {
            // Another exchange of this code got there first (it committed while this one waited
            // on the row): the code was replayed.
            replayed(deps, &code_hash).await;
            Err(invalid)
        }
        other => other,
    }
}

/// A used code came back: whatever it issued is revoked (OAuth 2.1 §4.1.3).
async fn replayed(deps: &Deps, code_hash: &str) {
    let issued: Option<Option<String>> =
        sqlx::query_scalar("SELECT grant_id FROM p_mcp.codes WHERE code_hash = $1")
            .bind(code_hash)
            .fetch_optional(&deps.pool)
            .await
            .unwrap_or(None);
    if let Some(Some(grant)) = issued {
        revoke_grant(deps, &grant).await;
    }
}

const CODE_RACED: Refusal = ("invalid_grant", "the code was already used");

async fn refresh(deps: &Deps, form: &TokenForm) -> Result<Value, Refusal> {
    let invalid = (
        "invalid_grant",
        "the refresh token is unknown, used or expired",
    );
    let (Some(presented), Some(client_id)) =
        (form.refresh_token.as_deref(), form.client_id.as_deref())
    else {
        return Err((
            "invalid_request",
            "refresh_token and client_id are required",
        ));
    };
    let hashed = ever_one_auth::tokens::hash(presented);
    // Any spent refresh token coming back means a copy was kept: the whole grant ends.
    let spent: Option<String> =
        sqlx::query_scalar("SELECT grant_id FROM p_mcp.spent WHERE refresh_hash = $1")
            .bind(&hashed)
            .fetch_optional(&deps.pool)
            .await
            .map_err(|_| ("server_error", "try again"))?;
    if let Some(grant) = spent {
        revoke_grant(deps, &grant).await;
        return Err(invalid);
    }
    let row = sqlx::query(
        "SELECT g.id, g.client_id, c.name, g.account_id, g.workspace_id, g.scopes,
                g.auth_method, g.team_sso, g.access_key_id, (k.revoked_at IS NOT NULL) AS key_revoked
           FROM p_mcp.grants g
           JOIN p_mcp.clients c ON c.id = g.client_id
           LEFT JOIN one_api_keys k ON k.id = g.access_key_id
          WHERE g.refresh_hash = $1 AND g.revoked_at IS NULL AND g.expires_at > now()",
    )
    .bind(&hashed)
    .fetch_optional(&deps.pool)
    .await
    .map_err(|_| ("server_error", "try again"))?
    .ok_or(invalid)?;
    let text = |k: &str| row.try_get::<String, _>(k).unwrap_or_default();
    let (Ok(account), Ok(workspace)) = (
        text("account_id").parse::<AccountId>(),
        text("workspace_id").parse::<WorkspaceId>(),
    ) else {
        return Err(invalid);
    };
    let grant = Grant {
        id: text("id"),
        client_id: text("client_id"),
        client_name: text("name"),
        account,
        workspace,
        scopes: row.try_get("scopes").unwrap_or_default(),
        access_key: row.try_get("access_key_id").ok(),
        auth_method: row.try_get("auth_method").unwrap_or_default(),
        // The grant row's own `expires_at` already carries the limit.
        until: None,
        team_sso: row.try_get("team_sso").unwrap_or(true),
    };
    // The person revoked this client's key in Settings: the grant ends with it (rotation swaps
    // the key in the same transaction, so only an outside revocation lands here).
    if row.try_get::<bool, _>("key_revoked").unwrap_or(false) {
        revoke_grant(deps, &grant.id).await;
        return Err(invalid);
    }
    if grant.client_id != client_id {
        return Err(invalid);
    }
    issue(deps, &grant, Issue::Refresh(&hashed)).await
}

/// What a grant's tokens are minted from.
#[derive(Clone, Copy)]
enum Issue<'a> {
    /// A code (its hash): marked used, with the grant it issued, in the same transaction.
    Code(&'a str),
    /// Rotation of the refresh token with this hash.
    Refresh(&'a str),
}

/// Ends a grant and its current key (the key read in the same statement, so a concurrent
/// rotation cannot leave the newest key alive).
async fn revoke_grant(deps: &Deps, grant: &str) {
    let ended = sqlx::query(
        "UPDATE p_mcp.grants SET revoked_at = now() WHERE id = $1
         RETURNING account_id, access_key_id",
    )
    .bind(grant)
    .fetch_optional(&deps.pool)
    .await;
    let Ok(Some(row)) = ended else { return };
    let account: Option<AccountId> = row
        .try_get::<String, _>("account_id")
        .ok()
        .and_then(|a| a.parse().ok());
    let key: Option<String> = row.try_get("access_key_id").ok().flatten();
    if let (Some(account), Some(key), Ok(mut conn)) = (account, key, deps.pool.acquire().await) {
        let _ = ever_one_auth::api_keys::revoke(&mut conn, account, &key).await;
    }
}

#[derive(Deserialize)]
struct RevokeForm {
    token: String,
}

/// `POST /oauth/mcp/revoke` (RFC 7009): a refresh token or an access token ends its grant. The
/// answer is the same whatever the token was, so it says nothing about which tokens exist.
async fn revoke_endpoint(State(deps): State<Deps>, Form(form): Form<RevokeForm>) -> StatusCode {
    let hashed = ever_one_auth::tokens::hash(&form.token);
    // An access token is an API key, `one_<prefix>_<secret>`: its prefix finds the row.
    let prefix = form
        .token
        .strip_prefix("one_")
        .and_then(|rest| rest.split_once('_'))
        .map_or("", |(prefix, _)| prefix);
    let grant: Option<String> = sqlx::query_scalar(
        "SELECT g.id FROM p_mcp.grants g
          WHERE g.revoked_at IS NULL
            AND (g.refresh_hash = $1
                 OR g.access_key_id IN (
                     SELECT k.id FROM one_api_keys k WHERE k.prefix = $2 AND k.key_hash = $1))
          LIMIT 1",
    )
    .bind(&hashed)
    .bind(prefix)
    .fetch_optional(&deps.pool)
    .await
    .unwrap_or(None);
    if let Some(grant) = grant {
        revoke_grant(&deps, &grant).await;
    }
    StatusCode::OK
}

/// Mints the access key and the next refresh token for a grant (new from a code, or rotating a
/// refresh token).
#[allow(
    clippy::too_many_lines,
    reason = "one transaction: the grant check, the key, the refresh token and the audit row"
)]
async fn issue(deps: &Deps, grant: &Grant, from: Issue<'_>) -> Result<Value, Refusal> {
    let fail = ("server_error", "try again");
    let mut tx = deps.pool.begin().await.map_err(|_| fail)?;
    if let Issue::Code(code_hash) = from {
        // The row lock orders concurrent exchanges: the loser sees the winner's grant.
        let marked = sqlx::query(
            "UPDATE p_mcp.codes SET used_at = now(), grant_id = $2
              WHERE code_hash = $1 AND used_at IS NULL",
        )
        .bind(code_hash)
        .bind(&grant.id)
        .execute(&mut *tx)
        .await
        .map_err(|_| fail)?;
        if marked.rows_affected() != 1 {
            return Err(CODE_RACED);
        }
    }
    // Never more than the grant: one whose every scope is now withheld must not become an
    // unscoped key (the member's full permissions).
    let scopes = mcp_grantable(&grant.scopes);
    if scopes.is_empty() && !grant.scopes.is_empty() {
        return Err((
            "invalid_grant",
            "this grant no longer carries any access; authorize again",
        ));
    }
    let key = ever_one_auth::api_keys::issue(
        &mut tx,
        grant.account,
        grant.workspace,
        &format!(
            "{}{}",
            ever_one_auth::api_keys::MCP_NAME_PREFIX,
            grant.client_name
        ),
        &scopes,
        Some(OffsetDateTime::now_utc() + ACCESS_TTL),
        grant.auth_method.as_deref(),
    )
    .await
    .map_err(|_| fail)?;
    if grant.team_sso {
        ever_one_auth::api_keys::mark_team_sso(&mut tx, &key.id)
            .await
            .map_err(|_| fail)?;
    }
    let refresh = ever_one_auth::tokens::generate();
    let refresh_hash = ever_one_auth::tokens::hash(&refresh);
    let saved = match from {
        Issue::Code(_) => sqlx::query(
            "INSERT INTO p_mcp.grants
                 (id, client_id, account_id, workspace_id, scopes, refresh_hash, access_key_id,
                  expires_at, auth_method, team_sso)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(&grant.id)
        .bind(&grant.client_id)
        .bind(grant.account.to_string())
        .bind(grant.workspace.to_string())
        .bind(&grant.scopes)
        .bind(&refresh_hash)
        .bind(&key.id)
        .bind(
            grant
                .until
                .map_or(OffsetDateTime::now_utc() + REFRESH_TTL, |until| {
                    until.min(OffsetDateTime::now_utc() + REFRESH_TTL)
                }),
        )
        .bind(&grant.auth_method)
        .bind(grant.team_sso)
        .execute(&mut *tx)
        .await
        .map(|r| r.rows_affected()),
        Issue::Refresh(old) => {
            let rotated = sqlx::query(
                "UPDATE p_mcp.grants SET refresh_hash = $2, previous_refresh_hash = $3,
                     access_key_id = $4, refreshed_at = now()
                 WHERE id = $1 AND refresh_hash = $3 AND revoked_at IS NULL",
            )
            .bind(&grant.id)
            .bind(&refresh_hash)
            .bind(old)
            .bind(&key.id)
            .execute(&mut *tx)
            .await
            .map(|r| r.rows_affected());
            if matches!(rotated, Ok(1)) {
                sqlx::query(
                    "INSERT INTO p_mcp.spent (refresh_hash, grant_id) VALUES ($1, $2)
                     ON CONFLICT DO NOTHING",
                )
                .bind(old)
                .bind(&grant.id)
                .execute(&mut *tx)
                .await
                .map_err(|_| fail)?;
            }
            rotated
        }
    };
    // A concurrent refresh already rotated it (the grant row's lock made this one wait): this one
    // loses, and nothing is committed or revoked.
    if saved.map_err(|_| fail)? != 1 {
        return Err(("invalid_grant", "the refresh token was already used"));
    }
    // Only the winning rotation retires the old key. Finding it already revoked means someone
    // revoked it outside (Settings) after the refresh read it: the grant ends with it.
    if let Some(old) = &grant.access_key {
        let still_live = ever_one_auth::api_keys::revoke(&mut tx, grant.account, old)
            .await
            .map_err(|_| fail)?;
        if !still_live {
            drop(tx);
            revoke_grant(deps, &grant.id).await;
            return Err((
                "invalid_grant",
                "the refresh token is unknown, used or expired",
            ));
        }
    }
    tx.commit().await.map_err(|_| fail)?;
    Ok(json!({
        "access_token": key.key,
        "token_type": "Bearer",
        "expires_in": ACCESS_TTL.whole_seconds(),
        "refresh_token": refresh,
        "scope": grant.scopes.join(" "),
    }))
}

#[cfg(test)]
mod tests {
    #[test]
    fn redirects_scopes_and_challenges() {
        assert!(super::valid_redirect(
            "https://claude.ai/api/mcp/auth_callback"
        ));
        assert!(super::valid_redirect("http://127.0.0.1:33418/callback"));
        assert!(super::valid_redirect("com.example.app:/oauth"));
        assert!(
            !super::valid_redirect("http://evil.example/cb"),
            "plain http off loopback"
        );
        assert!(!super::valid_redirect("javascript:alert(1)"));
        assert!(!super::valid_redirect("https://x.example/cb#frag"));
        assert!(
            !super::valid_redirect("myapp:/cb"),
            "a private-use scheme needs a dot"
        );
        assert_eq!(
            super::scopes(Some("projects:read openid teams:invite x")),
            ["projects:read", "teams:invite"]
        );
        // The person's GitHub token is never an MCP client's to ask for.
        assert_eq!(
            super::scopes(Some("ever-auth:use projects:read")),
            ["projects:read"]
        );
        assert_eq!(
            super::mcp_grantable(&["ever-auth:use".into(), "logs:read".into()]),
            ["logs:read"]
        );
        assert!(super::valid_challenge(&"a".repeat(43)));
        assert!(!super::valid_challenge("short"));
    }
}
