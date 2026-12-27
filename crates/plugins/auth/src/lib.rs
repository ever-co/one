//! `auth` — the sign-in surface: `/v1/auth/*`.
//!
//! - **Email link** (core, always on): `POST /email` queues a one-shot link (15 minutes). The
//!   verify page previews the address (`POST /verify/preview`) and consumes the link
//!   (`POST /verify`) only when the person clicks "Continue" — so neither a prefetching mail
//!   scanner nor a link planted by an attacker signs anyone in by itself.
//! - **Identity providers** (GitHub, Google, LinkedIn, Facebook, OIDC): whatever `login-*` plugins
//!   registered into [`IdentityProviders`]. `GET /oauth/{id}/start` → provider → `GET
//!   /oauth/{id}/callback`. A verified provider email links to the account owning that email.
//! - `GET /me`, `POST /sign-out`, `GET /providers` (the sign-in buttons, and the deployment's Terms
//!   and Privacy Policy addresses when it names them).
//!
//! First sign-in creates the account and its personal workspace in one transaction.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod legal;
mod mail;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::header::{LOCATION, SET_COOKIE, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_auth::{accounts, cookies, identities, login, oauth_state, rate, sessions, tokens};
use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_http_api::{
    ApiError, ApiResult, ClientIp, CurrentPrincipal, HttpSurface, PublicUrl, SignedIn,
};
use ever_one_identity_provider_api::{ExternalIdentity, IdentityProviders};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_tenancy::{TenancyAuthorizer, workspaces};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("auth"),
    name: "Sign-in",
    version: "0.1.0",
    description: "Email links and identity providers; sessions; who am I.",
    capabilities: &[
        Capability::PluginRoute,
        Capability::Page,
        Capability::JobsEnqueue,
        Capability::RealtimeTopic,
        Capability::ScheduleCron,
    ],
    permissions: &[],
    outbound_hosts: &[],
    env: &[legal::TERMS_URL, legal::PRIVACY_URL],
    storage: &[],
};

const PRUNE_JOB: &str = "auth.prune";

/// Hourly: expired sign-in links, OAuth states and old rate-limit windows go away.
struct Prune(PgPool);

#[async_trait]
impl ever_one_plugin_api::JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE_JOB
    }

    async fn run(&self, _payload: serde_json::Value) -> ever_one_plugin_api::JobOutcome {
        let now = OffsetDateTime::now_utc();
        let result = async {
            let mut conn = self.0.acquire().await.map_err(|e| e.to_string())?;
            login::prune(&mut conn, now)
                .await
                .map_err(|e| e.to_string())?;
            rate::prune(&mut conn).await.map_err(|e| e.to_string())?;
            Ok::<_, String>(())
        }
        .await;
        match result {
            Ok(()) => ever_one_plugin_api::JobOutcome::Done,
            Err(e) => ever_one_plugin_api::JobOutcome::Retry(e),
        }
    }
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    providers: IdentityProviders,
    tenancy: TenancyAuthorizer,
    public_url: PublicUrl,
    /// Seals queued mail (it carries links that sign people in).
    sealer: std::sync::Arc<ever_one_crypto::Sealer>,
    legal: legal::LegalLinks,
}

/// The plugin.
#[derive(Default)]
pub struct AuthPlugin {
    deps: OnceLock<Deps>,
}

impl AuthPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AuthPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Sign-in: accounts, emails, identities, sessions, links, OAuth state, rate limits and the personal workspace (spec 010).
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[
            ever_one_plugin_api::CoreAccess::Identity,
            ever_one_plugin_api::CoreAccess::Directory,
        ]
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        if let Some(previews) = r.get::<ever_one_mail_api::MailPreviews>() {
            previews.register(
                "auth.sign-in",
                Arc::new(|| {
                    mail::sign_in(
                        "ada@example.com",
                        "http://localhost:8970/auth/verify?token=preview",
                    )
                }),
            );
        }
        let _ = self.deps.set(Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            providers: r.get::<IdentityProviders>().unwrap_or_default(),
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            public_url: r
                .get::<PublicUrl>()
                .unwrap_or_else(|| PublicUrl("http://localhost:8970".into())),
            sealer: r.require::<std::sync::Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
            legal: legal::LegalLinks::from_settings(cx.config(), |name| {
                ever_one_plugin_api::env::var(&crate::MANIFEST, name).ok()
            })?,
        });
        Ok(())
    }

    fn job_handlers(&self) -> Vec<std::sync::Arc<dyn ever_one_plugin_api::JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![std::sync::Arc::new(Prune(d.pool.clone()))
                    as std::sync::Arc<dyn ever_one_plugin_api::JobHandler>]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<ever_one_plugin_api::Schedule> {
        vec![ever_one_plugin_api::Schedule {
            kind: PRUNE_JOB,
            every: std::time::Duration::from_hours(1),
            payload: serde_json::json!({}),
        }]
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/sign-in")?,
            registrar.page("/auth/verify")?,
            registrar.topic("user:")?,
        ])
    }
}

impl HttpSurface for AuthPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/providers", get(providers))
            .route("/email", post(request_link))
            .route("/verify", post(verify))
            .route("/verify/preview", post(verify_preview))
            .route("/oauth/{provider}/start", get(oauth_start))
            .route("/oauth/{provider}/callback", get(oauth_callback))
            .route("/me", get(me))
            .route("/sign-out", post(sign_out))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [ever_one_http_api::TopicRule] {
        &[ever_one_http_api::TopicRule {
            prefix: "user:",
            access: ever_one_http_api::TopicAccess::OwnAccount,
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[("session.revoked", &["session_id"])]
    }
}

fn db(e: impl std::fmt::Display) -> ApiError {
    ApiError::from(OneError::Upstream {
        service: "postgres".into(),
        message: e.to_string(),
    })
}

// ── providers ───────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ProviderView {
    id: String,
    label: String,
}

#[derive(Serialize)]
struct ProvidersView {
    email: bool,
    providers: Vec<ProviderView>,
    #[serde(flatten)]
    legal: legal::LegalLinks,
}

async fn providers(State(deps): State<Deps>) -> Json<ProvidersView> {
    Json(ProvidersView {
        email: true,
        providers: deps
            .providers
            .list()
            .into_iter()
            .map(|(id, label)| ProviderView { id, label })
            .collect(),
        legal: deps.legal,
    })
}

// ── email link ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct LinkRequest {
    email: String,
    redirect: Option<String>,
}

async fn request_link(
    State(deps): State<Deps>,
    ip: ClientIp,
    Json(body): Json<LinkRequest>,
) -> ApiResult<StatusCode> {
    let email = ever_one_auth::normalise_email(&body.email)
        .ok_or_else(|| ApiError::invalid("enter a valid email address"))?;
    let now = OffsetDateTime::now_utc();
    let mut tx = deps.pool.begin().await.map_err(db)?;
    let per_email = rate::hit(&mut tx, &format!("link:email:{email}"), 3600, 5, now)
        .await
        .map_err(db)?;
    let per_ip = rate::hit(
        &mut tx,
        &format!("link:ip:{}", ip.rate_key()),
        3600,
        30,
        now,
    )
    .await
    .map_err(db)?;
    if !per_email || !per_ip {
        tx.commit().await.map_err(db)?;
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_throttled",
            method = "email", email_limited = !per_email, ip_limited = !per_ip, %ip);
        return Err(ApiError::too_many(
            "too many sign-in links requested; try again later",
        ));
    }
    let redirect = login::safe_redirect(body.redirect.as_deref());
    let token = login::issue(&mut tx, &email, redirect.as_deref(), now)
        .await
        .map_err(db)?;
    let link = deps.public_url.join(&format!("/auth/verify?token={token}"));
    let message = mail::sign_in(&email, &link);
    let job = message.sealed_job(&deps.sealer)?;
    ever_one_db::enqueue_job(&mut tx, &job).await.map_err(db)?;
    tx.commit().await.map_err(db)?;
    // Same answer whether or not the address has an account: no enumeration.
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
struct VerifyRequest {
    token: String,
}

#[derive(Serialize)]
struct Landed {
    redirect: String,
    new_account: bool,
}

async fn verify(
    State(deps): State<Deps>,
    ip: ClientIp,
    headers: HeaderMap,
    Json(body): Json<VerifyRequest>,
) -> ApiResult<Response> {
    let now = OffsetDateTime::now_utc();
    let mut tx = deps.pool.begin().await.map_err(db)?;
    let Some(proven) = login::consume(&mut tx, body.token.trim(), now)
        .await
        .map_err(db)?
    else {
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_failed",
            method = "email", reason = "invalid_link", %ip);
        return Err(ApiError::invalid(
            "this sign-in link is invalid, expired or already used — request a new one",
        ));
    };
    let (account, created) = accounts::find_or_create_by_email(&mut tx, &proven.email, None, None)
        .await
        .map_err(db)?;
    let new_account = created == accounts::Created::New;
    let workspace = ensure_personal_workspace(&mut tx, account, &proven.email).await?;
    let session = sessions::create(
        &mut tx,
        account,
        Some(workspace),
        sessions::Kind::account_wide("email"),
        headers.get(USER_AGENT).and_then(|v| v.to_str().ok()),
        ip.address().as_deref(),
        now,
    )
    .await
    .map_err(db)?;
    if new_account {
        audit_signup(&mut tx, account, workspace, "email").await?;
    }
    tx.commit().await.map_err(db)?;
    tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in", method = "email",
        %account, new_account, %ip);
    let redirect = proven.redirect.unwrap_or_else(|| "/".into());
    let mut response = Json(Landed {
        redirect,
        new_account,
    })
    .into_response();
    set_session_cookies(
        &mut response,
        &session,
        deps.public_url.0.starts_with("https://"),
    );
    Ok(response)
}

#[derive(Serialize)]
struct Preview {
    email: String,
}

/// The address a link would sign in, without using it up.
async fn verify_preview(
    State(deps): State<Deps>,
    Json(body): Json<VerifyRequest>,
) -> ApiResult<Json<Preview>> {
    let mut conn = deps.pool.acquire().await.map_err(db)?;
    login::peek(&mut conn, body.token.trim(), OffsetDateTime::now_utc())
        .await
        .map_err(db)?
        .map(|email| Json(Preview { email }))
        .ok_or_else(|| {
            ApiError::invalid(
                "this sign-in link is invalid, expired or already used — request a new one",
            )
        })
}

async fn ensure_personal_workspace(
    tx: &mut sqlx::PgConnection,
    account: AccountId,
    email: &str,
) -> ApiResult<WorkspaceId> {
    if let Some(id) = workspaces::personal_of(tx, account).await.map_err(db)? {
        return Ok(id);
    }
    let local = email.split('@').next().unwrap_or("personal");
    workspaces::create(tx, account, &format!("{local}'s workspace"), true)
        .await
        .map_err(db)
}

async fn audit_signup(
    tx: &mut sqlx::PgConnection,
    account: AccountId,
    workspace: WorkspaceId,
    method: &str,
) -> ApiResult<()> {
    let principal = Principal::System;
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&principal, "auth.account_created")
            .in_workspace(workspace)
            .target(format!("account:{account}"))
            .data(serde_json::json!({ "method": method })),
    )
    .await
    .map_err(db)?;
    Ok(())
}

fn set_session_cookies(response: &mut Response, session: &sessions::NewSession, secure: bool) {
    for value in [
        cookies::session(&session.token, session.expires_at, secure),
        cookies::csrf(&session.csrf, session.expires_at, secure),
    ] {
        if let Ok(v) = HeaderValue::from_str(&value) {
            response.headers_mut().append(SET_COOKIE, v);
        }
    }
}

// ── OAuth / OIDC ────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct StartQuery {
    redirect: Option<String>,
    /// `1` = link this provider to the signed-in account instead of signing in.
    link: Option<String>,
}

fn redirect_uri(deps: &Deps, provider: &str) -> String {
    deps.public_url
        .join(&format!("/v1/auth/oauth/{provider}/callback"))
}

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, v);
    }
    response
}

/// Where the flow cookie lives (sent back only to the callback).
const FLOW_PATH: &str = "/v1/auth/oauth";

async fn oauth_start(
    State(deps): State<Deps>,
    Path(provider_id): Path<String>,
    CurrentPrincipal(principal): CurrentPrincipal,
    ip: ClientIp,
    Query(query): Query<StartQuery>,
) -> ApiResult<Response> {
    let provider = deps
        .providers
        .get(&provider_id)
        .ok_or_else(|| ApiError::not_found("no such sign-in provider"))?;
    let link_account = if query.link.as_deref() == Some("1") {
        Some(principal.account().ok_or_else(ApiError::unauthenticated)?)
    } else {
        None
    };
    let mut conn = deps.pool.acquire().await.map_err(db)?;
    if !rate::hit(
        &mut conn,
        &format!("oauth:ip:{}", ip.rate_key()),
        3600,
        60,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?
    {
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_throttled",
            method = %provider_id, %ip);
        return Err(ApiError::too_many(
            "too many sign-in attempts; try again later",
        ));
    }
    let (state, verifier) = oauth_state::put(
        &mut conn,
        &provider_id,
        login::safe_redirect(query.redirect.as_deref()).as_deref(),
        link_account,
        OffsetDateTime::now_utc(),
    )
    .await
    .map_err(db)?;
    let url = provider.authorize_url(
        &state,
        &tokens::pkce_challenge(&verifier),
        &redirect_uri(&deps, &provider_id),
    );
    let mut response = found(&url);
    if let Ok(v) = HeaderValue::from_str(&cookies::flow(
        &state,
        FLOW_PATH,
        deps.public_url.0.starts_with("https://"),
    )) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    Ok(response)
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn oauth_callback(
    State(deps): State<Deps>,
    Path(provider_id): Path<String>,
    CurrentPrincipal(principal): CurrentPrincipal,
    ip: ClientIp,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let finished = oauth_finish(&deps, &provider_id, &principal, &headers, ip, query).await;
    let mut response = match finished {
        Ok(response) => response,
        Err(refused) => {
            // The path segment is the caller's to write: only a configured provider is named.
            let method = if deps.providers.get(&provider_id).is_some() {
                provider_id.as_str()
            } else {
                "unknown"
            };
            tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_failed",
                method, reason = refused.reason, %ip);
            found(&format!("/sign-in?error={}", url_escape(&refused.message)))
        }
    };
    if let Ok(v) = HeaderValue::from_str(&cookies::clear_flow(FLOW_PATH)) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    response
}

/// Why a provider sign-in did not finish: a fixed code for the security log, and what the
/// person is told on the sign-in page. Neither carries an email address or text from the request:
/// the message travels in a URL, and the reason in the log.
#[derive(Debug)]
struct Refused {
    reason: &'static str,
    message: String,
}

impl Refused {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

/// Logs the real failure and tells the person something safe.
fn failed(e: impl std::fmt::Display) -> Refused {
    tracing::warn!(error = %e, "sign-in callback failed");
    Refused::new("internal", "sign-in failed — please try again")
}

fn url_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            b' ' => "+".to_owned(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[allow(
    clippy::too_many_lines,
    reason = "one callback: browser binding, state, exchange, then link (with its proof) or sign in"
)]
async fn oauth_finish(
    deps: &Deps,
    provider_id: &str,
    principal: &Principal,
    headers: &HeaderMap,
    ip: ClientIp,
    query: CallbackQuery,
) -> Result<Response, Refused> {
    if query.error.is_some() {
        // Whatever the provider (or whoever wrote this URL) said is neither shown nor logged.
        return Err(Refused::new(
            "provider_declined",
            "the provider did not approve the sign-in — please try again",
        ));
    }
    let (Some(code), Some(state)) = (query.code, query.state) else {
        return Err(Refused::new(
            "incomplete_response",
            "the sign-in response was incomplete",
        ));
    };
    // Login CSRF: the flow must finish in the browser that started it.
    let bound =
        cookies::read(headers, cookies::FLOW).is_some_and(|c| tokens::constant_time_eq(&c, &state));
    if !bound {
        return Err(Refused::new(
            "other_browser",
            "start signing in again from this browser",
        ));
    }
    let now = OffsetDateTime::now_utc();
    let mut conn = deps.pool.acquire().await.map_err(failed)?;
    let taken = oauth_state::take(&mut conn, &state, now)
        .await
        .map_err(failed)?
        .filter(|t| t.provider == provider_id)
        .ok_or_else(|| {
            Refused::new(
                "expired_state",
                "this sign-in attempt expired — please try again",
            )
        })?;
    drop(conn);
    let provider = deps.providers.get(provider_id).ok_or_else(|| {
        Refused::new(
            "unknown_provider",
            "that sign-in provider is no longer configured",
        )
    })?;
    let identity = provider
        .exchange(&code, &taken.verifier, &redirect_uri(deps, provider_id))
        .await
        .map_err(failed)?;

    let mut tx = deps.pool.begin().await.map_err(failed)?;
    if let Some(account) = taken.link_account {
        // Linking adds a way into `account`: only that account's own account-wide session may
        // finish it (a team's SSO session reaches that team only, spec 011 I4).
        let Principal::Account {
            account: own,
            session,
        } = principal
        else {
            return Err(Refused::new(
                "link_other_account",
                "sign in to the account you are linking, then try again",
            ));
        };
        if *own != account {
            return Err(Refused::new(
                "link_other_account",
                "sign in to the account you are linking, then try again",
            ));
        }
        // The session has now proved this provider too: a team that requires it admits the
        // session without signing in again (spec 011 D6).
        sessions::add_proof(&mut tx, *session, provider_id, now + sessions::SESSION_TTL)
            .await
            .map_err(failed)?;
        identities::link(
            &mut tx,
            account,
            &identity.provider,
            &identity.subject,
            identity.email.as_deref(),
            identity.username.as_deref(),
        )
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "identity_linked",
            method = %provider_id, %account, %ip);
        return Ok(found(&taken.redirect.unwrap_or_else(|| "/account".into())));
    }

    let account = resolve_account(&mut tx, &identity).await?;
    let email = accounts::get(&mut tx, account)
        .await
        .map_err(failed)?
        .map(|a| a.email)
        .unwrap_or_default();
    let workspace = ensure_personal_workspace(&mut tx, account, &email)
        .await
        .map_err(|e| failed(e.detail))?;
    let session = sessions::create(
        &mut tx,
        account,
        Some(workspace),
        sessions::Kind::account_wide(provider_id),
        headers.get(USER_AGENT).and_then(|v| v.to_str().ok()),
        ip.address().as_deref(),
        now,
    )
    .await
    .map_err(failed)?;
    tx.commit().await.map_err(failed)?;
    tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in",
        method = %provider_id, %account, %ip);

    let mut response = found(&taken.redirect.unwrap_or_else(|| "/".into()));
    set_session_cookies(
        &mut response,
        &session,
        deps.public_url.0.starts_with("https://"),
    );
    Ok(response)
}

/// Finds the account for an external identity: by the linked identity first, then by a
/// **verified** email (linking it), else creates one. An unverified provider email never links to
/// an existing account — that would hand the account to whoever controls the provider profile.
async fn resolve_account(
    tx: &mut sqlx::PgConnection,
    identity: &ExternalIdentity,
) -> Result<AccountId, Refused> {
    if let Some(account) = identities::find(tx, &identity.provider, &identity.subject)
        .await
        .map_err(failed)?
    {
        accounts::backfill_profile(
            tx,
            account,
            identity.name.as_deref(),
            identity.avatar_url.as_deref(),
        )
        .await
        .map_err(failed)?;
        return Ok(account);
    }
    // An address the provider only implies is verified (Facebook) signs no one in and starts no
    // account. Joining an existing account would hand it to whoever holds the profile (S3), and
    // starting one would let them hold the address before its owner signs up. The answer is the
    // same whether or not the address has an account, and names neither.
    if !identity.email_claimed {
        return Err(Refused::new(
            "email_not_claimed",
            format!(
                "to use {0}, sign in with an email link first, then connect {0} from your \
                 account settings",
                identity.provider
            ),
        ));
    }
    let email = identity
        .email
        .as_deref()
        .filter(|_| identity.email_verified)
        .and_then(ever_one_auth::normalise_email)
        .ok_or_else(|| {
            Refused::new(
                "no_verified_email",
                "your provider did not share a verified email address; sign in with an email \
                 link instead",
            )
        })?;
    let (account, _) = accounts::find_or_create_by_email(
        tx,
        &email,
        identity.name.as_deref(),
        identity.avatar_url.as_deref(),
    )
    .await
    .map_err(failed)?;
    accounts::backfill_profile(
        tx,
        account,
        identity.name.as_deref(),
        identity.avatar_url.as_deref(),
    )
    .await
    .map_err(failed)?;
    identities::link(
        tx,
        account,
        &identity.provider,
        &identity.subject,
        identity.email.as_deref(),
        identity.username.as_deref(),
    )
    .await
    .map_err(failed)?;
    Ok(account)
}

// ── me / sign-out ───────────────────────────────────────────────────────────

#[derive(Serialize)]
struct WorkspaceView {
    id: String,
    name: String,
    slug: String,
    role: String,
    personal: bool,
}

#[derive(Serialize)]
struct ActiveView {
    #[serde(flatten)]
    workspace: WorkspaceView,
    permissions: Vec<String>,
    sso_provider: Option<String>,
    /// Whether the workspace requires a second factor of its members (spec 044 decision 26a).
    require_second_factor: bool,
}

#[derive(Serialize)]
struct MeView {
    account: accounts::Account,
    workspace: ActiveView,
    workspaces: Vec<WorkspaceView>,
    via_api_key: bool,
    /// The browser session: how it signed in, and the one team a team-SSO session is bound to.
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<SessionView>,
}

#[derive(Serialize)]
struct SessionView {
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_workspace_id: Option<String>,
}

async fn me(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<MeView>> {
    let mut conn = deps.pool.acquire().await.map_err(db)?;
    let account = accounts::get(&mut conn, signed_in.account)
        .await
        .map_err(db)?
        .ok_or_else(ApiError::unauthenticated)?;
    let mut all = workspaces::list_for(&mut conn, signed_in.account)
        .await
        .map_err(db)?;
    let session = match signed_in.principal.session() {
        Some(id) => sessions::method_of(&mut conn, id)
            .await
            .map_err(db)?
            .map(|method| SessionView {
                method,
                scope_workspace_id: match &signed_in.principal {
                    Principal::WorkspaceSession { workspace, .. } => Some(workspace.to_string()),
                    _ => None,
                },
            }),
        None => None,
    };
    drop(conn);
    // An API key, or a team's SSO session, is bound to one workspace and learns nothing about
    // the others (spec 011 I4).
    if let Some(bound) = signed_in.principal.bound_workspace() {
        all.retain(|w| w.id == bound);
    }
    let active_id = ever_one_tenancy::active_workspace(&deps.pool, &signed_in.principal).await?;
    let active = all
        .iter()
        .find(|w| w.id == active_id)
        .cloned()
        .ok_or_else(|| ApiError::not_found("workspace"))?;
    // A scoped key does what its scopes allow, not everything its owner may (spec 009 step 21).
    let permissions = match &signed_in.principal {
        Principal::ApiKey { .. } => {
            deps.tenancy
                .effective_permissions(&signed_in.principal, active_id)
                .await?
        }
        _ => {
            deps.tenancy
                .permissions_of(active_id, signed_in.account)
                .await?
        }
    }
    .unwrap_or_default()
    .into_iter()
    .collect();
    let view = |w: &workspaces::Workspace| WorkspaceView {
        id: w.id.to_string(),
        name: w.name.clone(),
        slug: w.slug.clone(),
        role: w.role.clone(),
        personal: w.personal,
    };
    Ok(Json(MeView {
        workspace: ActiveView {
            workspace: view(&active),
            permissions,
            sso_provider: active.sso_provider.clone(),
            require_second_factor: active.require_second_factor,
        },
        workspaces: all.iter().map(view).collect(),
        account,
        via_api_key: matches!(signed_in.principal, Principal::ApiKey { .. }),
        session,
    }))
}

async fn sign_out(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Response> {
    // Either kind of browser session signs out the same way.
    if let (Some(account), Some(session)) =
        (signed_in.principal.account(), signed_in.principal.session())
    {
        let mut tx = deps.pool.begin().await.map_err(db)?;
        sessions::revoke(&mut tx, account, session)
            .await
            .map_err(db)?;
        OutboxWriter::append(
            &mut tx,
            &PendingEvent::new(
                format!("user:{account}"),
                "session.revoked",
                serde_json::json!({ "session_id": session.to_string() }),
            ),
        )
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?;
        tx.commit().await.map_err(db)?;
        tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "sign_out", %account);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    for value in cookies::clear() {
        if let Ok(v) = HeaderValue::from_str(&value) {
            response.headers_mut().append(SET_COOKIE, v);
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::Json;
    use axum::extract::State;
    use ever_one_plugin_api::{Plugin, PluginContext, Resources};
    use ever_one_tenancy::{Catalog, TenancyAuthorizer};
    use serde_json::{Value, json};

    use super::{AuthPlugin, MANIFEST, url_escape};

    /// What `GET /v1/auth/providers` answers on a server whose `auth` plugin has `config`. The pool
    /// never connects: the route reads no data.
    async fn providers_answer(config: Value) -> Value {
        let pool = ever_one_db::connect_lazy("postgres://unit@127.0.0.1:1/unit", 1).unwrap();
        let catalog = Arc::new(Catalog::new(std::iter::empty::<&str>()));
        let resources = Resources::new()
            .with(TenancyAuthorizer::new(pool.clone(), catalog))
            .with(pool)
            .with(Arc::new(ever_one_crypto::Sealer::ephemeral().unwrap()));
        let plugin = AuthPlugin::new();
        plugin
            .init(&PluginContext::with_resources(
                MANIFEST.id,
                config,
                resources,
            ))
            .await
            .unwrap();
        let deps = plugin.deps.get().unwrap().clone();
        let Json(view) = super::providers(State(deps)).await;
        serde_json::to_value(view).unwrap()
    }

    #[tokio::test]
    async fn the_sign_in_page_is_told_where_the_terms_and_the_privacy_policy_are() {
        assert_eq!(
            providers_answer(json!({
                "terms_url": "https://example.com/terms",
                "privacy_url": "https://example.com/privacy",
            }))
            .await,
            json!({
                "email": true,
                "providers": [],
                "terms_url": "https://example.com/terms",
                "privacy_url": "https://example.com/privacy",
            })
        );
        assert_eq!(
            providers_answer(Value::Null).await,
            json!({ "email": true, "providers": [] }),
            "a deployment that names neither answers as before"
        );
    }

    #[test]
    fn error_messages_are_url_safe() {
        assert_eq!(url_escape("a b&c"), "a+b%26c");
    }
}
