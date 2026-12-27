//! The sign-in and link round trip (spec 011 §1.8): `start` finds the config, records a single-use
//! flow (state hashed, nonce, PKCE verifier, ten minutes) bound to the browser by a cookie, and
//! sends the browser to the `IdP` without fetching anything; `callback` checks the browser and the
//! flow, exchanges the code through the public-only client, validates the ID token, and applies
//! the resolution table in one transaction.

use axum::extract::{Path, Query, State};
use axum::http::header::{LOCATION, SET_COOKIE, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use ever_one_auth::{accounts, cookies, login, sessions, tokens};
use ever_one_core::{AccountId, OneError, Principal, SessionId};
use ever_one_http_api::{ApiError, ApiResult, ClientIp, CurrentPrincipal};
use ever_one_oauth::oidc::{self, Authorize, ClientAuth, IdTokenClaims, OidcError};
use ever_one_tenancy::workspaces;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::config::{self, Config, method};
use crate::resolve::{self, Binding, Flow, Inputs, Outcome, Refusal};
use crate::{Deps, audit, db, domains, mail, pg, publish};

/// Where the flow cookie lives: sent back only to the callbacks.
const FLOW_PATH: &str = "/v1/sso-oidc/callback";
/// How long a round trip may take.
const FLOW_TTL: Duration = Duration::minutes(10);

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, v);
    }
    response
}

/// The page a refused round trip lands on, with a fixed code the page turns into its own words:
/// nothing the URL carries is shown as text.
fn refused_page(code: &str) -> Response {
    found(&format!("/sign-in/sso?error={code}"))
}

// ── start ────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct StartQuery {
    config: Option<String>,
    team: Option<String>,
    email: Option<String>,
    redirect: Option<String>,
    link: Option<String>,
}

/// One coarse answer for every way a lookup misses, so `start` lists nothing.
const NO_SSO: &str = "no-sso";

#[allow(
    clippy::too_many_lines,
    reason = "one start: the lookup, the limits, the link rule, the flow and the redirect"
)]
pub(crate) async fn start(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    ip: ClientIp,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> ApiResult<Response> {
    // Login CSRF and forced linking: another site must not start a round trip in this browser
    // (with the session cookie riding along on a top-level GET). Browsers say where a navigation
    // came from; a missing header is a client that is not a browser.
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|site| !matches!(site, "same-origin" | "none"))
    {
        return Ok(refused_page("cross-site"));
    }
    let now = OffsetDateTime::now_utc();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    if !ever_one_auth::rate::hit(
        &mut conn,
        &format!("sso:start:ip:{}", ip.rate_key()),
        3600,
        60,
        now,
    )
    .await
    .map_err(db)?
    {
        tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_throttled",
            method = "sso", %ip);
        return Err(ApiError::too_many(
            "too many sign-in attempts; try again later",
        ));
    }
    // Find the config: by id, by team slug or id, or by the address's verified domain.
    let config: Option<Config> = if let Some(id) = q.config.as_deref() {
        config::by_id(&mut conn, id).await?
    } else if let Some(team) = q.team.as_deref() {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT c.id FROM p_sso_oidc.configs c JOIN one_workspaces w ON w.id = c.workspace_id
              WHERE (w.slug = lower($1) OR w.id = upper($1)) AND w.deleted_at IS NULL",
        )
        .bind(team.trim())
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        match id {
            Some(id) => config::by_id(&mut conn, &id).await?,
            None => None,
        }
    } else if let Some(email) = q.email.as_deref() {
        // Looking up by address could list which domains have SSO: limited per network (D14).
        if !ever_one_auth::rate::hit(
            &mut conn,
            &format!("sso:lookup:ip:{}", ip.rate_key()),
            3600,
            30,
            now,
        )
        .await
        .map_err(db)?
        {
            return Err(ApiError::too_many("too many lookups; try again later"));
        }
        let domain = email
            .trim()
            .rsplit_once('@')
            .map(|(_, d)| d.to_ascii_lowercase());
        let id: Option<String> = match domain {
            Some(domain) => sqlx::query_scalar(
                "SELECT c.id FROM p_sso_oidc.domains d
                   JOIN p_sso_oidc.configs c ON c.workspace_id = d.workspace_id
                  WHERE d.name = $1 AND d.status = 'verified'",
            )
            .bind(domain)
            .fetch_optional(&mut *conn)
            .await
            .map_err(pg)?,
            None => None,
        };
        match id {
            Some(id) => config::by_id(&mut conn, &id).await?,
            None => None,
        }
    } else {
        None
    };
    let link = q.link.as_deref() == Some("1");
    // A draft serves only link flows: the admin's own test.
    let Some(config) = config
        .filter(|c| c.meta.is_some() && (c.status == "active" || (link && c.status == "draft")))
    else {
        return Ok(refused_page(NO_SSO));
    };
    if !team_is_live(&mut conn, config.workspace)
        .await
        .map_err(pg)?
    {
        return Ok(refused_page(NO_SSO));
    }
    if !ever_one_auth::rate::hit(
        &mut conn,
        &format!("sso:start:config:{}", config.id),
        3600,
        600,
        now,
    )
    .await
    .map_err(db)?
    {
        return Err(ApiError::too_many(
            "too many sign-in attempts; try again later",
        ));
    }
    // A link needs the person's own account-wide session, and a member of the config's team.
    let (link_account, link_session) = if link {
        let Principal::Account { account, session } = &p else {
            return Err(ApiError::unauthenticated());
        };
        if workspaces::role_of(&mut conn, config.workspace, *account)
            .await
            .map_err(db)?
            .is_none()
        {
            return Ok(refused_page(Refusal::NotMember.public()));
        }
        if config.status == "draft" {
            // The check reads through the core pool: no plugin connection is held meanwhile.
            drop(conn);
            if !may_manage(&deps, config.workspace, *account).await? {
                return Ok(refused_page(NO_SSO));
            }
            conn = deps.pool.acquire().await.map_err(pg)?;
        }
        (Some(*account), Some(*session))
    } else {
        (None, None)
    };
    let state = tokens::generate();
    let nonce = tokens::generate();
    let verifier = tokens::generate();
    sqlx::query(
        "INSERT INTO p_sso_oidc.flows
             (state_hash, config_id, workspace_id, verifier, nonce, redirect, link_account_id,
              link_session_id, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(tokens::hash(&state))
    .bind(&config.id)
    .bind(config.workspace.to_string())
    .bind(&verifier)
    .bind(&nonce)
    .bind(login::safe_redirect(q.redirect.as_deref()))
    .bind(link_account.map(|a| a.to_string()))
    .bind(link_session.map(|s| s.to_string()))
    .bind(now + FLOW_TTL)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    drop(conn);
    let Some(meta) = &config.meta else {
        return Ok(refused_page(NO_SSO));
    };
    let url = oidc::authorize_url(
        meta,
        &Authorize {
            client_id: &config.client_id,
            redirect_uri: &deps.redirect_uri(&config.id),
            state: &state,
            nonce: &nonce,
            challenge: &tokens::pkce_challenge(&verifier),
            login_hint: q
                .email
                .as_deref()
                .map(str::trim)
                .filter(|e| e.contains('@')),
        },
    );
    let mut response = found(&url);
    if let Ok(v) = HeaderValue::from_str(&cookies::flow(&state, FLOW_PATH, deps.secure())) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    Ok(response)
}

// ── callback ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

/// Why a callback did not finish: a fixed code for the security log, and the coarser one the
/// sign-in page turns into words.
struct Refused {
    reason: &'static str,
    public: &'static str,
}

impl Refused {
    const fn new(reason: &'static str, public: &'static str) -> Self {
        Self { reason, public }
    }
}

impl From<Refusal> for Refused {
    fn from(r: Refusal) -> Self {
        Self::new(r.code(), r.public())
    }
}

impl From<OidcError> for Refused {
    fn from(e: OidcError) -> Self {
        let reason = match e {
            OidcError::Fetch(_) => "idp_unreachable",
            OidcError::IssuerMismatch => "issuer_mismatch",
            OidcError::NotDiscovery => "not_discovery",
            OidcError::NoPkce => "no_pkce",
            OidcError::CodeRefused => "code_refused",
            OidcError::BadToken(why) => why,
        };
        Self::new(reason, "idp-answer")
    }
}

fn failed(e: impl std::fmt::Display) -> Refused {
    tracing::warn!(error = %e, "sso-oidc: callback failed");
    Refused::new("internal", "failed")
}

impl From<ApiError> for Refused {
    fn from(e: ApiError) -> Self {
        failed(format!("{e:?}"))
    }
}

/// What a finished callback does to the browser.
enum Done {
    /// A new scoped session: set its cookies, then go to `redirect`.
    Session(sessions::NewSession, String),
    /// The person's own session gained a proof (or a link): go to `redirect`.
    Redirect(String),
}

pub(crate) async fn callback(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    ip: ClientIp,
    headers: HeaderMap,
    Path(config_id): Path<String>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let finished = finish(&deps, &p, &headers, ip, &config_id, q).await;
    let mut response = match finished {
        Ok(Done::Session(session, redirect)) => {
            let mut response = found(&redirect);
            for value in [
                cookies::session(&session.token, session.expires_at, deps.secure()),
                cookies::csrf(&session.csrf, session.expires_at, deps.secure()),
            ] {
                if let Ok(v) = HeaderValue::from_str(&value) {
                    response.headers_mut().append(SET_COOKIE, v);
                }
            }
            response
        }
        Ok(Done::Redirect(redirect)) => found(&redirect),
        Err(refused) => {
            tracing::warn!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in_failed",
                method = %format!("sso:{config_id}").chars().take(40).collect::<String>(),
                reason = refused.reason, %ip);
            // R4: the address's owner signs in their usual way, then connects (D3).
            let connect = (refused.reason == Refusal::AddressOwned.code()
                && config_id.len() == 26
                && config_id.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then_some(config_id.as_str());
            match connect {
                Some(id) => found(&format!(
                    "/sign-in/sso?error={}&connect={id}",
                    refused.public
                )),
                None => refused_page(refused.public),
            }
        }
    };
    if let Ok(v) = HeaderValue::from_str(&cookies::clear_flow(FLOW_PATH)) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    response
}

/// A flow row, taken (deleted) once.
struct Taken {
    config_id: String,
    verifier: String,
    nonce: String,
    redirect: Option<String>,
    link_account: Option<AccountId>,
    link_session: Option<SessionId>,
}

#[allow(
    clippy::too_many_lines,
    reason = "one callback: browser binding, the flow, the exchange, the claims, then resolution"
)]
async fn finish(
    deps: &Deps,
    p: &Principal,
    headers: &HeaderMap,
    ip: ClientIp,
    config_id: &str,
    q: CallbackQuery,
) -> Result<Done, Refused> {
    if q.error.is_some() {
        return Err(Refused::new("idp_error", "idp-error"));
    }
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return Err(Refused::new("incomplete_response", "idp-error"));
    };
    // Login CSRF: the flow must finish in the browser that started it.
    let bound =
        cookies::read(headers, cookies::FLOW).is_some_and(|c| tokens::constant_time_eq(&c, &state));
    if !bound {
        return Err(Refused::new("other_browser", "other-browser"));
    }
    let now = OffsetDateTime::now_utc();
    let mut conn = deps.pool.acquire().await.map_err(failed)?;
    // Single use: the row is deleted as it is read.
    let row = sqlx::query(
        "DELETE FROM p_sso_oidc.flows WHERE state_hash = $1 AND expires_at > $2
         RETURNING config_id, verifier, nonce, redirect, link_account_id, link_session_id",
    )
    .bind(tokens::hash(&state))
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(failed)?
    .ok_or(Refused::new("expired_state", "expired"))?;
    let parse = |k: &str| row.try_get::<Option<String>, _>(k).ok().flatten();
    let taken = Taken {
        config_id: row.try_get("config_id").map_err(failed)?,
        verifier: row.try_get("verifier").map_err(failed)?,
        nonce: row.try_get("nonce").map_err(failed)?,
        redirect: parse("redirect"),
        link_account: parse("link_account_id").and_then(|a| a.parse().ok()),
        link_session: parse("link_session_id").and_then(|s| s.parse().ok()),
    };
    // Mix-up: each config has its own callback, and the flow names its config.
    if taken.config_id != config_id {
        return Err(Refused::new("config_mismatch", "expired"));
    }
    let config = config::by_id(&mut conn, config_id)
        .await?
        .filter(|c| matches!(c.status.as_str(), "draft" | "active"))
        .ok_or(Refused::new("no_config", "no-sso"))?;
    drop(conn);
    let meta = config
        .meta
        .clone()
        .ok_or(Refused::new("no_metadata", "no-sso"))?;
    // RFC 9207.
    match q.iss.as_deref() {
        Some(iss) if iss != config.issuer => {
            return Err(Refused::new("iss_param", "idp-answer"));
        }
        None if meta.iss_param_supported => {
            return Err(Refused::new("iss_param", "idp-answer"));
        }
        _ => {}
    }
    // A link finishes only in the session that started it.
    let flow = match (taken.link_account, taken.link_session) {
        (Some(account), Some(session)) => {
            if !matches!(p, Principal::Account { account: a, session: s } if *a == account && *s == session)
            {
                return Err(Refused::new("link_other_session", "link-other-session"));
            }
            Flow::Link { account }
        }
        _ => Flow::SignIn,
    };
    if config.status == "draft" {
        let admin = match flow {
            Flow::Link { account } => may_manage(deps, config.workspace, account)
                .await
                .map_err(failed)?,
            Flow::SignIn => false,
        };
        if !admin {
            return Err(Refused::new("draft_not_admin", "no-sso"));
        }
    }
    // Exchange and validate (D10).
    let secret = match &config.secret_sealed {
        Some(sealed) => Some(
            deps.sealer
                .open_str(
                    sealed,
                    &config::secret_aad(&config.workspace.to_string(), &config.id),
                )
                .map_err(failed)?,
        ),
        None => None,
    };
    let auth = match (config.token_auth.as_str(), secret.as_deref()) {
        ("client_secret_post", Some(s)) => ClientAuth::Post(s),
        ("client_secret_basic", Some(s)) => ClientAuth::Basic(s),
        _ => ClientAuth::None,
    };
    let tokens_set = oidc::exchange(
        &deps.http,
        &meta,
        &config.client_id,
        auth,
        &code,
        &taken.verifier,
        &deps.redirect_uri(&config.id),
    )
    .await?;
    let claims = IdTokenClaims::parse(&tokens_set.id_token)?;
    claims.validate(&meta, &config.client_id, &taken.nonce, now.unix_timestamp())?;
    let (email, verified, name) = if claims.email.is_some() {
        (
            claims.email.clone(),
            claims.email_verified,
            claims.name.clone(),
        )
    } else if let Some(access) = &tokens_set.access_token {
        oidc::userinfo(&deps.http, &meta, access, &claims.sub).await?
    } else {
        (None, None, claims.name.clone())
    };
    // Normalised as every other sign-in does it; an address it refuses counts as none.
    let email = email.and_then(|e| ever_one_auth::normalise_email(&e));
    let method = method(&config.id);
    let hours = i64::from(config.session_hours.clamp(1, 720));
    let ttl = Duration::hours(hours);
    let redirect = taken.redirect.clone().unwrap_or_else(|| "/".into());

    let mut tx = deps.pool.begin().await.map_err(failed)?;
    // Deleting the config (or the team) and this sign-in serialise on the config row: a session
    // made here is either refused, or there when the deletion revokes the method's sessions.
    let live: Option<String> = sqlx::query_scalar(
        "SELECT c.status FROM p_sso_oidc.configs c
           JOIN one_workspaces w ON w.id = c.workspace_id AND w.deleted_at IS NULL
          WHERE c.id = $1 FOR SHARE OF c",
    )
    .bind(&config.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(failed)?;
    if !live.is_some_and(|s| matches!(s.as_str(), "draft" | "active")) {
        return Err(Refused::new("no_config", "no-sso"));
    }
    // R9: a binding to a deleted account goes first.
    sqlx::query(
        "DELETE FROM p_sso_oidc.identities i
          WHERE i.config_id = $1 AND i.subject = $2
            AND NOT EXISTS (SELECT 1 FROM one_accounts a
                             WHERE a.id = i.account_id AND a.deleted_at IS NULL)",
    )
    .bind(&config.id)
    .bind(&claims.sub)
    .execute(&mut *tx)
    .await
    .map_err(failed)?;
    let binding = sqlx::query(
        "SELECT account_id, removed_at IS NOT NULL AS removed FROM p_sso_oidc.identities
          WHERE config_id = $1 AND subject = $2 FOR UPDATE",
    )
    .bind(&config.id)
    .bind(&claims.sub)
    .fetch_optional(&mut *tx)
    .await
    .map_err(failed)?;
    let binding = match binding {
        Some(r) => {
            let account: String = r.try_get("account_id").map_err(failed)?;
            Binding::Bound {
                account: account.parse().map_err(|_| failed("bad account id"))?,
                removed: r.try_get("removed").map_err(failed)?,
            }
        }
        None => Binding::None,
    };
    let subject_account = match (binding, flow) {
        (Binding::Bound { account, .. }, Flow::SignIn) | (_, Flow::Link { account }) => {
            Some(account)
        }
        _ => None,
    };
    let member = match subject_account {
        Some(account) => workspaces::role_of(&mut tx, config.workspace, account)
            .await
            .map_err(failed)?
            .is_some(),
        None => false,
    };
    let link_account_bound = match flow {
        Flow::Link { account } => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM p_sso_oidc.identities WHERE config_id = $1 AND account_id = $2)",
        )
        .bind(&config.id)
        .bind(account.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?,
        Flow::SignIn => false,
    };
    let verified_domain = match &email {
        Some(e) => domains::verified_for(&mut tx, config.workspace, e).await?,
        None => false,
    };
    let email_trusted = email.is_some()
        && (verified == Some(true) || (config.email_trust == "domain" && verified_domain));
    let address_owned = match &email {
        Some(e) => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM one_emails WHERE email = $1)",
        )
        .bind(e)
        .fetch_one(&mut *tx)
        .await
        .map_err(failed)?,
        None => false,
    };
    let invitation: Option<(String, String)> = match &email {
        Some(e) => ever_one_tenancy::invitations::pending_for_email(&mut tx, config.workspace, e)
            .await
            .map_err(failed)?,
        None => None,
    };
    let outcome = resolve::decide(&Inputs {
        binding,
        flow,
        member,
        link_account_bound,
        email_trusted,
        verified_domain,
        address_owned,
        jit: config.jit_role.is_some(),
        invited: invitation.is_some(),
    });
    let ua = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let done = match outcome {
        Outcome::Refuse(r) => return Err(r.into()),
        Outcome::SignIn(account) => {
            touch(&mut tx, &config.id, &claims.sub, email.as_deref()).await?;
            if member {
                sync_groups(&mut tx, &config, account, &claims).await?;
            }
            let session = sessions::create(
                &mut tx,
                account,
                Some(config.workspace),
                sessions::Kind {
                    auth_method: &method,
                    scope: Some(config.workspace),
                    ttl,
                },
                ua,
                ip.address().as_deref(),
                now,
            )
            .await
            .map_err(failed)?;
            tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in",
                method = %method, %account, %ip);
            Done::Session(session, redirect)
        }
        Outcome::Prove => {
            let session = taken.link_session.ok_or_else(|| failed("no session"))?;
            sessions::add_proof(&mut tx, session, &method, now + ttl)
                .await
                .map_err(failed)?;
            touch(&mut tx, &config.id, &claims.sub, email.as_deref()).await?;
            activate(&mut tx, &config).await?;
            Done::Redirect(redirect)
        }
        Outcome::Link => {
            let (Flow::Link { account }, Some(session)) = (flow, taken.link_session) else {
                return Err(failed("link without its session"));
            };
            sqlx::query(
                "INSERT INTO p_sso_oidc.identities
                     (config_id, subject, issuer, workspace_id, account_id, email, via, last_used_at)
                 VALUES ($1, $2, $3, $4, $5, $6, 'session', now())",
            )
            .bind(&config.id)
            .bind(&claims.sub)
            .bind(&config.issuer)
            .bind(config.workspace.to_string())
            .bind(account.to_string())
            .bind(&email)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
            sessions::add_proof(&mut tx, session, &method, now + ttl)
                .await
                .map_err(failed)?;
            activate(&mut tx, &config).await?;
            audit(
                &mut tx,
                p,
                config.workspace,
                "sso.identity_linked",
                Some(format!("account:{account}")),
                json!({ "account": account.to_string(), "via": "session" }),
            )
            .await?;
            if let Some(own) = accounts::get(&mut tx, account).await.map_err(failed)? {
                let team: String =
                    sqlx::query_scalar("SELECT name FROM one_workspaces WHERE id = $1")
                        .bind(config.workspace.to_string())
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(failed)?;
                let manage = deps.public_url.join("/account");
                mail::queue(
                    &mut tx,
                    deps,
                    &mail::connected(&own.email, &team, &config.label, &manage),
                )
                .await?;
            }
            tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "identity_linked",
                method = %method, %account, %ip);
            Done::Redirect(redirect)
        }
        Outcome::Create {
            invitation: by_invitation,
        } => {
            let email = email.as_deref().ok_or_else(|| failed("no address"))?;
            let (account, created) =
                accounts::find_or_create_by_email(&mut tx, email, name.as_deref(), None)
                    .await
                    .map_err(failed)?;
            // A race made the address someone's: never join it (I2).
            if created != accounts::Created::New {
                return Err(Refusal::AddressOwned.into());
            }
            let local = email.split('@').next().unwrap_or("personal");
            let personal =
                workspaces::create(&mut tx, account, &format!("{local}'s workspace"), true)
                    .await
                    .map_err(failed)?;
            let (role, via) = match (&invitation, by_invitation) {
                (Some((id, role)), true) => {
                    ever_one_tenancy::invitations::mark_accepted(&mut tx, id)
                        .await
                        .map_err(failed)?;
                    (role.clone(), "invitation")
                }
                _ => (
                    config
                        .jit_role
                        .clone()
                        .ok_or_else(|| failed("no JIT role"))?,
                    "jit",
                ),
            };
            workspaces::upsert_member(&mut tx, config.workspace, account, &role)
                .await
                .map_err(failed)?;
            sync_groups(&mut tx, &config, account, &claims).await?;
            sqlx::query(
                "INSERT INTO p_sso_oidc.identities
                     (config_id, subject, issuer, workspace_id, account_id, email, via, last_used_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, now())",
            )
            .bind(&config.id)
            .bind(&claims.sub)
            .bind(&config.issuer)
            .bind(config.workspace.to_string())
            .bind(account.to_string())
            .bind(email)
            .bind(via)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
            audit(
                &mut tx,
                &Principal::System,
                personal,
                "auth.account_created",
                Some(format!("account:{account}")),
                json!({ "method": "sso", "config": config.id }),
            )
            .await?;
            audit(
                &mut tx,
                &Principal::System,
                config.workspace,
                "member.joined",
                Some(format!("account:{account}")),
                json!({ "role": role, "via": format!("sso-{via}") }),
            )
            .await?;
            publish(
                &mut tx,
                config.workspace,
                "member.joined",
                json!({ "account_id": account.to_string(), "role": role }),
            )
            .await?;
            let session = sessions::create(
                &mut tx,
                account,
                Some(config.workspace),
                sessions::Kind {
                    auth_method: &method,
                    scope: Some(config.workspace),
                    ttl,
                },
                ua,
                ip.address().as_deref(),
                now,
            )
            .await
            .map_err(failed)?;
            tracing::info!(target: ever_one_http_api::SECURITY_LOG, event = "sign_in",
                method = %method, %account, %ip, created = true);
            Done::Session(session, redirect)
        }
    };
    tx.commit().await.map_err(failed)?;
    Ok(done)
}

/// Spec 044 / H23 decision 8: a sign-in replaces the member's `sso` group places by the groups
/// whose `sso_group` the configured claim names (no claim in the token: none); `manual` places
/// stay. Each change is audited and announced as `access.changed`.
async fn sync_groups(
    tx: &mut sqlx::PgConnection,
    config: &Config,
    account: AccountId,
    claims: &IdTokenClaims,
) -> Result<(), Refused> {
    let Some(claim) = config.groups_claim.as_deref() else {
        return Ok(());
    };
    let named = ever_one_tenancy::groups::claim_values(claims.claim(claim));
    let who = account.to_string();
    let synced = ever_one_tenancy::groups::sync_sso(tx, config.workspace, &who, &named)
        .await
        .map_err(failed)?;
    let changes = synced
        .added
        .iter()
        .map(|g| (g, true))
        .chain(synced.removed.iter().map(|g| (g, false)));
    for (group, added) in changes {
        let (action, change) = if added {
            ("access.group_member_added", "member_added")
        } else {
            ("access.group_member_removed", "member_removed")
        };
        audit(
            tx,
            &Principal::System,
            config.workspace,
            action,
            Some(format!("group:{group}")),
            json!({ "account": who, "source": "sso", "config": config.id }),
        )
        .await?;
        publish(
            tx,
            config.workspace,
            "access.changed",
            json!({ "group_id": group, "account_id": who, "change": change }),
        )
        .await?;
    }
    Ok(())
}

/// Records the identity's latest use and asserted address (display only).
async fn touch(
    conn: &mut sqlx::PgConnection,
    config: &str,
    subject: &str,
    email: Option<&str>,
) -> Result<(), Refused> {
    sqlx::query(
        "UPDATE p_sso_oidc.identities SET last_used_at = now(), email = COALESCE($3, email)
          WHERE config_id = $1 AND subject = $2",
    )
    .bind(config)
    .bind(subject)
    .bind(email)
    .execute(&mut *conn)
    .await
    .map_err(failed)?;
    Ok(())
}

/// A draft becomes active once an admin finishes a link through it (the test, §1.7).
async fn activate(conn: &mut sqlx::PgConnection, config: &Config) -> Result<(), Refused> {
    if config.status == "draft" {
        sqlx::query(
            "UPDATE p_sso_oidc.configs SET status = 'active', updated_at = now() WHERE id = $1",
        )
        .bind(&config.id)
        .execute(&mut *conn)
        .await
        .map_err(failed)?;
        publish(
            conn,
            config.workspace,
            "sso.config_changed",
            json!({ "status": "active" }),
        )
        .await?;
    }
    Ok(())
}

/// The team still exists.
async fn team_is_live(
    conn: &mut sqlx::PgConnection,
    workspace: ever_one_core::WorkspaceId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_workspaces WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
}

/// `account` holds `sso-oidc:manage` in `workspace` (only an admin tests a draft config).
async fn may_manage(
    deps: &Deps,
    workspace: ever_one_core::WorkspaceId,
    account: AccountId,
) -> Result<bool, OneError> {
    Ok(deps
        .tenancy
        .permissions_of(workspace, account)
        .await?
        .is_some_and(|granted| granted.contains(crate::MANAGE)))
}
