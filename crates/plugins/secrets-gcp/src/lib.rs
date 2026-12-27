//! `secrets-gcp` — Google Cloud Secret Manager as an **external secret manager** a workspace
//! binds (spec 030 / H09 decision 19). Read by reference only: Ever One never stores a value
//! here and never writes one there.
//!
//! A binding's settings: `{"project": "my-project"}`. Its credential is a service account's key
//! file (the JSON Google hands out), for an account that may access the project's secrets. Only
//! `client_email` and `private_key` are read from it: the token is always asked from Google's
//! own address, never from one the file names.
//!
//! A reference `ext:<binding>/<secret>#<key>` reads secret `<secret>`; `<key>` is a field of its
//! JSON, or `value` for a secret that is one text. The version is Secret Manager's number, so a
//! rollback reads the version its release pinned.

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
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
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
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("secrets-gcp"),
    name: "Google Cloud secrets",
    version: "0.1.0",
    description: "Google Cloud Secret Manager, bound by a workspace and read by reference.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["secretmanager.googleapis.com", "oauth2.googleapis.com"],
    env: &[],
    storage: &[],
};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const API_URL: &str = "https://secretmanager.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    project: String,
}

/// What is read of a service account's key file (the rest is ignored, `token_uri` on purpose).
#[derive(Deserialize)]
struct AccountKey {
    client_email: String,
    private_key: String,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

fn not_found(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::not_found(message.into()))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "gcp".into(),
        message: message.to_string(),
    })
}

/// A project id or a secret's name: letters, digits, `-`, `_`.
fn name_ok(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn bound(config: &Value) -> Result<Bound, SecretsError> {
    let bound: Bound = serde_json::from_value(config.clone())
        .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
    if !name_ok(&bound.project, 64) {
        return Err(invalid(
            "invalid-binding: `project` is a Google Cloud project id",
        ));
    }
    Ok(bound)
}

/// An access token and when it stops being used.
struct Token {
    /// A fingerprint of the credential it was made with (a changed credential makes a new one).
    made_with: String,
    value: String,
    until: Instant,
}

/// The manager.
pub struct GcpManager {
    http: reqwest::Client,
    token_url: String,
    api_url: String,
    /// Binding id → its token.
    tokens: Mutex<HashMap<String, Token>>,
}

impl GcpManager {
    /// A manager calling through `http`; `api_base` replaces both of Google's addresses (the
    /// token at `<api_base>/token`).
    #[must_use]
    pub fn new(http: reqwest::Client, api_base: Option<&str>) -> Self {
        let (token_url, api_url) = match api_base {
            Some(base) => {
                let base = base.trim_end_matches('/');
                (format!("{base}/token"), base.to_owned())
            }
            None => (TOKEN_URL.to_owned(), API_URL.to_owned()),
        };
        Self {
            http,
            token_url,
            api_url,
            tokens: Mutex::new(HashMap::new()),
        }
    }

    /// An access token for the binding's service account (kept until shortly before it ends).
    async fn token(&self, binding: &ExternalBinding) -> Result<String, SecretsError> {
        let Some(credential) = &binding.credential else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no service account key".into(),
            ));
        };
        let made_with = ever_one_crypto::sigv4::sha256_hex(credential.expose().as_bytes());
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
        let key: AccountKey = serde_json::from_str(credential.expose()).map_err(|_| {
            SecretsError::TokenUnavailable(
                "the binding's credential is not a service account's key file".into(),
            )
        })?;
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let assertion = ever_one_crypto::rs256_jwt(
            &key.private_key,
            &json!({
                "iss": key.client_email,
                "scope": SCOPE,
                // Google checks the audience against its own token address.
                "aud": TOKEN_URL,
                "iat": now,
                "exp": now + 600,
            }),
        )
        .map_err(|_| {
            SecretsError::TokenUnavailable(
                "the service account key's private key cannot sign".into(),
            )
        })?;
        let response = self
            .http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if matches!(status, 400 | 401 | 403) {
            return Err(SecretsError::TokenUnavailable(
                "Google refused the binding's service account key".into(),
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
        if !name_ok(path, 255) {
            return Err(invalid(
                "a Google Cloud reference names a secret before `#` (letters, digits, `-`, `_`)",
            ));
        }
        let version = match version {
            // Secret Manager's versions are numbers; anything else was never one.
            Some(v) if v.parse::<u64>().is_ok() => v,
            Some(_) => return Err(not_found("no such version of the secret")),
            None => "latest",
        };
        let token = self.token(binding).await?;
        let response = self
            .http
            .get(format!(
                "{}/v1/projects/{}/secrets/{path}/versions/{version}:access",
                self.api_url, bound.project
            ))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        match status {
            200 => {}
            // A destroyed or disabled version answers 400 `FAILED_PRECONDITION`.
            404 => return Err(not_found("no such secret, or no such version of it")),
            400 if body["error"]["status"] == "FAILED_PRECONDITION" => {
                return Err(not_found("no such secret, or no such version of it"));
            }
            401 | 403 => {
                return Err(SecretsError::TokenUnavailable(
                    "the binding's service account may not access the secret".into(),
                ));
            }
            other => return Err(upstream(format!("status {other}"))),
        }
        let data = body["payload"]["data"]
            .as_str()
            .and_then(|d| STANDARD.decode(d).ok())
            .ok_or_else(|| upstream("the answer has no payload"))?;
        let text = String::from_utf8(data)
            .map_err(|_| invalid("the secret is binary: only text secrets can be referenced"))?;
        // `projects/<number>/secrets/<name>/versions/<n>`.
        let version = body["name"]
            .as_str()
            .and_then(|n| n.rsplit('/').next())
            .filter(|v| v.parse::<u64>().is_ok())
            .ok_or_else(|| upstream("the answer has no version"))?;
        Ok((text, version.to_owned()))
    }
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound Google Cloud project is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for GcpManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::GCP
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
pub struct GcpSecretsPlugin;

impl GcpSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Every call goes here instead of Google's addresses (a stand-in).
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
impl Plugin for GcpSecretsPlugin {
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
            .register(Arc::new(GcpManager::new(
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
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_secrets_api::{ExternalBinding, SecretValue, SecretsBackend as _, SecretsError};
    use serde_json::{Value, json};

    use super::{GcpManager, bound};

    /// A throwaway key made once per test run (`ring` signs but cannot make RSA keys).
    fn test_key() -> &'static str {
        use aws_lc_rs::encoding::AsDer as _;
        static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        KEY.get_or_init(|| {
            let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
            let der = pair.as_der().unwrap();
            format!(
                "-----BEGIN PRIVATE KEY-----
{}
-----END PRIVATE KEY-----
",
                STANDARD.encode(der.as_ref())
            )
        })
    }

    /// A stand-in for the token address and Secret Manager: it hands a token to an assertion
    /// whose claims name the test account, and answers `:access` behind that token.
    #[derive(Clone, Default)]
    struct Fake {
        /// name → versions, oldest first (`None`: destroyed).
        secrets: Arc<Mutex<BTreeMap<String, Vec<Option<String>>>>>,
        tokens_made: Arc<AtomicUsize>,
    }

    async fn token(
        State(fake): State<Fake>,
        Form(form): Form<BTreeMap<String, String>>,
    ) -> (StatusCode, Json<Value>) {
        let claims = form
            .get("assertion")
            .and_then(|a| a.split('.').nth(1))
            .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
            .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
            .unwrap_or(Value::Null);
        if form.get("grant_type").map(String::as_str)
            != Some("urn:ietf:params:oauth:grant-type:jwt-bearer")
            || claims["iss"] != "reader@my-project.iam.gserviceaccount.com"
            || claims["aud"] != "https://oauth2.googleapis.com/token"
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "invalid_grant" })),
            );
        }
        let n = fake.tokens_made.fetch_add(1, Ordering::SeqCst) + 1;
        (
            StatusCode::OK,
            Json(json!({ "access_token": format!("ya29.fake-{n}"), "expires_in": 3600 })),
        )
    }

    async fn access(
        State(fake): State<Fake>,
        Path((project, name, version)): Path<(String, String, String)>,
        headers: HeaderMap,
    ) -> (StatusCode, Json<Value>) {
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if !bearer.starts_with("Bearer ya29.fake-") || project != "my-project" {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": { "status": "PERMISSION_DENIED" } })),
            );
        }
        let missing = (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "status": "NOT_FOUND" } })),
        );
        let Some(version) = version.strip_suffix(":access") else {
            return missing;
        };
        let secrets = fake.secrets.lock().unwrap();
        let Some(versions) = secrets.get(&name) else {
            return missing;
        };
        let n = if version == "latest" {
            versions.len()
        } else {
            version.parse().unwrap_or(0)
        };
        match versions.get(n.wrapping_sub(1)) {
            Some(Some(text)) => (
                StatusCode::OK,
                Json(json!({
                    "name": format!("projects/1234/secrets/{name}/versions/{n}"),
                    "payload": { "data": STANDARD.encode(text) },
                })),
            ),
            Some(None) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": { "status": "FAILED_PRECONDITION" } })),
            ),
            None => missing,
        }
    }

    async fn start() -> (Fake, GcpManager) {
        let fake = Fake::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = Router::new()
            .route("/token", post(token))
            .route(
                "/v1/projects/{project}/secrets/{name}/versions/{version}",
                get(access),
            )
            .with_state(fake.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (fake, GcpManager::new(reqwest::Client::new(), Some(&base)))
    }

    fn binding(credential: Option<String>) -> ExternalBinding {
        ExternalBinding {
            id: "sbd_test".into(),
            workspace: WorkspaceId::new(),
            backend: "gcp".into(),
            config: json!({ "project": "my-project" }),
            credential: credential.map(SecretValue::new),
        }
    }

    fn account(email: &str) -> String {
        json!({
            "type": "service_account",
            "client_email": email,
            "private_key": test_key(),
            // Never used: the token is asked from Google's address only.
            "token_uri": "https://elsewhere.example/token",
        })
        .to_string()
    }

    fn is_not_found<T>(r: Result<T, SecretsError>) -> bool {
        matches!(r.err(), Some(SecretsError::Other(OneError::NotFound(_))))
    }

    /// Spec 030 A-H09-9 (the stand-in): a JSON field at the pinned version, a new version has
    /// the next number, a destroyed one is "not found", and one token serves many reads.
    #[tokio::test]
    async fn secret_manager_resolves_fields_at_pinned_versions() {
        let (fake, gcp) = start().await;
        fake.secrets.lock().unwrap().insert(
            "stripe".into(),
            vec![Some(r#"{"api_key":"sk_1","port":8443}"#.into())],
        );
        let b = binding(Some(account("reader@my-project.iam.gserviceaccount.com")));
        let first = gcp
            .resolve_ref(&b, "stripe", "api_key", None)
            .await
            .unwrap();
        assert_eq!(
            (first.value.expose(), first.version.as_str()),
            ("sk_1", "1")
        );
        assert_eq!(
            gcp.list_keys(&b, "stripe").await.unwrap(),
            vec!["api_key".to_owned(), "port".to_owned()]
        );
        fake.secrets
            .lock()
            .unwrap()
            .get_mut("stripe")
            .unwrap()
            .push(Some(r#"{"api_key":"sk_2"}"#.into()));
        let second = gcp
            .resolve_ref(&b, "stripe", "api_key", None)
            .await
            .unwrap();
        assert_eq!(
            (second.value.expose(), second.version.as_str()),
            ("sk_2", "2")
        );
        let pinned = gcp
            .resolve_ref(&b, "stripe", "api_key", Some("1"))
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

        // Destroyed, never there, not a number, no such field, no such secret.
        fake.secrets.lock().unwrap().get_mut("stripe").unwrap()[0] = None;
        assert!(is_not_found(
            gcp.resolve_ref(&b, "stripe", "api_key", Some("1")).await
        ));
        assert!(is_not_found(
            gcp.resolve_ref(&b, "stripe", "api_key", Some("9")).await
        ));
        assert!(is_not_found(
            gcp.resolve_ref(&b, "stripe", "api_key", Some("latest"))
                .await
        ));
        assert!(is_not_found(
            gcp.resolve_ref(&b, "stripe", "missing", None).await
        ));
        assert!(is_not_found(
            gcp.resolve_ref(&b, "nowhere", "k", None).await
        ));
        assert!(
            gcp.resolve_ref(&b, "a/../b", "k", None).await.is_err(),
            "a secret's name is one segment"
        );
    }

    /// A missing, unusable or refused key file is the binding's problem, said as such; a changed
    /// credential never reuses the token made with the one before.
    #[tokio::test]
    async fn a_bad_credential_is_the_bindings_problem() {
        let (fake, gcp) = start().await;
        fake.secrets
            .lock()
            .unwrap()
            .insert("plain".into(), vec![Some("just-text".into())]);
        let good = binding(Some(account("reader@my-project.iam.gserviceaccount.com")));
        assert_eq!(
            gcp.resolve_ref(&good, "plain", "value", None)
                .await
                .unwrap()
                .value
                .expose(),
            "just-text"
        );
        for credential in [
            None,
            Some("not json".to_owned()),
            Some(json!({ "client_email": "x@y", "private_key": "not a key" }).to_string()),
            Some(account("someone-else@my-project.iam.gserviceaccount.com")),
        ] {
            let refused = gcp
                .resolve_ref(&binding(credential), "plain", "value", None)
                .await;
            assert!(
                matches!(refused, Err(SecretsError::TokenUnavailable(_))),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_binding_names_a_project_only() {
        assert!(bound(&json!({ "project": "my-project" })).is_ok());
        for bad in [
            json!({}),
            json!({ "project": "" }),
            json!({ "project": "a/b" }),
            json!({ "project": "my-project", "token_uri": "https://evil.example" }),
        ] {
            assert!(bound(&bad).is_err(), "{bad}");
        }
    }
}
