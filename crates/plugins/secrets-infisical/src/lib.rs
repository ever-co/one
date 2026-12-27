//! `secrets-infisical` — Infisical as an **external secret manager** a workspace binds (spec 030
//! / H09 decision 19). Read by reference only: Ever One never stores a value here and never
//! writes one there.
//!
//! A binding's settings: `{"project": "<project id>"}`, and `"addr"` for an Infisical the
//! customer runs (`https://app.infisical.com` by default). Its credential is an access token, or
//! a machine identity's pair as JSON: `{"client_id": "…", "client_secret": "…"}`.
//!
//! A reference `ext:<binding>/<environment>[/<folder>…]#<NAME>` reads secret `NAME` of that
//! environment (`prod`, `staging`, …), in the folder when one is named. The version is
//! Infisical's number for the secret, so a rollback reads the version its release pinned.
//!
//! The address is a customer's: every call goes through the public-only client
//! (`ever_one_outbound::public`): `https` only, never a private, loopback or link-local
//! address, no redirects, bounded time and size. An operator whose Infisical is on a private
//! network sets `"allow_private": true`; a loopback installation (development, tests) may use
//! `http://localhost`.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_outbound::public;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_secrets_api::{
    ExternalBinding, ExternalManagers, ExternalValue, SecretMeta, SecretTarget, SecretValue,
    SecretsBackend, SecretsError,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-infisical"),
    name: "Infisical secrets",
    version: "0.1.0",
    description: "Infisical, bound by a workspace and read by reference.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    // A binding names the customer's own address; the public-only client guards it.
    outbound_hosts: &["*"],
    env: &[],
    storage: &[],
};

const DEFAULT_ADDR: &str = "https://app.infisical.com";

/// The most one answer may weigh (a folder's list of secrets is the largest).
const MAX_ANSWER_BYTES: usize = 4 * 1024 * 1024;

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    #[serde(default = "default_addr")]
    addr: String,
    project: String,
}

fn default_addr() -> String {
    DEFAULT_ADDR.into()
}

/// A machine identity's pair.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    client_id: String,
    client_secret: String,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

fn not_found(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::not_found(message.into()))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "infisical".into(),
        message: message.to_string(),
    })
}

/// Letters, digits, `-`, `_`.
fn slug(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `<environment>[/<folder>…]` as an environment and a folder path (`/` for none).
fn place(path: &str) -> Result<(&str, String), SecretsError> {
    let mut parts = path.split('/');
    let environment = parts.next().unwrap_or_default();
    let folders: Vec<&str> = parts.collect();
    if !slug(environment, 64) || folders.iter().any(|f| !slug(f, 128)) {
        return Err(invalid(
            "an Infisical reference names an environment, and a folder when there is one, \
             before `#` (`ext:<binding>/<environment>[/<folder>]#<NAME>`)",
        ));
    }
    Ok((environment, format!("/{}", folders.join("/"))))
}

/// An access token and when it stops being used.
struct Token {
    /// A fingerprint of the address and the pair it was made with.
    made_with: String,
    value: String,
    until: Instant,
}

/// The manager.
pub struct InfisicalManager {
    http: reqwest::Client,
    /// The installation answers on a loopback URL (development, tests).
    loopback: bool,
    /// The operator allows private addresses (an on-premises Infisical).
    allow_private: bool,
    /// Binding id → its token (machine identities only).
    tokens: Mutex<HashMap<String, Token>>,
}

impl InfisicalManager {
    /// A manager whose calls take at most `timeout`.
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub fn new(
        loopback: bool,
        allow_private: bool,
        timeout: Duration,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            http: public::client(allow_private || loopback, timeout)?,
            loopback,
            allow_private,
            tokens: Mutex::new(HashMap::new()),
        })
    }

    fn bound(&self, config: &Value) -> Result<(Bound, String), SecretsError> {
        let bound: Bound = serde_json::from_value(config.clone())
            .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
        // A loopback installation may name a local host (`check_url` lets `localhost` through);
        // it does not make every reserved address bindable, the metadata range above all.
        let url = public::check_url(&bound.addr, self.loopback, self.allow_private)
            .map_err(|e| invalid(format!("invalid-binding: `addr`: {e}")))?;
        if url.query().is_some() || !matches!(url.path(), "" | "/") {
            return Err(invalid(
                "invalid-binding: `addr` is the server's address, without a path or a query",
            ));
        }
        if !slug(&bound.project, 64) {
            return Err(invalid("invalid-binding: `project` is a project's id"));
        }
        let base = bound.addr.trim_end_matches('/').to_owned();
        Ok((bound, base))
    }

    /// One answer's JSON, with the statuses every call shares turned into their errors.
    async fn answer(&self, request: reqwest::RequestBuilder) -> Result<Value, SecretsError> {
        let response = request
            .send()
            .await
            .map_err(|e| upstream(public::reason(&e)))?;
        match response.status().as_u16() {
            200 => {}
            // No such secret, folder or environment; and a version that is gone.
            404 => return Err(not_found("no such secret, or no such version of it")),
            401 | 403 => {
                return Err(SecretsError::TokenUnavailable(
                    "Infisical refused the binding's credential".into(),
                ));
            }
            status => return Err(upstream(format!("status {status}"))),
        }
        let body = public::read_capped(response, MAX_ANSWER_BYTES)
            .await
            .map_err(upstream)?;
        serde_json::from_slice(&body).map_err(upstream)
    }

    /// The bearer token of the binding: its credential, or one asked with a machine identity's
    /// pair (kept until shortly before it ends).
    async fn token(&self, binding: &ExternalBinding, base: &str) -> Result<String, SecretsError> {
        let Some(credential) = &binding.credential else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no credential".into(),
            ));
        };
        let Ok(identity) = serde_json::from_str::<Identity>(credential.expose()) else {
            // An access token, used as it is.
            return Ok(credential.expose().to_owned());
        };
        let made_with =
            ever_one_crypto::hmac_sha256_hex(credential.expose().as_bytes(), base.as_bytes());
        if let Some(token) = self
            .tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&binding.id)
            && token.made_with == made_with
            && token.until > Instant::now()
        {
            return Ok(token.value.clone());
        }
        let body = self
            .answer(
                self.http
                    .post(format!("{base}/api/v1/auth/universal-auth/login"))
                    .json(&json!({
                        "clientId": identity.client_id,
                        "clientSecret": identity.client_secret,
                    })),
            )
            .await
            .map_err(|e| match e {
                // Here "not found" is the login, never a secret.
                SecretsError::Other(OneError::NotFound(_)) => {
                    upstream("the server has no machine identity login")
                }
                other => other,
            })?;
        let Some(value) = body["accessToken"].as_str() else {
            return Err(upstream("the login answered without a token"));
        };
        let lifetime = body["expiresIn"].as_u64().unwrap_or(600);
        self.tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                binding.id.clone(),
                Token {
                    made_with,
                    value: value.to_owned(),
                    // Stop a minute early; never keep one longer than an hour.
                    until: Instant::now() + Duration::from_secs(lifetime.clamp(60, 3600) - 60),
                },
            );
        Ok(value.to_owned())
    }
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound Infisical is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for InfisicalManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::INFISICAL
    }

    fn readable(&self) -> bool {
        true
    }

    async fn list(
        &self,
        _target: &SecretTarget,
        _environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        Err(not_a_store("list a project's secrets"))
    }

    async fn set(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _name: &str,
        _value: &SecretValue,
    ) -> Result<(), SecretsError> {
        Err(not_a_store("store a value"))
    }

    async fn delete(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _name: &str,
    ) -> Result<bool, SecretsError> {
        Err(not_a_store("delete a value"))
    }

    async fn resolve(
        &self,
        _target: &SecretTarget,
        _environment: &str,
        _names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        Err(not_a_store("resolve a project's secrets"))
    }

    fn check_binding(&self, config: &Value) -> Result<(), SecretsError> {
        self.bound(config).map(|_| ())
    }

    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let (bound, base) = self.bound(&binding.config)?;
        let (environment, folder) = place(path)?;
        if !slug(key, 256) {
            return Err(invalid(
                "an Infisical secret's name is letters, digits, `-` and `_`",
            ));
        }
        let mut query = vec![
            ("workspaceId", bound.project.as_str()),
            ("environment", environment),
            ("secretPath", folder.as_str()),
            // References between Infisical's own secrets are expanded by Infisical.
            ("expandSecretReferences", "true"),
        ];
        if let Some(version) = version {
            // Infisical's versions are numbers; anything else was never one.
            if version.parse::<u64>().is_err() {
                return Err(not_found("no such version of the secret"));
            }
            query.push(("version", version));
        }
        let token = self.token(binding, &base).await?;
        let body = self
            .answer(
                self.http
                    .get(format!("{base}/api/v3/secrets/raw/{key}"))
                    .query(&query)
                    .bearer_auth(&token),
            )
            .await?;
        let secret = &body["secret"];
        let value = secret["secretValue"]
            .as_str()
            .ok_or_else(|| upstream("the answer has no value"))?;
        let version = match &secret["version"] {
            Value::Number(n) => n.to_string(),
            _ => return Err(upstream("the answer has no version")),
        };
        Ok(ExternalValue {
            value: SecretValue::new(value),
            version,
        })
    }

    async fn list_keys(
        &self,
        binding: &ExternalBinding,
        path: &str,
    ) -> Result<Vec<String>, SecretsError> {
        let (bound, base) = self.bound(&binding.config)?;
        let (environment, folder) = place(path)?;
        let token = self.token(binding, &base).await?;
        let body = self
            .answer(
                self.http
                    .get(format!("{base}/api/v3/secrets/raw"))
                    .query(&[
                        ("workspaceId", bound.project.as_str()),
                        ("environment", environment),
                        ("secretPath", folder.as_str()),
                    ])
                    .bearer_auth(&token),
            )
            .await?;
        let mut keys: Vec<String> = body["secrets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s["secretKey"].as_str())
            .map(str::to_owned)
            .collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }
}

/// The plugin.
#[derive(Default)]
pub struct InfisicalSecretsPlugin;

impl InfisicalSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Bindings may name a private address (an Infisical on the operator's own network).
    allow_private: bool,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone())
        .map_err(|e| PluginError::config(MANIFEST.id, e.to_string()))
}

#[async_trait]
impl Plugin for InfisicalSecretsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let Some(managers) = cx.resources().get::<ExternalManagers>() else {
            return Ok(());
        };
        let loopback = on_loopback(
            cx.resources()
                .get::<ever_one_http_api::PublicUrl>()
                .as_ref(),
        );
        let manager =
            InfisicalManager::new(loopback, settings.allow_private, Duration::from_secs(15))
                .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        managers
            .register(Arc::new(manager))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: Option<&ever_one_http_api::PublicUrl>) -> bool {
    public_url.is_some_and(ever_one_http_api::PublicUrl::is_loopback)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::extract::{Path, Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_secrets_api::{ExternalBinding, SecretValue, SecretsBackend as _, SecretsError};
    use serde_json::{Value, json};

    use super::{InfisicalManager, place};

    /// A stand-in Infisical: a machine identity login, and the raw secrets of one project
    /// behind a bearer token, each with its numbered versions.
    #[derive(Clone, Default)]
    struct Fake {
        /// `<environment><folder>/<NAME>` → versions, oldest first.
        secrets: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
        logins: Arc<AtomicUsize>,
    }

    async fn login(State(fake): State<Fake>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
        if body["clientId"] != "machine-1" || body["clientSecret"] != "machine-secret" {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "Invalid credentials" })),
            );
        }
        fake.logins.fetch_add(1, Ordering::SeqCst);
        (
            StatusCode::OK,
            Json(json!({ "accessToken": "st.machine", "expiresIn": 7200, "tokenType": "Bearer" })),
        )
    }

    /// The folder's key prefix, when the caller may read the project.
    fn folder(
        headers: &HeaderMap,
        query: &BTreeMap<String, String>,
    ) -> Result<String, (StatusCode, Json<Value>)> {
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !matches!(bearer, "Bearer st.machine" | "Bearer st.static") {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "Token missing" })),
            ));
        }
        let field = |name: &str| query.get(name).map(String::as_str).unwrap_or_default();
        if field("workspaceId") != "proj-1" {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "message": "Not a member" })),
            ));
        }
        Ok(format!(
            "{}{}",
            field("environment"),
            field("secretPath").trim_end_matches('/')
        ))
    }

    async fn one(
        State(fake): State<Fake>,
        Path(name): Path<String>,
        Query(query): Query<BTreeMap<String, String>>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let folder = match folder(&headers, &query) {
            Ok(folder) => folder,
            Err(refused) => return refused,
        };
        let missing = (
            StatusCode::NOT_FOUND,
            Json(json!({ "message": "Secret not found" })),
        );
        let secrets = fake.secrets.lock().unwrap();
        let Some(versions) = secrets.get(&format!("{folder}/{name}")) else {
            return missing;
        };
        let n = match query.get("version") {
            Some(v) => v.parse().unwrap_or(0),
            None => versions.len(),
        };
        match versions.get(n.wrapping_sub(1)) {
            Some(value) => (
                StatusCode::OK,
                Json(
                    json!({ "secret": { "secretKey": name, "secretValue": value, "version": n } }),
                ),
            ),
            None => missing,
        }
    }

    async fn all(
        State(fake): State<Fake>,
        Query(query): Query<BTreeMap<String, String>>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let folder = match folder(&headers, &query) {
            Ok(folder) => folder,
            Err(refused) => return refused,
        };
        let prefix = format!("{folder}/");
        let secrets = fake.secrets.lock().unwrap();
        let listed: Vec<Value> = secrets
            .keys()
            .filter_map(|k| k.strip_prefix(&prefix))
            .filter(|name| !name.contains('/'))
            .map(|name| json!({ "secretKey": name }))
            .collect();
        (StatusCode::OK, Json(json!({ "secrets": listed })))
    }

    async fn start() -> (Fake, InfisicalManager, String) {
        let fake = Fake::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
        let router = Router::new()
            .route("/api/v1/auth/universal-auth/login", post(login))
            .route("/api/v3/secrets/raw", get(all))
            .route("/api/v3/secrets/raw/{name}", get(one))
            .with_state(fake.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let manager = InfisicalManager::new(true, false, Duration::from_secs(5)).unwrap();
        (fake, manager, base)
    }

    fn binding(addr: &str, credential: Option<&str>) -> ExternalBinding {
        ExternalBinding {
            id: "sbd_test".into(),
            workspace: WorkspaceId::new(),
            backend: "infisical".into(),
            config: json!({ "addr": addr, "project": "proj-1" }),
            credential: credential.map(SecretValue::new),
        }
    }

    const MACHINE: &str = r#"{"client_id":"machine-1","client_secret":"machine-secret"}"#;

    fn is_not_found<T>(r: Result<T, SecretsError>) -> bool {
        matches!(r.err(), Some(SecretsError::Other(OneError::NotFound(_))))
    }

    /// Spec 030 A-H09-9 (the stand-in): a secret at the pinned version, in a folder, with a
    /// machine identity that logs in once; a version or a secret that is not there is "not
    /// found".
    #[tokio::test]
    async fn infisical_resolves_secrets_at_pinned_versions() {
        let (fake, infisical, addr) = start().await;
        {
            let mut secrets = fake.secrets.lock().unwrap();
            secrets.insert("prod/STRIPE_KEY".into(), vec!["sk_1".into()]);
            secrets.insert("prod/DATABASE_URL".into(), vec!["postgres://one".into()]);
            secrets.insert("prod/billing/WEBHOOK_SECRET".into(), vec!["whsec_1".into()]);
        }
        let b = binding(&addr, Some(MACHINE));
        let first = infisical
            .resolve_ref(&b, "prod", "STRIPE_KEY", None)
            .await
            .unwrap();
        assert_eq!(
            (first.value.expose(), first.version.as_str()),
            ("sk_1", "1")
        );
        assert_eq!(
            infisical.list_keys(&b, "prod").await.unwrap(),
            vec!["DATABASE_URL".to_owned(), "STRIPE_KEY".to_owned()]
        );
        assert_eq!(
            infisical
                .resolve_ref(&b, "prod/billing", "WEBHOOK_SECRET", None)
                .await
                .unwrap()
                .value
                .expose(),
            "whsec_1"
        );
        assert_eq!(
            infisical.list_keys(&b, "prod/billing").await.unwrap(),
            vec!["WEBHOOK_SECRET".to_owned()]
        );
        fake.secrets
            .lock()
            .unwrap()
            .get_mut("prod/STRIPE_KEY")
            .unwrap()
            .push("sk_2".into());
        let second = infisical
            .resolve_ref(&b, "prod", "STRIPE_KEY", None)
            .await
            .unwrap();
        assert_eq!(
            (second.value.expose(), second.version.as_str()),
            ("sk_2", "2")
        );
        let pinned = infisical
            .resolve_ref(&b, "prod", "STRIPE_KEY", Some("1"))
            .await
            .unwrap();
        assert_eq!(
            pinned.value.expose(),
            "sk_1",
            "a rollback reads what it pinned"
        );
        assert_eq!(
            fake.logins.load(Ordering::SeqCst),
            1,
            "one login for all of it"
        );
        assert!(is_not_found(
            infisical
                .resolve_ref(&b, "prod", "STRIPE_KEY", Some("9"))
                .await
        ));
        assert!(is_not_found(
            infisical
                .resolve_ref(&b, "prod", "STRIPE_KEY", Some("latest"))
                .await
        ));
        assert!(is_not_found(
            infisical.resolve_ref(&b, "prod", "MISSING", None).await
        ));
        assert!(is_not_found(
            infisical
                .resolve_ref(&b, "staging", "STRIPE_KEY", None)
                .await
        ));
    }

    /// A plain access token is used as it is; a missing or refused credential is the binding's
    /// problem, said as such.
    #[tokio::test]
    async fn a_credential_is_a_token_or_a_machine_identity() {
        let (fake, infisical, addr) = start().await;
        fake.secrets
            .lock()
            .unwrap()
            .insert("prod/STRIPE_KEY".into(), vec!["sk_1".into()]);
        let with_token = binding(&addr, Some("st.static"));
        assert_eq!(
            infisical
                .resolve_ref(&with_token, "prod", "STRIPE_KEY", None)
                .await
                .unwrap()
                .value
                .expose(),
            "sk_1"
        );
        assert_eq!(
            fake.logins.load(Ordering::SeqCst),
            0,
            "no login for a token"
        );
        for credential in [
            None,
            Some("st.wrong"),
            Some(r#"{"client_id":"machine-1","client_secret":"wrong"}"#),
        ] {
            let refused = infisical
                .resolve_ref(&binding(&addr, credential), "prod", "STRIPE_KEY", None)
                .await;
            assert!(
                matches!(refused, Err(SecretsError::TokenUnavailable(_))),
                "{credential:?}: {refused:?}"
            );
        }
    }

    /// A binding's address is a customer's: public `https` only on a hosted installation.
    #[test]
    fn a_binding_address_is_public_https_unless_the_operator_says_otherwise() {
        let hosted = InfisicalManager::new(false, false, Duration::from_secs(5)).unwrap();
        assert!(
            hosted
                .check_binding(&json!({ "project": "proj-1" }))
                .is_ok()
        );
        assert!(
            hosted
                .check_binding(
                    &json!({ "project": "proj-1", "addr": "https://secrets.example.com" })
                )
                .is_ok()
        );
        for bad in [
            json!({}),
            json!({ "project": "a/b" }),
            json!({ "project": "proj-1", "addr": "http://secrets.example.com" }),
            json!({ "project": "proj-1", "addr": "https://10.0.0.5" }),
            json!({ "project": "proj-1", "addr": "https://169.254.169.254" }),
            json!({ "project": "proj-1", "addr": "http://localhost:8080" }),
            json!({ "project": "proj-1", "addr": "https://secrets.example.com/api" }),
            json!({ "project": "proj-1", "token": "x" }),
        ] {
            assert!(hosted.check_binding(&bad).is_err(), "{bad}");
        }
        // A loopback installation reaches its own host, not every reserved address.
        let local = InfisicalManager::new(true, false, Duration::from_secs(5)).unwrap();
        assert!(
            local
                .check_binding(&json!({ "project": "proj-1", "addr": "http://localhost:8080" }))
                .is_ok()
        );
        for bad in ["https://169.254.169.254", "https://10.0.0.5"] {
            let bad = json!({ "project": "proj-1", "addr": bad });
            assert!(local.check_binding(&bad).is_err(), "{bad}");
        }
        let on_premises = InfisicalManager::new(false, true, Duration::from_secs(5)).unwrap();
        assert!(
            on_premises
                .check_binding(&json!({ "project": "proj-1", "addr": "https://10.0.0.5" }))
                .is_ok()
        );
    }

    #[test]
    fn a_path_is_an_environment_and_a_folder() {
        assert_eq!(place("prod").unwrap(), ("prod", "/".to_owned()));
        assert_eq!(
            place("prod/billing/eu").unwrap(),
            ("prod", "/billing/eu".to_owned())
        );
        for bad in ["", "prod/", "prod//x", "pr od", "prod/a.b"] {
            assert!(place(bad).is_err(), "{bad}");
        }
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides what this plugin's loopback branch unlocks. A user name in front of the host is not
    /// loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        assert!(!super::on_loopback(None));
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(Some(&url)), loopback, "{public_url}");
        }
    }
}
