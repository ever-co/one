//! `secrets-aws` — AWS Secrets Manager and Systems Manager Parameter Store as an **external
//! secret manager** a workspace binds (spec 030 / H09 decision 19). Read by reference only:
//! Ever One never stores a value here and never writes one there.
//!
//! A binding's settings: `{"region": "eu-central-1"}`, and `"service": "ssm"` for Parameter Store
//! (`secretsmanager` by default). Its credential is an access key as JSON:
//! `{"access_key_id": "…", "secret_access_key": "…"}` (`"session_token"` for temporary ones).
//!
//! A reference `ext:<binding>/<path>#<key>`:
//!
//! - **Secrets Manager**: `<path>` is the secret's name; `<key>` a field of its JSON, or `value`
//!   for a secret that is one text. The version is the secret's `VersionId`.
//! - **Parameter Store**: `<path>` is the parameter's name without its leading `/`; the version
//!   is the parameter's number.
//!
//! Requests are signed with Signature Version 4 and go only to `*.amazonaws.com` (the plugin's
//! declared hosts) or to the operator's `api_base` (a private endpoint, a stand-in in tests).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_crypto::sigv4;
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
    id: PluginId::new("secrets-aws"),
    name: "AWS secrets",
    version: "0.1.0",
    description: "AWS Secrets Manager and Parameter Store, bound by a workspace and read by reference.",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["*.amazonaws.com"],
    env: &[],
    storage: &[],
};

/// Which AWS service a binding reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Service {
    #[default]
    SecretsManager,
    Ssm,
}

impl Service {
    const fn host_prefix(self) -> &'static str {
        match self {
            Self::SecretsManager => "secretsmanager",
            Self::Ssm => "ssm",
        }
    }

    const fn target(self) -> &'static str {
        match self {
            Self::SecretsManager => "secretsmanager.GetSecretValue",
            Self::Ssm => "AmazonSSM.GetParameter",
        }
    }
}

/// A binding's own settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    region: String,
    #[serde(default)]
    service: Service,
}

/// A binding's credential.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AwsCredential {
    access_key_id: String,
    secret_access_key: String,
    #[serde(default)]
    session_token: Option<String>,
}

fn invalid(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::invalid(message.into()))
}

fn not_found(message: impl Into<String>) -> SecretsError {
    SecretsError::Other(OneError::not_found(message.into()))
}

fn upstream(message: impl std::fmt::Display) -> SecretsError {
    SecretsError::Other(OneError::Upstream {
        service: "aws".into(),
        message: message.to_string(),
    })
}

fn bound(config: &Value) -> Result<Bound, SecretsError> {
    let bound: Bound = serde_json::from_value(config.clone())
        .map_err(|e| invalid(format!("invalid-binding: {e}")))?;
    let region = &bound.region;
    if region.is_empty()
        || region.len() > 32
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(invalid(
            "invalid-binding: `region` is an AWS region (`eu-central-1`)",
        ));
    }
    Ok(bound)
}

/// The manager.
pub struct AwsManager {
    http: reqwest::Client,
    /// The operator's endpoint for every call (a private endpoint; a stand-in in tests).
    api_base: Option<String>,
}

impl AwsManager {
    /// A manager calling through `http`; `api_base` replaces the regional endpoints.
    #[must_use]
    pub fn new(http: reqwest::Client, api_base: Option<String>) -> Self {
        Self { http, api_base }
    }

    /// One signed JSON call of `service`; the answer's body.
    async fn call(
        &self,
        binding: &ExternalBinding,
        bound: &Bound,
        body: &Value,
    ) -> Result<Value, SecretsError> {
        let Some(credential) = &binding.credential else {
            return Err(SecretsError::TokenUnavailable(
                "the binding has no access key".into(),
            ));
        };
        let key: AwsCredential = serde_json::from_str(credential.expose()).map_err(|_| {
            SecretsError::TokenUnavailable(
                "the binding's credential is not an access key: \
                 {\"access_key_id\": …, \"secret_access_key\": …}"
                    .into(),
            )
        })?;
        let url = self.api_base.clone().unwrap_or_else(|| {
            format!(
                "https://{}.{}.amazonaws.com",
                bound.service.host_prefix(),
                bound.region
            )
        });
        let url = reqwest::Url::parse(&format!("{}/", url.trim_end_matches('/')))
            .map_err(|_| upstream("the endpoint is not a URL"))?;
        // The `Host` the client sends: the port only when it is not the scheme's own.
        let host = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            (None, _) => return Err(upstream("the endpoint has no host")),
        };
        let payload = body.to_string();
        let amz_date = amz_date(time::OffsetDateTime::now_utc());
        let mut headers = vec![
            ("host".to_owned(), host),
            ("x-amz-date".to_owned(), amz_date.clone()),
            ("x-amz-target".to_owned(), bound.service.target().to_owned()),
            (
                "content-type".to_owned(),
                "application/x-amz-json-1.1".to_owned(),
            ),
        ];
        if let Some(token) = &key.session_token {
            headers.push(("x-amz-security-token".to_owned(), token.clone()));
        }
        let credentials = sigv4::Credentials {
            access_key: &key.access_key_id,
            secret_key: &key.secret_access_key,
            region: &bound.region,
        };
        let authorization = credentials.authorization_for(
            bound.service.host_prefix(),
            &sigv4::Request {
                method: "POST",
                path: "/",
                query: &[],
                headers: &headers,
                payload_sha256: &sigv4::sha256_hex(payload.as_bytes()),
            },
            &amz_date,
        );
        let mut request = self.http.post(url).header("authorization", authorization);
        for (name, value) in headers.iter().filter(|(name, _)| name != "host") {
            request = request.header(name, value);
        }
        let response = request
            .body(payload)
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        let status = response.status().as_u16();
        let answer = response.json::<Value>().await.unwrap_or(Value::Null);
        if status == 200 {
            return Ok(answer);
        }
        // `__type` is `Namespace#Name` or `Name`.
        let kind = answer["__type"]
            .as_str()
            .map(|t| t.rsplit('#').next().unwrap_or(t).to_owned())
            .unwrap_or_default();
        match kind.as_str() {
            "ResourceNotFoundException" | "ParameterNotFound" | "ParameterVersionNotFound" => {
                Err(not_found("no such secret, or no such version of it"))
            }
            "AccessDeniedException"
            | "UnrecognizedClientException"
            | "InvalidSignatureException"
            | "InvalidClientTokenId"
            | "ExpiredTokenException"
            | "IncompleteSignature" => Err(SecretsError::TokenUnavailable(
                "AWS refused the binding's access key".into(),
            )),
            _ if matches!(status, 401 | 403) => Err(SecretsError::TokenUnavailable(
                "AWS refused the binding's access key".into(),
            )),
            _ => Err(upstream(format!("status {status} {kind}"))),
        }
    }

    /// The secret's text and its version.
    async fn read(
        &self,
        binding: &ExternalBinding,
        path: &str,
        version: Option<&str>,
    ) -> Result<(String, String), SecretsError> {
        let bound = bound(&binding.config)?;
        if path.is_empty() {
            return Err(invalid("an AWS reference names a secret before `#`"));
        }
        match bound.service {
            Service::SecretsManager => {
                let mut body = json!({ "SecretId": path });
                if let Some(version) = version {
                    body["VersionId"] = Value::String(version.to_owned());
                }
                let answer = self.call(binding, &bound, &body).await?;
                let text = answer["SecretString"].as_str().ok_or_else(|| {
                    invalid("the secret is binary: only text secrets can be referenced")
                })?;
                let version = answer["VersionId"]
                    .as_str()
                    .ok_or_else(|| upstream("the answer has no version"))?;
                Ok((text.to_owned(), version.to_owned()))
            }
            Service::Ssm => {
                // A pinned parameter version is a number; anything else was never one.
                let name = match version {
                    Some(v) if v.parse::<u64>().is_ok() => format!("/{path}:{v}"),
                    Some(_) => return Err(not_found("no such version of the parameter")),
                    None => format!("/{path}"),
                };
                let answer = self
                    .call(
                        binding,
                        &bound,
                        &json!({ "Name": name, "WithDecryption": true }),
                    )
                    .await?;
                let text = answer["Parameter"]["Value"]
                    .as_str()
                    .ok_or_else(|| upstream("the answer has no value"))?;
                let version = match &answer["Parameter"]["Version"] {
                    Value::Number(n) => n.to_string(),
                    _ => return Err(upstream("the answer has no version")),
                };
                Ok((text.to_owned(), version))
            }
        }
    }
}

/// `YYYYMMDDTHHMMSSZ`.
fn amz_date(now: time::OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

fn not_a_store(what: &str) -> SecretsError {
    SecretsError::Unsupported(format!(
        "a bound AWS account is read by reference only: it cannot {what}"
    ))
}

#[async_trait]
impl SecretsBackend for AwsManager {
    fn id(&self) -> &'static str {
        ever_one_secrets_api::ids::AWS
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
pub struct AwsSecretsPlugin;

impl AwsSecretsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Every call goes here instead of the regional endpoints (a private endpoint, a stand-in).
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
impl Plugin for AwsSecretsPlugin {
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
            .register(Arc::new(AwsManager::new(http, settings.api_base)))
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
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, StatusCode};
    use axum::{Json, Router, extract::State, routing::post};
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_secrets_api::{ExternalBinding, SecretValue, SecretsBackend as _, SecretsError};
    use serde_json::{Value, json};

    use super::{AwsManager, amz_date, bound};

    /// A stand-in for both services: it answers by `X-Amz-Target`, keeps every version, and
    /// refuses a request that is not signed for the service it names.
    #[derive(Clone, Default)]
    struct Fake {
        /// name → versions, oldest first.
        secrets: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    }

    async fn serve(
        State(fake): State<Fake>,
        headers: HeaderMap,
        body: String,
    ) -> (StatusCode, Json<Value>) {
        // AWS's own content type (`application/x-amz-json-1.1`) is not `application/json`.
        let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        let target = text("x-amz-target");
        let service = if target.starts_with("AmazonSSM") {
            "ssm"
        } else {
            "secretsmanager"
        };
        let signed = text("authorization");
        if !signed.starts_with("AWS4-HMAC-SHA256 Credential=AKIAFAKE/")
            || !signed.contains(&format!("/eu-central-1/{service}/aws4_request"))
            || !signed.contains("x-amz-target")
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "__type": "InvalidSignatureException" })),
            );
        }
        let secrets = fake.secrets.lock().unwrap();
        if service == "ssm" {
            let name = body["Name"].as_str().unwrap_or_default();
            let (name, version) = match name.rsplit_once(':') {
                Some((n, v)) => (n, v.parse::<usize>().ok()),
                None => (name, None),
            };
            let Some(versions) = secrets.get(name.trim_start_matches('/')) else {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "__type": "ParameterNotFound" })),
                );
            };
            let version = version.unwrap_or(versions.len());
            return match versions.get(version.wrapping_sub(1)) {
                Some(value) => (
                    StatusCode::OK,
                    Json(json!({ "Parameter": { "Value": value, "Version": version } })),
                ),
                None => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "__type": "ParameterVersionNotFound" })),
                ),
            };
        }
        let missing = (
            StatusCode::BAD_REQUEST,
            Json(json!({ "__type": "com.amazonaws.secretsmanager#ResourceNotFoundException" })),
        );
        let Some(versions) = secrets.get(body["SecretId"].as_str().unwrap_or_default()) else {
            return missing;
        };
        let index = match body["VersionId"].as_str() {
            Some(id) => id
                .strip_prefix("ver-")
                .and_then(|n| n.parse::<usize>().ok()),
            None => Some(versions.len()),
        };
        match index.and_then(|i| versions.get(i.wrapping_sub(1)).map(|v| (i, v))) {
            Some((i, value)) => (
                StatusCode::OK,
                Json(json!({ "SecretString": value, "VersionId": format!("ver-{i}") })),
            ),
            None => missing,
        }
    }

    async fn start() -> (Fake, AwsManager) {
        let fake = Fake::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = Router::new()
            .route("/", post(serve))
            .with_state(fake.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (
            fake.clone(),
            AwsManager::new(reqwest::Client::new(), Some(base)),
        )
    }

    fn binding(service: &str, credential: Option<&str>) -> ExternalBinding {
        ExternalBinding {
            id: "sbd_test".into(),
            workspace: WorkspaceId::new(),
            backend: "aws".into(),
            config: json!({ "region": "eu-central-1", "service": service }),
            credential: credential.map(SecretValue::new),
        }
    }

    const KEY: &str = r#"{"access_key_id":"AKIAFAKE","secret_access_key":"secret"}"#;

    fn is_not_found<T>(r: Result<T, SecretsError>) -> bool {
        matches!(r.err(), Some(SecretsError::Other(OneError::NotFound(_))))
    }

    /// Spec 030 A-H09-9 (the stand-in): Secrets Manager resolves a JSON field at the pinned
    /// version, a new version has a new id, and a version that never was is "not found".
    #[tokio::test]
    async fn secrets_manager_resolves_fields_at_pinned_versions() {
        let (fake, aws) = start().await;
        fake.secrets.lock().unwrap().insert(
            "prod/stripe".into(),
            vec![r#"{"api_key":"sk_1","port":8443}"#.into()],
        );
        let b = binding("secretsmanager", Some(KEY));
        let first = aws
            .resolve_ref(&b, "prod/stripe", "api_key", None)
            .await
            .unwrap();
        assert_eq!(first.value.expose(), "sk_1");
        assert_eq!(first.version, "ver-1");
        assert_eq!(
            aws.resolve_ref(&b, "prod/stripe", "port", None)
                .await
                .unwrap()
                .value
                .expose(),
            "8443"
        );
        assert_eq!(
            aws.list_keys(&b, "prod/stripe").await.unwrap(),
            vec!["api_key".to_owned(), "port".to_owned()]
        );
        fake.secrets
            .lock()
            .unwrap()
            .get_mut("prod/stripe")
            .unwrap()
            .push(r#"{"api_key":"sk_2"}"#.into());
        let second = aws
            .resolve_ref(&b, "prod/stripe", "api_key", None)
            .await
            .unwrap();
        assert_eq!(
            (second.value.expose(), second.version.as_str()),
            ("sk_2", "ver-2")
        );
        let pinned = aws
            .resolve_ref(&b, "prod/stripe", "api_key", Some("ver-1"))
            .await
            .unwrap();
        assert_eq!(
            pinned.value.expose(),
            "sk_1",
            "a rollback reads what it pinned"
        );
        assert!(is_not_found(
            aws.resolve_ref(&b, "prod/stripe", "api_key", Some("ver-9"))
                .await
        ));
        assert!(is_not_found(
            aws.resolve_ref(&b, "prod/stripe", "missing", None).await
        ));
        assert!(is_not_found(
            aws.resolve_ref(&b, "nowhere", "k", None).await
        ));
        // A secret that is one text is read under `value`.
        fake.secrets
            .lock()
            .unwrap()
            .insert("plain".into(), vec!["just-text".into()]);
        assert_eq!(
            aws.resolve_ref(&b, "plain", "value", None)
                .await
                .unwrap()
                .value
                .expose(),
            "just-text"
        );
        assert_eq!(
            aws.list_keys(&b, "plain").await.unwrap(),
            vec!["value".to_owned()]
        );
    }

    /// Parameter Store: numbered versions, the leading `/` added, signed for `ssm`.
    #[tokio::test]
    async fn parameter_store_resolves_numbered_versions() {
        let (fake, aws) = start().await;
        fake.secrets.lock().unwrap().insert(
            "app/db_url".into(),
            vec!["postgres://one".into(), "postgres://two".into()],
        );
        let b = binding("ssm", Some(KEY));
        let now = aws
            .resolve_ref(&b, "app/db_url", "value", None)
            .await
            .unwrap();
        assert_eq!(
            (now.value.expose(), now.version.as_str()),
            ("postgres://two", "2")
        );
        let pinned = aws
            .resolve_ref(&b, "app/db_url", "value", Some("1"))
            .await
            .unwrap();
        assert_eq!(pinned.value.expose(), "postgres://one");
        assert!(is_not_found(
            aws.resolve_ref(&b, "app/db_url", "value", Some("7")).await
        ));
        assert!(is_not_found(
            aws.resolve_ref(&b, "app/db_url", "value", Some("ver-1"))
                .await
        ));
    }

    /// A missing or unusable access key is the binding's problem, said as such.
    #[tokio::test]
    async fn a_bad_credential_is_the_bindings_problem() {
        let (_, aws) = start().await;
        for credential in [
            None,
            Some("not json"),
            Some(r#"{"access_key_id":"AKIAOTHER","secret_access_key":"x"}"#),
        ] {
            let refused = aws
                .resolve_ref(
                    &binding("secretsmanager", credential),
                    "prod/stripe",
                    "k",
                    None,
                )
                .await;
            assert!(
                matches!(refused, Err(SecretsError::TokenUnavailable(_))),
                "{credential:?}: {refused:?}"
            );
        }
    }

    #[test]
    fn a_binding_names_a_region_and_a_service() {
        assert!(bound(&json!({ "region": "eu-central-1" })).is_ok());
        assert!(bound(&json!({ "region": "us-east-1", "service": "ssm" })).is_ok());
        for bad in [
            json!({}),
            json!({ "region": "" }),
            json!({ "region": "EU-CENTRAL-1" }),
            json!({ "region": "eu.evil.example/" }),
            json!({ "region": "eu-central-1", "service": "s3" }),
            json!({ "region": "eu-central-1", "endpoint": "https://evil.example" }),
        ] {
            assert!(bound(&bad).is_err(), "{bad}");
        }
        let at = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        assert_eq!(amz_date(at), "20270115T080000Z");
    }
}
