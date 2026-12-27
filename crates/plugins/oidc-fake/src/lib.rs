//! `oidc-fake` — an in-process OpenID Connect issuer for end-to-end tests and local development
//! (spec 011 D16).
//!
//! Every tenant is an issuer of its own, `{public}/oidc-fake/{tenant}` (letters, digits, `-`, `_`
//! and `.`), with its state in memory: the clients it knows, the identities queued for the next
//! sign-ins, the codes and access tokens it issued, and the knobs that make it misbehave on
//! purpose. Nothing touches the database.
//!
//! - `GET /oidc-fake/{tenant}/.well-known/openid-configuration`: discovery.
//! - `GET /oidc-fake/{tenant}/authorize`: the code flow with `state`, `nonce` and PKCE S256. It
//!   approves the next queued identity, or, with none queued, shows a small "who are you?" form
//!   for development. Then it redirects (302) to `redirect_uri?code=…&state=…[&iss=…]`.
//! - `POST /oidc-fake/{tenant}/token`: client authentication (HTTP Basic, form post or none), a
//!   single-use code bound to its client, `redirect_uri` and PKCE challenge; answers with an RS256
//!   ID token signed by a key generated when the process first starts the plugin.
//! - `GET /oidc-fake/{tenant}/userinfo` (Bearer) and `GET /oidc-fake/{tenant}/jwks`.
//!
//! Tests program a tenant with:
//! - `POST /oidc-fake/{tenant}/clients {client_id, client_secret?, auth?}`: registers a client
//!   (`auth`: `basic`, `post` or `none`; absent, any method that carries the secret). A client
//!   never registered is trusted on first use: the secret it first presents becomes its secret.
//! - `POST /oidc-fake/{tenant}/next {sub, email?, email_verified?, name?, claims?}`: queues the
//!   identity the next `authorize` approves; `claims` are added to its ID token (a groups claim,
//!   say) without replacing the ones above.
//! - `POST /oidc-fake/{tenant}/knobs {…}`: replaces the tenant's knobs; omitted knobs take their
//!   defaults, so `{}` resets them (see `Knobs`).
//! - `POST /oidc-fake/{tenant}/mint {claims}`: a signed token with these claims, as a CI provider
//!   hands a job (keyless CI federation, spec 044 / H23).
//!
//! It registers only with `{"enabled": true}` (or `ONE_OIDC_FAKE=1`), and refuses to start unless
//! the public URL is a loopback address: an issuer that signs anyone in as anyone must never be
//! reachable from another machine (the lesson of spec 007's threat T12, as mail capture).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::StatusCode;
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, HeaderMap, LOCATION, PRAGMA, WWW_AUTHENTICATE,
};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("oidc-fake"),
    name: "Fake OpenID Connect issuer (tests)",
    version: "0.1.0",
    description: "An in-process OpenID Connect issuer for tests and local development.",
    capabilities: &[Capability::PluginRoute],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_OIDC_FAKE"],
    storage: &[],
};

/// How long access and ID tokens live, in seconds.
const TOKEN_SECONDS: i64 = 3600;
/// How long a code may wait for its exchange.
const CODE_LIFETIME: Duration = Duration::from_secs(600);
/// The longest `delay_ms` honoured.
const MAX_DELAY_MS: u64 = 120_000;
/// The padding of an `oversize` discovery document: past the client's 64 KiB cap.
const OVERSIZE_PADDING: usize = 70 * 1024;
/// The issuer named by `iss_param: wrong`.
const OTHER_ISSUER: &str = "https://impostor.example";
/// The audience named by `aud: wrong` (and added by `aud: multi_without_azp`).
const OTHER_AUDIENCE: &str = "someone-else";

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// Serve the issuer (also `ONE_OIDC_FAKE=1`).
    enabled: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

/// Whether the public URL names this machine, by the installation's own rule
/// (`PublicUrl::is_loopback`): `localhost` and `.localhost` names, `127/8` and `[::1]`. A user name
/// in front of the host (`http://127.0.0.1@one.example.com`) does not count.
fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// Why it does not start on an installation that is not this machine. It names the public URL
/// without a user name or password written in it.
fn refusal(public_url: &str) -> String {
    format!(
        "it signs anyone in as anyone, so it serves loopback installations only; the public URL \
         is {}",
        PublicUrl(public_url.to_owned()).shown()
    )
}

/// The signing key: a PKCS#8 PEM for [`ever_one_crypto::rs256_jwt`] and its public JWK.
struct SigningKey {
    pem: String,
    jwk: Value,
}

/// One key per process, made the first time a plugin starts: every app in a test run shares it,
/// so the 2048-bit generation is paid once.
fn signing_key() -> Result<Arc<SigningKey>, String> {
    static KEY: OnceLock<Arc<SigningKey>> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(key.clone());
    }
    let key = Arc::new(generate_key()?);
    Ok(KEY.get_or_init(|| key).clone())
}

/// `ring` signs but cannot make RSA keys; `aws-lc-rs` (already in the tree through rustls) can.
fn generate_key() -> Result<SigningKey, String> {
    use aws_lc_rs::encoding::AsDer as _;
    let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048)
        .map_err(|_| "RSA key generation failed".to_owned())?;
    let der = pair
        .as_der()
        .map_err(|_| "the RSA key could not be encoded".to_owned())?;
    let der: &[u8] = der.as_ref();
    let parsed = ring::signature::RsaKeyPair::from_pkcs8(der)
        .map_err(|e| format!("the RSA key was refused: {e}"))?;
    let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(parsed.public());
    Ok(SigningKey {
        pem: format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            STANDARD.encode(der)
        ),
        jwk: json!({
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "n": URL_SAFE_NO_PAD.encode(&public.n),
            "e": URL_SAFE_NO_PAD.encode(&public.e),
        }),
    })
}

/// Who the issuer says signed in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    #[serde(default)]
    name: Option<String>,
    /// More claims for the ID token (never replacing the standard ones).
    #[serde(default)]
    claims: Map<String, Value>,
}

/// How a client authenticates at the token endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AuthMethod {
    /// HTTP Basic, the id and secret form-encoded first (RFC 6749 §2.3.1).
    #[serde(alias = "client_secret_basic")]
    Basic,
    /// `client_id` and `client_secret` in the form.
    #[serde(alias = "client_secret_post")]
    Post,
    /// `client_id` only: a public client, PKCE alone.
    None,
}

#[derive(Debug, Clone)]
struct Client {
    secret: Option<String>,
    /// The one method it may use; `None`: any that carries the secret.
    auth: Option<AuthMethod>,
}

/// `POST /clients`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientBody {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    auth: Option<AuthMethod>,
}

/// RFC 9207: whether discovery offers `iss` on the authorization response, and what it sends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IssParam {
    /// Not offered, not sent.
    None,
    /// Offered, and the issuer's own.
    #[default]
    Right,
    /// Offered, and another issuer's.
    Wrong,
    /// Offered, and left out of the response.
    Missing,
}

/// What the ID token's `nonce` is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum NonceKnob {
    /// The authorize request's.
    #[default]
    Echo,
    /// None at all.
    Omit,
    /// Another one.
    Wrong,
}

/// What the ID token's `aud` is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AudKnob {
    /// The client id.
    #[default]
    Right,
    /// Another audience only.
    Wrong,
    /// The client id and another audience, with no `azp`.
    MultiWithoutAzp,
}

/// Which `sub` userinfo answers with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UserinfoSub {
    /// The ID token's.
    #[default]
    Same,
    /// Another one.
    Other,
}

/// Where the address is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EmailIn {
    /// In the ID token and in userinfo.
    #[default]
    Token,
    /// In userinfo only, so the client must fetch it.
    Userinfo,
}

/// What a tenant does wrong on purpose. Each `POST /knobs` replaces them all.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Knobs {
    /// Discovery names this issuer instead of its own.
    issuer_override: Option<String>,
    /// Discovery names these keys instead of its own (spec 044 / H23: a key URL at a private
    /// address must be refused).
    jwks_uri_override: Option<String>,
    /// Discovery answers 302 to itself (`?moved=1`), which serves the document.
    discovery_redirect: bool,
    /// Discovery waits this long first (at most two minutes).
    delay_ms: u64,
    /// Discovery answers with a document over 64 KiB.
    oversize: bool,
    iss_param: IssParam,
    nonce: NonceKnob,
    aud: AudKnob,
    /// The ID token expired an hour ago.
    expired: bool,
    userinfo_sub: UserinfoSub,
    email: EmailIn,
}

/// A code waiting for its exchange.
#[derive(Debug, Clone)]
struct Grant {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    nonce: String,
    identity: Identity,
    expires: Instant,
}

#[derive(Debug, Default)]
struct Tenant {
    clients: HashMap<String, Client>,
    queue: VecDeque<Identity>,
    knobs: Knobs,
    codes: HashMap<String, Grant>,
    tokens: HashMap<String, Identity>,
}

/// The credentials a token request carries.
#[derive(Debug)]
struct Presented {
    id: String,
    secret: Option<String>,
    method: AuthMethod,
}

impl Tenant {
    /// Checks the client's credentials; a client never seen is trusted on first use.
    fn authenticate(&mut self, p: &Presented) -> Result<(), OAuthError> {
        let client = self.clients.entry(p.id.clone()).or_insert_with(|| Client {
            secret: p.secret.clone(),
            auth: None,
        });
        if client.auth.is_some_and(|m| m != p.method) {
            return Err(invalid_client("this client authenticates another way"));
        }
        if client.secret != p.secret {
            return Err(invalid_client("wrong client credentials"));
        }
        Ok(())
    }
}

/// The issuer every tenant of one app shares.
struct Issuer {
    public_url: String,
    key: Arc<SigningKey>,
    tenants: Mutex<HashMap<String, Tenant>>,
}

impl Issuer {
    fn new(public_url: &str, key: Arc<SigningKey>) -> Self {
        Self {
            public_url: public_url.trim_end_matches('/').to_owned(),
            key,
            tenants: Mutex::new(HashMap::new()),
        }
    }

    /// `{public}/oidc-fake/{tenant}`.
    fn issuer(&self, tenant: &str) -> String {
        format!("{}/oidc-fake/{tenant}", self.public_url)
    }

    fn with<T>(&self, tenant: &str, f: impl FnOnce(&mut Tenant) -> T) -> T {
        let mut tenants = self.tenants.lock().unwrap_or_else(PoisonError::into_inner);
        f(tenants.entry(tenant.to_owned()).or_default())
    }
}

/// The plugin.
#[derive(Default)]
pub struct FakeOidcPlugin {
    issuer: OnceLock<Option<Arc<Issuer>>>,
}

impl FakeOidcPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakeOidcPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = settings(cx.config())?.enabled
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_OIDC_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.issuer.set(None);
            return Ok(());
        }
        let public_url = cx
            .resources()
            .get::<PublicUrl>()
            .map(|u| u.0)
            .unwrap_or_default();
        if !is_loopback(&public_url) {
            return Err(PluginError::config(MANIFEST.id, refusal(&public_url)));
        }
        let key = signing_key().map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let _ = self
            .issuer
            .set(Some(Arc::new(Issuer::new(&public_url, key))));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FakeOidcPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        Router::new()
    }

    fn root_router(&self) -> Option<Router> {
        let issuer = self.issuer.get()?.clone()?;
        Some(routes(issuer))
    }
}

fn routes(issuer: Arc<Issuer>) -> Router {
    Router::new()
        .route(
            "/oidc-fake/{tenant}/.well-known/openid-configuration",
            get(discovery),
        )
        .route("/oidc-fake/{tenant}/authorize", get(authorize))
        .route("/oidc-fake/{tenant}/token", post(token))
        .route("/oidc-fake/{tenant}/userinfo", get(userinfo))
        .route("/oidc-fake/{tenant}/jwks", get(jwks))
        .route("/oidc-fake/{tenant}/clients", post(register_client))
        .route("/oidc-fake/{tenant}/next", post(queue_identity))
        .route("/oidc-fake/{tenant}/knobs", post(set_knobs))
        .route("/oidc-fake/{tenant}/mint", post(mint))
        .with_state(issuer)
}

fn tenant_ok(tenant: &str) -> bool {
    !tenant.is_empty()
        && tenant.len() <= 64
        && tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "no such tenant").into_response()
}

/// An OAuth error answer (RFC 6749 §5.2).
#[derive(Debug, Clone, Copy)]
struct OAuthError {
    status: StatusCode,
    error: &'static str,
    description: &'static str,
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(CACHE_CONTROL, "no-store")],
            Json(json!({ "error": self.error, "error_description": self.description })),
        )
            .into_response();
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                WWW_AUTHENTICATE,
                axum::http::HeaderValue::from_static("Basic realm=\"oidc-fake\""),
            );
        }
        response
    }
}

const fn oauth_error(
    status: StatusCode,
    error: &'static str,
    description: &'static str,
) -> OAuthError {
    OAuthError {
        status,
        error,
        description,
    }
}

const fn invalid_client(description: &'static str) -> OAuthError {
    oauth_error(StatusCode::UNAUTHORIZED, "invalid_client", description)
}

const fn invalid_grant(description: &'static str) -> OAuthError {
    oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", description)
}

fn found(location: &str) -> Response {
    (StatusCode::FOUND, [(LOCATION, location.to_owned())]).into_response()
}

fn random_token() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// `BASE64URL(SHA256(verifier))` (RFC 7636 §4.2).
fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// 43 to 128 unreserved characters (RFC 7636 §4.1): a verifier, or an S256 challenge.
fn pkce_shaped(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

async fn discovery(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    let knobs = issuer.with(&tenant, |t| t.knobs.clone());
    if knobs.delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(knobs.delay_ms.min(MAX_DELAY_MS))).await;
    }
    let base = issuer.issuer(&tenant);
    let moved = query.is_some_and(|q| q.split('&').any(|p| p == "moved=1"));
    if knobs.discovery_redirect && !moved {
        return found(&format!("{base}/.well-known/openid-configuration?moved=1"));
    }
    let mut doc = json!({
        "issuer": knobs.issuer_override.as_deref().unwrap_or(&base),
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "userinfo_endpoint": format!("{base}/userinfo"),
        "jwks_uri": knobs.jwks_uri_override.clone().unwrap_or_else(|| format!("{base}/jwks")),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "subject_types_supported": ["public"],
        "scopes_supported": ["openid", "email", "profile"],
        "claims_supported": ["iss", "sub", "aud", "exp", "iat", "nonce", "email", "email_verified", "name"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post", "none"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": knobs.iss_param != IssParam::None,
    });
    if knobs.oversize {
        doc["x_padding"] = Value::String("x".repeat(OVERSIZE_PADDING));
    }
    Json(doc).into_response()
}

/// An authorize error goes back to the client with its `state` (RFC 6749 §4.1.2.1).
fn redirect_error(redirect: &url::Url, error: &str, description: &str, state: &str) -> Response {
    let mut url = redirect.clone();
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("error", error)
            .append_pair("error_description", description);
        if !state.is_empty() {
            q.append_pair("state", state);
        }
    }
    found(url.as_str())
}

/// The identity the development form sent back (`fake_sub`, `fake_email`, …), if any.
fn form_identity(q: &HashMap<String, String>) -> Option<Identity> {
    let field = |k: &str| q.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
    let sub = field("fake_sub")?.to_owned();
    let email = field("fake_email").map(str::to_owned);
    Some(Identity {
        sub,
        email_verified: email
            .as_ref()
            .map(|_| q.get("fake_email_verified").is_some_and(|v| v == "true")),
        email,
        name: field("fake_name").map(str::to_owned),
        claims: Map::new(),
    })
}

async fn authorize(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    let param = |k: &str| q.get(k).map_or("", String::as_str);
    let client_id = param("client_id");
    let redirect = url::Url::parse(param("redirect_uri"))
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.fragment().is_none());
    // Without a client or a place to send errors, the person is told here (§4.1.2.1).
    let (false, Some(redirect)) = (client_id.is_empty(), redirect) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "client_id and an absolute http(s) redirect_uri are required",
        )
        .into_response();
    };
    let state = param("state");
    let nonce = param("nonce");
    let challenge = param("code_challenge");
    let refused = if param("response_type") != "code" {
        Some(("unsupported_response_type", "only the code flow is served"))
    } else if !param("scope").split(' ').any(|s| s == "openid") {
        Some(("invalid_scope", "the scope must include openid"))
    } else if state.is_empty() || nonce.is_empty() {
        Some(("invalid_request", "state and nonce are required"))
    } else if param("code_challenge_method") != "S256" || !pkce_shaped(challenge) {
        Some(("invalid_request", "PKCE with S256 is required"))
    } else {
        None
    };
    if let Some((error, description)) = refused {
        return redirect_error(&redirect, error, description, state);
    }
    let identity = match form_identity(&q) {
        Some(identity) => identity,
        None => match issuer.with(&tenant, |t| t.queue.pop_front()) {
            Some(identity) => identity,
            None => return who_are_you(&q),
        },
    };
    let code = random_token();
    let iss_param = issuer.with(&tenant, |t| {
        let now = Instant::now();
        t.codes.retain(|_, g| g.expires > now);
        t.codes.insert(
            code.clone(),
            Grant {
                client_id: client_id.to_owned(),
                // As sent, not as parsed: the token request must repeat it exactly.
                redirect_uri: param("redirect_uri").to_owned(),
                challenge: challenge.to_owned(),
                nonce: nonce.to_owned(),
                identity,
                expires: now + CODE_LIFETIME,
            },
        );
        t.knobs.iss_param
    });
    let mut url = redirect;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("code", &code).append_pair("state", state);
        match iss_param {
            IssParam::Right => {
                pairs.append_pair("iss", &issuer.issuer(&tenant));
            }
            IssParam::Wrong => {
                pairs.append_pair("iss", OTHER_ISSUER);
            }
            IssParam::None | IssParam::Missing => {}
        }
    }
    found(url.as_str())
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// For development: nothing is queued, so the person says who they are. The form submits with
/// GET, back to `authorize` with the same parameters, so a signed-in browser needs no CSRF token.
fn who_are_you(q: &HashMap<String, String>) -> Response {
    let mut hidden = String::new();
    let mut keys: Vec<&String> = q.keys().filter(|k| !k.starts_with("fake_")).collect();
    keys.sort();
    for k in keys {
        let _ = writeln!(
            hidden,
            "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
            escape(k),
            escape(&q[k])
        );
    }
    let hint = escape(q.get("login_hint").map_or("", String::as_str));
    let page = format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Fake identity provider</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:26rem;margin:3rem auto;padding:0 1rem}}\
         label{{display:block;margin:.75rem 0}}input:not([type=checkbox]){{display:block;width:100%;padding:.4rem}}</style>\
         </head><body><h1>Who are you?</h1>\
         <p>This is <code>oidc-fake</code>, a pretend identity provider for local development. \
         Whatever you type here is what it asserts.</p>\
         <form method=\"get\" action=\"authorize\">\n{hidden}\
         <label>Subject <input name=\"fake_sub\" required value=\"{hint}\"></label>\
         <label>Email <input name=\"fake_email\" type=\"email\" value=\"{hint}\"></label>\
         <label><input type=\"checkbox\" name=\"fake_email_verified\" value=\"true\" checked> The email is verified</label>\
         <label>Name <input name=\"fake_name\"></label>\
         <button type=\"submit\">Sign in</button></form></body></html>\n"
    );
    ([(CACHE_CONTROL, "no-store")], Html(page)).into_response()
}

/// Decodes one `application/x-www-form-urlencoded` component.
fn form_decode(component: &str) -> String {
    url::form_urlencoded::parse(format!("v={component}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// The client credentials a token request carries: HTTP Basic, or the form (RFC 6749 §2.3.1).
/// A request may use one method only.
fn presented(headers: &HeaderMap, form: &HashMap<String, String>) -> Result<Presented, OAuthError> {
    let form_id = form.get("client_id").filter(|s| !s.is_empty());
    let form_secret = form.get("client_secret");
    if let Some(value) = headers.get(AUTHORIZATION) {
        let basic = value
            .to_str()
            .ok()
            .and_then(|v| v.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
            .and_then(|(_, b64)| STANDARD.decode(b64.trim()).ok())
            .and_then(|raw| String::from_utf8(raw).ok())
            .and_then(|pair| {
                let (id, secret) = pair.split_once(':')?;
                Some((form_decode(id), form_decode(secret)))
            });
        let Some((id, secret)) = basic else {
            return Err(invalid_client("malformed Basic credentials"));
        };
        if form_secret.is_some() || form_id.is_some_and(|f| *f != id) {
            return Err(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "use one client authentication method",
            ));
        }
        return Ok(Presented {
            id,
            secret: Some(secret),
            method: AuthMethod::Basic,
        });
    }
    let Some(id) = form_id else {
        return Err(invalid_client("client authentication is required"));
    };
    Ok(Presented {
        id: id.clone(),
        secret: form_secret.cloned(),
        method: if form_secret.is_some() {
            AuthMethod::Post
        } else {
            AuthMethod::None
        },
    })
}

async fn token(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, OAuthError> {
    if !tenant_ok(&tenant) {
        return Ok(not_found());
    }
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code is served",
        ));
    }
    let client = presented(&headers, &form)?;
    let field = |k: &str| form.get(k).map_or("", String::as_str);
    let exchanged = issuer.with(&tenant, |t| {
        t.authenticate(&client)?;
        // Taken before anything else is checked: a code is spent by its first exchange.
        let grant = t
            .codes
            .remove(field("code"))
            .filter(|g| g.expires > Instant::now())
            .ok_or_else(|| invalid_grant("the code is unknown, used or expired"))?;
        if grant.client_id != client.id {
            return Err(invalid_grant("the code belongs to another client"));
        }
        if grant.redirect_uri != field("redirect_uri") {
            return Err(invalid_grant(
                "redirect_uri differs from the authorize request's",
            ));
        }
        let verifier = field("code_verifier");
        if !pkce_shaped(verifier) || s256(verifier) != grant.challenge {
            return Err(invalid_grant(
                "the PKCE verifier does not match the challenge",
            ));
        }
        let access = random_token();
        t.tokens.insert(access.clone(), grant.identity.clone());
        Ok((grant, t.knobs.clone(), access))
    });
    let (grant, knobs, access) = exchanged?;
    let claims = id_token_claims(&issuer.issuer(&tenant), &grant, &knobs, now());
    let id_token = ever_one_crypto::rs256_jwt(&issuer.key.pem, &claims).map_err(|_| {
        oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "signing failed",
        )
    })?;
    Ok((
        [(CACHE_CONTROL, "no-store"), (PRAGMA, "no-cache")],
        Json(json!({
            "access_token": access,
            "token_type": "Bearer",
            "id_token": id_token,
            "expires_in": TOKEN_SECONDS,
            "scope": "openid email profile",
        })),
    )
        .into_response())
}

/// The ID token's claims, bent by the knobs.
fn id_token_claims(iss: &str, grant: &Grant, knobs: &Knobs, now: i64) -> Value {
    let (iat, exp) = if knobs.expired {
        (now - 2 * TOKEN_SECONDS, now - TOKEN_SECONDS)
    } else {
        (now, now + TOKEN_SECONDS)
    };
    let mut c = Map::new();
    c.insert("iss".into(), iss.into());
    c.insert("sub".into(), grant.identity.sub.clone().into());
    let aud = match knobs.aud {
        AudKnob::Right => json!(grant.client_id),
        AudKnob::Wrong => json!(OTHER_AUDIENCE),
        AudKnob::MultiWithoutAzp => json!([grant.client_id, OTHER_AUDIENCE]),
    };
    c.insert("aud".into(), aud);
    c.insert("iat".into(), iat.into());
    c.insert("exp".into(), exp.into());
    match knobs.nonce {
        NonceKnob::Echo => {
            c.insert("nonce".into(), grant.nonce.clone().into());
        }
        NonceKnob::Wrong => {
            c.insert("nonce".into(), format!("{}-wrong", grant.nonce).into());
        }
        NonceKnob::Omit => {}
    }
    if knobs.email == EmailIn::Token {
        insert_email(&mut c, &grant.identity);
    }
    if let Some(name) = &grant.identity.name {
        c.insert("name".into(), name.clone().into());
    }
    for (claim, value) in &grant.identity.claims {
        c.entry(claim.clone()).or_insert_with(|| value.clone());
    }
    Value::Object(c)
}

fn insert_email(claims: &mut Map<String, Value>, identity: &Identity) {
    if let Some(email) = &identity.email {
        claims.insert("email".into(), email.clone().into());
    }
    if let Some(verified) = identity.email_verified {
        claims.insert("email_verified".into(), verified.into());
    }
}

async fn userinfo(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim().to_owned())
        .unwrap_or_default();
    let found = issuer.with(&tenant, |t| {
        t.tokens
            .get(&token)
            .cloned()
            .map(|identity| (identity, t.knobs.userinfo_sub))
    });
    let Some((identity, which)) = found else {
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Bearer error=\"invalid_token\"")],
        )
            .into_response();
    };
    let mut info = Map::new();
    let sub = match which {
        UserinfoSub::Same => identity.sub.clone(),
        UserinfoSub::Other => format!("{}-other", identity.sub),
    };
    info.insert("sub".into(), sub.into());
    insert_email(&mut info, &identity);
    if let Some(name) = &identity.name {
        info.insert("name".into(), name.clone().into());
    }
    ([(CACHE_CONTROL, "no-store")], Json(Value::Object(info))).into_response()
}

async fn jwks(State(issuer): State<Arc<Issuer>>, Path(tenant): Path<String>) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    Json(json!({ "keys": [issuer.key.jwk] })).into_response()
}

async fn register_client(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    Json(body): Json<ClientBody>,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    let consistent = match body.auth {
        Some(AuthMethod::None) => body.client_secret.is_none(),
        Some(AuthMethod::Basic | AuthMethod::Post) => body.client_secret.is_some(),
        None => true,
    };
    if body.client_id.is_empty() || !consistent {
        return (
            StatusCode::BAD_REQUEST,
            "a client_id is required; basic and post need a client_secret, none has none",
        )
            .into_response();
    }
    issuer.with(&tenant, |t| {
        t.clients.insert(
            body.client_id,
            Client {
                secret: body.client_secret,
                auth: body.auth,
            },
        );
    });
    StatusCode::NO_CONTENT.into_response()
}

async fn queue_identity(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    Json(identity): Json<Identity>,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    issuer.with(&tenant, |t| t.queue.push_back(identity));
    StatusCode::NO_CONTENT.into_response()
}

async fn set_knobs(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    Json(knobs): Json<Knobs>,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    issuer.with(&tenant, |t| t.knobs = knobs);
    StatusCode::NO_CONTENT.into_response()
}

/// `POST /oidc-fake/{tenant}/mint {claims}`: an RS256 token with these claims, as a CI provider
/// hands a job (spec 044 / H23 decision 16). `iss` defaults to the tenant, `iat` and `nbf` to now
/// and `exp` to five minutes from now; any of them may be given.
async fn mint(
    State(issuer): State<Arc<Issuer>>,
    Path(tenant): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if !tenant_ok(&tenant) {
        return not_found();
    }
    let Some(given) = body.get("claims").and_then(Value::as_object) else {
        return (StatusCode::BAD_REQUEST, "claims: an object").into_response();
    };
    let now = now();
    let mut claims = json!({
        "iss": issuer.issuer(&tenant),
        "iat": now,
        "nbf": now,
        "exp": now + 300,
    });
    if let Some(all) = claims.as_object_mut() {
        for (k, v) in given {
            all.insert(k.clone(), v.clone());
        }
    }
    match ever_one_crypto::rs256_jwt(&issuer.key.pem, &claims) {
        Ok(token) => Json(json!({ "token": token })).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests;
