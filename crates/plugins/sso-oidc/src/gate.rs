//! The `oidc` gate's round trip (spec 027 / H06 decision 4a).
//!
//! A visitor of an app behind an `oidc` gate signs in at the team's own issuer:
//! - `start` finds the host's gated route (from what the node target sent). It records a
//!   single-use flow (state hashed, nonce, PKCE verifier, ten minutes) bound to the browser by a
//!   cookie, and sends the browser to the issuer.
//! - `callback` checks the browser and the flow and exchanges the code; the client's secret is
//!   read just in time from the route's configuration. It validates the ID token as a sign-in
//!   does. When the verified address, or a `groups` entry, is one the route lets in, it has
//!   `domains` grant the browser a one-time code back to the host; the node there trades it for
//!   the host's cookie.
//!
//! The issuer's client must allow `{public}/v1/sso-oidc/gate/callback` as a redirect URI.

use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use ever_one_auth::{cookies, tokens};
use ever_one_edge_api::{Auth, GateGrant, gate_lets_in, gate_return};
use ever_one_oauth::oidc::{self, Authorize, ClientAuth, IdTokenClaims};
use ever_one_secrets_api::config::ResolveRequest;
use serde::Deserialize;
use sqlx::Row;
use time::{Duration, OffsetDateTime};

use crate::Deps;

/// Where the gate's flow cookie lives: sent back only to the gate's callback.
const GATE_FLOW_PATH: &str = "/v1/sso-oidc/gate";
/// How long a round trip may take.
const GATE_FLOW_TTL: Duration = Duration::minutes(10);

/// Why a round trip did not finish, in words for the visitor: never what the URL carries.
struct Refusal {
    status: StatusCode,
    text: String,
}

impl Refusal {
    fn new(status: StatusCode, text: impl Into<String>) -> Self {
        Self {
            status,
            text: text.into(),
        }
    }

    fn page(self) -> Response {
        let body = format!(
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" \
             content=\"width=device-width\"><title>Signing in to an app</title><body \
             style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 \
             1rem\"><h1 style=\"font-size:1.25rem\">Signing in to an app</h1><p>{}</p></body>",
            escape(&self.text)
        );
        let mut response = (self.status, body).into_response();
        let headers = response.headers_mut();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn found(location: &str) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(v) = HeaderValue::from_str(location) {
        response.headers_mut().insert(LOCATION, v);
    }
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn redirect_uri(deps: &Deps) -> String {
    deps.public_url.join("/v1/sso-oidc/gate/callback")
}

/// What the issuer needs to know of a host's gate.
struct Gate {
    route: ever_one_edge_api::GatedRoute,
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
    allowed_emails: Vec<String>,
    allowed_groups: Vec<String>,
}

/// The `oidc` gate that answers `host`, as the node target sent it.
async fn gate_of(deps: &Deps, host: &str) -> Result<Gate, Refusal> {
    let route = deps.edge_gates.gated(host).await.map_err(|_| {
        Refusal::new(
            StatusCode::BAD_GATEWAY,
            "This app's sign-in is unavailable.",
        )
    })?;
    let Some(route) = route else {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "No app behind a sign-in is served at this address.",
        ));
    };
    let Auth::Oidc {
        issuer,
        client_id,
        client_secret,
        allowed_emails,
        allowed_groups,
    } = route.auth.clone()
    else {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "This app does not sign in at an identity provider of its own.",
        ));
    };
    Ok(Gate {
        route,
        issuer,
        client_id,
        client_secret,
        allowed_emails,
        allowed_groups,
    })
}

async fn metadata(deps: &Deps, issuer: &str) -> Result<oidc::Metadata, Refusal> {
    oidc::discover(&deps.http, issuer, deps.loopback, deps.allow_private())
        .await
        .map_err(|_| {
            Refusal::new(
                StatusCode::BAD_GATEWAY,
                "This app's identity provider could not be reached. Try again in a moment.",
            )
        })
}

#[derive(Deserialize)]
pub(crate) struct StartQuery {
    host: String,
    #[serde(rename = "return")]
    back: Option<String>,
}

/// `GET /v1/sso-oidc/gate/start?host&return`: a visitor of an `oidc`-gated app on its way
/// to the team's issuer.
pub(crate) async fn start(State(deps): State<Deps>, Query(q): Query<StartQuery>) -> Response {
    match begin(&deps, &q).await {
        Ok(response) => response,
        Err(refusal) => refusal.page(),
    }
}

async fn begin(deps: &Deps, q: &StartQuery) -> Result<Response, Refusal> {
    let host = q.host.trim().to_ascii_lowercase();
    let gate = gate_of(deps, &host).await?;
    let meta = metadata(deps, &gate.issuer).await?;
    let state = tokens::generate();
    let nonce = tokens::generate();
    let verifier = tokens::generate();
    let failed = |_| Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "Signing in failed.");
    sqlx::query("DELETE FROM p_sso_oidc.gate_flows WHERE expires_at < now()")
        .execute(&deps.pool)
        .await
        .map_err(failed)?;
    sqlx::query(
        "INSERT INTO p_sso_oidc.gate_flows (state_hash, host, back, nonce, verifier, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(tokens::hash(&state))
    .bind(&host)
    .bind(q.back.as_deref().and_then(gate_return).unwrap_or("/"))
    .bind(&nonce)
    .bind(&verifier)
    .bind(OffsetDateTime::now_utc() + GATE_FLOW_TTL)
    .execute(&deps.pool)
    .await
    .map_err(failed)?;
    let url = oidc::authorize_url(
        &meta,
        &Authorize {
            client_id: &gate.client_id,
            redirect_uri: &redirect_uri(deps),
            state: &state,
            nonce: &nonce,
            challenge: &tokens::pkce_challenge(&verifier),
            login_hint: None,
        },
    );
    let mut response = found(&url);
    if let Ok(v) = HeaderValue::from_str(&cookies::flow(&state, GATE_FLOW_PATH, deps.secure())) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    Ok(response)
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

/// `GET /v1/sso-oidc/gate/callback`: back from the team's issuer, on the way to the app.
pub(crate) async fn callback(
    State(deps): State<Deps>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let mut response = match finish(&deps, &headers, q).await {
        Ok(response) => response,
        Err(refusal) => refusal.page(),
    };
    if let Ok(v) = HeaderValue::from_str(&cookies::clear_flow(GATE_FLOW_PATH)) {
        response.headers_mut().append(SET_COOKIE, v);
    }
    response
}

/// A flow row, taken (deleted) once.
struct Taken {
    host: String,
    back: String,
    nonce: String,
    verifier: String,
}

async fn take(
    deps: &Deps,
    headers: &HeaderMap,
    q: &CallbackQuery,
) -> Result<(String, Taken), Refusal> {
    let expired = || {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            "This sign-in took too long, or was finished already. Open the app again.",
        )
    };
    if q.error.is_some() {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "The identity provider did not sign you in.",
        ));
    }
    let (Some(code), Some(state)) = (q.code.clone(), q.state.as_deref()) else {
        return Err(expired());
    };
    // Login CSRF: the flow must finish in the browser that started it.
    let bound =
        cookies::read(headers, cookies::FLOW).is_some_and(|c| tokens::constant_time_eq(&c, state));
    if !bound {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "This sign-in was started in another browser. Open the app again here.",
        ));
    }
    let row = sqlx::query(
        "DELETE FROM p_sso_oidc.gate_flows WHERE state_hash = $1 AND expires_at > now()
         RETURNING host, back, nonce, verifier",
    )
    .bind(tokens::hash(state))
    .fetch_optional(&deps.pool)
    .await
    .map_err(|_| Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "Signing in failed."))?
    .ok_or_else(expired)?;
    let read = |k: &str| row.try_get::<String, _>(k).unwrap_or_default();
    Ok((
        code,
        Taken {
            host: read("host"),
            back: read("back"),
            nonce: read("nonce"),
            verifier: read("verifier"),
        },
    ))
}

/// The client's secret, read just in time from the route's configuration (`None`: a public
/// client).
async fn client_secret(deps: &Deps, gate: &Gate) -> Result<Option<String>, Refusal> {
    let Some(name) = gate.client_secret.as_deref() else {
        return Ok(None);
    };
    let unset = || {
        Refusal::new(
            StatusCode::BAD_GATEWAY,
            "This app's sign-in is not set up: its client secret is missing.",
        )
    };
    let resolved = deps
        .config
        .resolve(&ResolveRequest::runtime(
            gate.route.workspace,
            gate.route.resource.clone(),
        ))
        .await
        .map_err(|_| unset())?;
    let var = resolved.get(name).ok_or_else(unset)?;
    if var.is_secret() {
        let value = deps
            .config
            .materialize(gate.route.workspace, &var.secret)
            .await
            .map_err(|_| unset())?;
        Ok(Some(value.expose().to_owned()))
    } else {
        var.value.clone().map(Some).ok_or_else(unset)
    }
}

async fn finish(deps: &Deps, headers: &HeaderMap, q: CallbackQuery) -> Result<Response, Refusal> {
    let (code, taken) = take(deps, headers, &q).await?;
    let gate = gate_of(deps, &taken.host).await?;
    let meta = metadata(deps, &gate.issuer).await?;
    let mixed = || {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            "The identity provider's answer is not for this sign-in.",
        )
    };
    // RFC 9207.
    match q.iss.as_deref() {
        Some(iss) if iss != gate.issuer => return Err(mixed()),
        None if meta.iss_param_supported => return Err(mixed()),
        _ => {}
    }
    let secret = client_secret(deps, &gate).await?;
    let auth = match secret.as_deref() {
        Some(s) => ClientAuth::Basic(s),
        None => ClientAuth::None,
    };
    let refused = || {
        Refusal::new(
            StatusCode::FORBIDDEN,
            "The identity provider's answer could not be checked. Open the app again.",
        )
    };
    let set = oidc::exchange(
        &deps.http,
        &meta,
        &gate.client_id,
        auth,
        &code,
        &taken.verifier,
        &redirect_uri(deps),
    )
    .await
    .map_err(|_| refused())?;
    let claims = IdTokenClaims::parse(&set.id_token).map_err(|_| refused())?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    claims
        .validate(&meta, &gate.client_id, &taken.nonce, now)
        .map_err(|_| refused())?;
    let (email, verified) = if claims.email.is_some() {
        (claims.email.clone(), claims.email_verified)
    } else if let Some(access) = &set.access_token {
        let (email, verified, _) = oidc::userinfo(&deps.http, &meta, access, &claims.sub)
            .await
            .map_err(|_| refused())?;
        (email, verified)
    } else {
        (None, None)
    };
    let Some(email) = email
        .filter(|_| verified == Some(true))
        .and_then(|e| ever_one_auth::normalise_email(&e))
    else {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "The identity provider did not name a verified address for you.",
        ));
    };
    // The same reading of the claim as a sign-in's group sync.
    let group = ever_one_tenancy::groups::claim_values(claims.claim("groups"))
        .into_iter()
        .find(|g| gate.allowed_groups.contains(g));
    if group.is_none() && !gate_lets_in(&gate.allowed_emails, &email) {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            format!("This app does not let in {email}."),
        ));
    }
    let back = deps
        .edge_names
        .gate_grant(&GateGrant {
            workspace: gate.route.workspace,
            host: taken.host.clone(),
            email,
            group,
            back: taken.back.clone(),
        })
        .await
        .map_err(|_| {
            Refusal::new(
                StatusCode::BAD_GATEWAY,
                "This app's sign-in is unavailable.",
            )
        })?;
    Ok(found(&back))
}
