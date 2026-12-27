//! `secrets-azure` — Azure Key Vault as an **external secret manager** a workspace binds (spec
//! 030 / H09 decision 19). Read by reference only: Ever One never stores a value here and never
//! writes one there.
//!
//! A binding's settings: `{"vault": "my-vault", "tenant": "<directory id>", "client_id":
//! "<application id>"}`. Its credential is that application's client secret; the application
//! needs permission to get (and, for key names, nothing more than get) the vault's secrets.
//!
//! A reference `ext:<binding>/<secret>#<key>` reads secret `<secret>`; `<key>` is a field of its
//! JSON, or `value` for a secret that is one text. The version is Key Vault's version id, so a
//! rollback reads the version its release pinned.
//!
//! Calls go to `<vault>.vault.azure.net` and `login.microsoftonline.com` (the plugin's declared
//! hosts), or to the operator's `api_base` (a stand-in in tests).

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
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_secrets_api::{
    ExternalBinding, ExternalManagers, ExternalValue, SecretMeta, SecretTarget, SecretValue,
    SecretsBackend, SecretsError, external_field, external_fields,
};
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-azure"),
    name: "Azure Key Vault secrets",
    version: "0.1.0",
    description: "Azure Key Vault, bound by a workspace and read by reference.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["*.vault.azure.net", "login.microsoftonline.com"],
    env: &[],
    storage: &[],
};

const LOGIN_URL: &str = "https://login.microsoftonline.com";
const SCOPE: &str = "https://vault.azure.net/.default";
const API_VERSION: &str = "7.4";

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    vault: String,
    tenant: String,
    client_id: String,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

fn not_found(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::not_found(message.into()))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "azure".into(),
        message: message.to_string(),
    })
}

/// Letters, digits and `-` (a vault's or a secret's name), at most `max`.
fn dashed(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn bound(config: &Value) -> Result<Bound, SecretsError> {
    let bound: Bound = serde_json::from_value(config.clone())
        .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
    if !dashed(&bound.vault, 3, 24) {
        return Err(invalid(
            "invalid-binding: `vault` is a key vault's name (3 to 24 letters, digits, `-`)",
        ));
    }
    // A directory id, or one of the directory's domain names.
    let tenant = &bound.tenant;
    if tenant.is_empty()
        || tenant.len() > 128
        || tenant.starts_with('.')
        || !tenant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err(invalid(
            "invalid-binding: `tenant` is a directory id or its domain",
        ));
    }
    if !dashed(&bound.client_id, 1, 64) {
        return Err(invalid("invalid-binding: `client_id` is an application id"));
    }
    Ok(bound)
}

/// An access token and when it stops being used.
struct Token {
    /// A fingerprint of the settings and the credential it was made with.
    made_with: String,
    value: String,
    until: Instant,
}

/// The manager.
pub struct AzureManager {
    http: reqwest::Client,
    /// The operator's address for every call (a stand-in in tests).
    api_base: Option<String>,
    /// Binding id → its token.
    tokens: Mutex<HashMap<String, Token>>,
}

impl AzureManager {
    /// A manager calling through `http`; `api_base` replaces both of Azure's addresses.
    #[must_use]
    pub fn new(http: reqwest::Client, api_base: Option<&str>) -> Self {
        Self {
            http,
            api_base: api_base.map(|b| b.trim_end_matches('/').to_owned()),
            tokens: Mutex::new(HashMap::new()),
        }
    }

    /// An access token for the binding's application (kept until shortly before it ends).
    async fn token(
        &self,
        binding: &ExternalBinding,
        bound: &Bound,
    ) -> Result<String, SecretsError> {
        let Some(credential) = &binding.credential else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no client secret".into(),
            ));
        };
        let made_with = ever_one_crypto::hmac_sha256_hex(
            credential.expose().as_bytes(),
            format!("{}\n{}", bound.tenant, bound.client_id).as_bytes(),
        );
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
        let login = self.api_base.as_deref().unwrap_or(LOGIN_URL);
        let response = self
            .http
            .post(format!("{login}/{}/oauth2/v2.0/token", bound.tenant))
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", bound.client_id.as_str()),
                ("client_secret", credential.expose()),
                ("scope", SCOPE),
            ])
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if matches!(status, 400 | 401 | 403) {
            return Err(SecretsError::TokenUnavailable(
                "Azure refused the binding's application or its client secret".into(),
            ));
        }
        let Some(value) = body["access_token"].as_str().filter(|_| status == 200) else {
            return Err(upstream(format!("status {status} asking for a token")));
        };
        let lifetime = body["expires_in"].as_u64().unwrap_or(600);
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

    /// The secret's text and its version.
    async fn read(
        &self,
        binding: &ExternalBinding,
        path: &str,
        version: Option<&str>,
    ) -> Result<(String, String), SecretsError> {
        let bound = bound(&binding.config)?;
        if !dashed(path, 1, 127) {
            return Err(invalid(
                "an Azure reference names a secret before `#` (letters, digits, `-`)",
            ));
        }
        let version = match version {
            // A version id is 32 hex digits; anything else was never one.
            Some(v) if v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric()) => {
                format!("/{v}")
            }
            Some(_) => return Err(not_found("no such version of the secret")),
            None => String::new(),
        };
        let token = self.token(binding, &bound).await?;
        let vault = self
            .api_base
            .clone()
            .unwrap_or_else(|| format!("https://{}.vault.azure.net", bound.vault));
        let response = self
            .http
            .get(format!("{vault}/secrets/{path}{version}"))
            .query(&[("api-version", API_VERSION)])
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        match status {
            200 => {}
            404 => return Err(not_found("no such secret, or no such version of it")),
            // A disabled version: there, but not readable.
            403 if body["error"]["innererror"]["code"] == "SecretDisabled" => {
                return Err(not_found("no such secret, or no such version of it"));
            }
            401 | 403 => {
                return Err(SecretsError::TokenUnavailable(
                    "the binding's application may not read the vault's secrets".into(),
                ));
            }
            other => return Err(upstream(format!("status {other}"))),
        }
        let text = body["value"]
            .as_str()
            .ok_or_else(|| upstream("the answer has no value"))?;
        // `https://<vault>.vault.azure.net/secrets/<name>/<version>`.
        let version = body["id"]
            .as_str()
            .and_then(|id| id.rsplit('/').next())
            .filter(|v| !v.is_empty() && *v != path)
            .ok_or_else(|| upstream("the answer has no version"))?;
        Ok((text.to_owned(), version.to_owned()))
    }
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound key vault is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for AzureManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::AZURE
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
        bound(config).map(|_| ())
    }

    async fn resolve_ref(
        &self,
        binding: &ExternalBinding,
        path: &str,
        key: &str,
        version: Option<&str>,
    ) -> Result<ExternalValue, SecretsError> {
        let (text, version) = self.read(binding, path, version).await?;
        let value = external_field(&text, key)
            .ok_or_else(|| not_found(format!("the secret has no key `{key}`")))?;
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
        let (text, _) = self.read(binding, path, None).await?;
        Ok(external_fields(&text))
    }
}

/// The plugin.
#[derive(Default)]
pub struct AzureSecretsPlugin;

impl AzureSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Every call goes here instead of Azure's addresses (a stand-in).
    api_base: Option<String>,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone())
        .map_err(|e| PluginError::config(MANIFEST.id, e.to_string()))
}

#[async_trait]
impl Plugin for AzureSecretsPlugin {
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
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, settings.api_base.iter())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        managers
            .register(Arc::new(AzureManager::new(
                http,
                settings.api_base.as_deref(),
            )))
            .map_err(|e| PluginError::init(MANIFEST.id, e.to_string()))?;
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Form, Json, Router};
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_secrets_api::{ExternalBinding, SecretValue, SecretsBackend as _, SecretsError};
    use serde_json::{Value, json};

    use super::{AzureManager, bound};

    /// A stand-in for the login address and a vault: a token for the test application's secret,
    /// and `GET /secrets/<name>[/<version>]` behind that token.
    #[derive(Clone, Default)]
    struct Fake {
        /// name → versions, oldest first.
        secrets: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
        tokens_made: Arc<AtomicUsize>,
    }

    fn version_id(n: usize) -> String {
        format!("{n:032x}")
    }

    async fn token(
        State(fake): State<Fake>,
        Path(tenant): Path<String>,
        Form(form): Form<BTreeMap<String, String>>,
    ) -> (StatusCode, Json<Value>) {
        let field = |name: &str| form.get(name).map(String::as_str);
        if tenant != "contoso.example"
            || field("grant_type") != Some("client_credentials")
            || field("client_id") != Some("11111111-2222-3333-4444-555555555555")
            || field("client_secret") != Some("app-secret")
            || field("scope") != Some("https://vault.azure.net/.default")
        {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid_client" })),
            );
        }
        let n = fake.tokens_made.fetch_add(1, Ordering::SeqCst) + 1;
        (
            StatusCode::OK,
            Json(json!({ "access_token": format!("eyJ.fake-{n}"), "expires_in": 3599 })),
        )
    }

    fn answer(
        fake: &Fake,
        headers: &HeaderMap,
        name: &str,
        version: Option<&str>,
    ) -> (StatusCode, Json<Value>) {
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !bearer.starts_with("Bearer eyJ.fake-") {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "code": "Unauthorized" } })),
            );
        }
        let missing = (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "SecretNotFound" } })),
        );
        let secrets = fake.secrets.lock().unwrap();
        let Some(versions) = secrets.get(name) else {
            return missing;
        };
        let n = match version {
            None => versions.len(),
            Some(v) => (1..=versions.len())
                .find(|n| version_id(*n) == v)
                .unwrap_or(0),
        };
        match versions.get(n.wrapping_sub(1)) {
            Some(value) => (
                StatusCode::OK,
                Json(json!({
                    "value": value,
                    "id": format!("https://my-vault.vault.azure.net/secrets/{name}/{}", version_id(n)),
                })),
            ),
            None => missing,
        }
    }

    async fn latest(
        State(fake): State<Fake>,
        Path(name): Path<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        answer(&fake, &headers, &name, None)
    }

    async fn at(
        State(fake): State<Fake>,
        Path((name, version)): Path<(String, String)>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        answer(&fake, &headers, &name, Some(&version))
    }

    async fn start() -> (Fake, AzureManager) {
        let fake = Fake::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = Router::new()
            .route("/{tenant}/oauth2/v2.0/token", post(token))
            .route("/secrets/{name}", get(latest))
            .route("/secrets/{name}/{version}", get(at))
            .with_state(fake.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (fake, AzureManager::new(reqwest::Client::new(), Some(&base)))
    }

    fn binding(credential: Option<&str>) -> ExternalBinding {
        ExternalBinding {
            id: "sbd_test".into(),
            workspace: WorkspaceId::new(),
            backend: "azure".into(),
            config: json!({
                "vault": "my-vault",
                "tenant": "contoso.example",
                "client_id": "11111111-2222-3333-4444-555555555555",
            }),
            credential: credential.map(SecretValue::new),
        }
    }

    fn is_not_found<T>(r: Result<T, SecretsError>) -> bool {
        matches!(r.err(), Some(SecretsError::Other(OneError::NotFound(_))))
    }

    /// Spec 030 A-H09-9 (the stand-in): a JSON field at the pinned version id, a new version
    /// has a new id, a version that never was is "not found", one token serves many reads.
    #[tokio::test]
    async fn key_vault_resolves_fields_at_pinned_versions() {
        let (fake, azure) = start().await;
        fake.secrets.lock().unwrap().insert(
            "stripe".into(),
            vec![r#"{"api_key":"sk_1","port":8443}"#.into()],
        );
        let b = binding(Some("app-secret"));
        let first = azure
            .resolve_ref(&b, "stripe", "api_key", None)
            .await
            .unwrap();
        assert_eq!(first.value.expose(), "sk_1");
        assert_eq!(first.version, version_id(1));
        assert_eq!(
            azure.list_keys(&b, "stripe").await.unwrap(),
            vec!["api_key".to_owned(), "port".to_owned()]
        );
        fake.secrets
            .lock()
            .unwrap()
            .get_mut("stripe")
            .unwrap()
            .push("just-text".into());
        let second = azure
            .resolve_ref(&b, "stripe", "value", None)
            .await
            .unwrap();
        assert_eq!(second.value.expose(), "just-text");
        assert_eq!(second.version, version_id(2));
        let pinned = azure
            .resolve_ref(&b, "stripe", "api_key", Some(&version_id(1)))
            .await
            .unwrap();
        assert_eq!(
            pinned.value.expose(),
            "sk_1",
            "a rollback reads what it pinned"
        );
        assert_eq!(
            fake.tokens_made.load(Ordering::SeqCst),
            1,
            "one token for all of it"
        );
        assert!(is_not_found(
            azure
                .resolve_ref(&b, "stripe", "value", Some(&version_id(9)))
                .await
        ));
        assert!(is_not_found(
            azure
                .resolve_ref(&b, "stripe", "value", Some("../other"))
                .await
        ));
        assert!(is_not_found(
            azure.resolve_ref(&b, "stripe", "api_key", None).await
        ));
        assert!(is_not_found(
            azure.resolve_ref(&b, "nowhere", "value", None).await
        ));
        assert!(
            azure
                .resolve_ref(&b, "a/versions", "value", None)
                .await
                .is_err(),
            "a secret's name is one segment"
        );
    }

    /// A missing or refused client secret is the binding's problem, said as such.
    #[tokio::test]
    async fn a_bad_credential_is_the_bindings_problem() {
        let (fake, azure) = start().await;
        fake.secrets
            .lock()
            .unwrap()
            .insert("stripe".into(), vec!["v".into()]);
        for credential in [None, Some("wrong-secret")] {
            let refused = azure
                .resolve_ref(&binding(credential), "stripe", "value", None)
                .await;
            assert!(
                matches!(refused, Err(SecretsError::TokenUnavailable(_))),
                "{credential:?}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_binding_names_a_vault_a_directory_and_an_application() {
        let good =
            json!({ "vault": "my-vault", "tenant": "contoso.example", "client_id": "abc-123" });
        assert!(bound(&good).is_ok());
        for (field, bad) in [
            ("vault", "ab"),
            ("vault", "my.vault"),
            ("vault", "evil.example/x"),
            ("vault", "-vault"),
            ("tenant", ""),
            ("tenant", "a/b"),
            ("tenant", ".."),
            ("client_id", ""),
            ("client_id", "a b"),
        ] {
            let mut config = good.clone();
            config[field] = json!(bad);
            assert!(bound(&config).is_err(), "{field}={bad}");
        }
        let mut extra = good.clone();
        extra["client_secret"] = json!("x");
        assert!(bound(&extra).is_err(), "a credential is not a setting");
        assert!(bound(&json!({ "vault": "my-vault" })).is_err());
    }
}
