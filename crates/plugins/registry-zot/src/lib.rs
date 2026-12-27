//! `registry-zot` — the built-in image registry (spec 032 / H11 decision 27): zot (Apache-2.0;
//! OCI distribution 1.1 with referrers, deduplication, garbage collection, S3 storage), configured
//! by One, its authentication One's token server.
//!
//! - **The provider** of kind `builtin` (flavour `builtin`) in the
//!   [`ImageRegistries`] slot opens the built-in registry's row as a
//!   [`Distribution`](ever_one_oci::Distribution): delete, referrers, token authentication and
//!   tag listing. Its grants are tokens minted through the [`RegistryTokens`] slot (the `registry`
//!   plugin's token key, the token server's), living as long as asked up to an hour, for exactly
//!   the scopes asked, with the registry's host as their audience: no round trip.
//! - **Where One reaches it:** `url` (`http://zot:5000` inside the installation), else
//!   `https://<its host>`. The HTTP client can reach only that host; copies from other registries
//!   (mirroring) go through a client that reaches only public addresses, and follow a blob's
//!   redirect by hand, each hop checked the same way.
//! - **Its configuration:** [`zot_config`] writes zot's `config.json` (filesystem or S3 storage,
//!   deduplication, garbage collection after an hour, bearer authentication against the token
//!   server) and [`certificate`] the certificate zot trusts the tokens with, made from the token
//!   key.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_image_registry_api::{
    Capabilities, Flavour, ImageRegistries, ImageRegistry, RegistryConfig, RegistryError,
    RegistryGrant, RegistryProvider, RegistryTokens, RepoScope,
};
use ever_one_oci::{Client, Distribution, Grants, UrlCheck};
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("registry-zot"),
    name: "Built-in image registry",
    version: "0.1.0",
    description: "The built-in image registry: zot, its grants tokens signed with the installation's token key.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The provider kind the built-in registry's row names.
pub const KIND: &str = "builtin";

/// The subject (`sub`) of the grants this provider mints: the platform, for its builders, agents
/// and copies.
pub const SUBJECT: &str = "ever-one";

/// What zot does beyond push and pull.
pub const CAPABILITIES: Capabilities = Capabilities {
    delete: true,
    referrers: true,
    token_auth: true,
    webhooks: false,
    tag_listing: true,
    scoped_grants: true,
};

/// How long a call to the registry may take.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The plugin's configuration.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// Where One reaches the registry (`http://zot:5000`); else `https://<its host>`.
    url: Option<String>,
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let settings: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    if let Some(url) = &settings.url {
        check_url(url).map_err(|e| PluginError::config(MANIFEST.id, format!("url: {e}")))?;
    }
    Ok(settings)
}

/// An `http` or `https` URL with a host and no credentials.
fn check_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("an http or https URL".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("a URL with a host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("a URL without credentials".into());
    }
    Ok(())
}

/// The built-in registry's grants: tokens from the [`RegistryTokens`] slot, the registry's host as
/// their audience.
struct Minted {
    tokens: RegistryTokens,
    service: String,
}

#[async_trait]
impl Grants for Minted {
    async fn grant(
        &self,
        scopes: &[RepoScope],
        ttl: Duration,
    ) -> Result<RegistryGrant, RegistryError> {
        self.tokens.mint(&self.service, SUBJECT, scopes, ttl)
    }
}

/// The `builtin` provider.
struct Zot {
    tokens: RegistryTokens,
    url: Option<String>,
}

impl RegistryProvider for Zot {
    fn kind(&self) -> &str {
        KIND
    }

    fn label(&self) -> &'static str {
        "Built-in registry"
    }

    fn flavours(&self) -> &[Flavour] {
        &[Flavour::Builtin]
    }

    fn open(&self, config: &RegistryConfig) -> Result<Arc<dyn ImageRegistry>, RegistryError> {
        let url = self
            .url
            .clone()
            .unwrap_or_else(|| format!("https://{}", config.endpoint));
        let mut builder = ever_one_outbound::builder(&MANIFEST, [url.as_str()]).timeout(TIMEOUT);
        if let Some(pem) = &config.ca_bundle {
            let certificates = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
                .map_err(|e| RegistryError::Invalid(format!("the CA bundle: {e}")))?;
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        let http = builder
            .build()
            .map_err(|e| RegistryError::Failed(format!("the registry's HTTP client: {e}")))?;
        let upstream = ever_one_outbound::public::client(false, TIMEOUT)
            .map_err(|e| RegistryError::Failed(format!("the upstream HTTP client: {e}")))?;
        let check = UrlCheck::new(|url| {
            ever_one_outbound::public::check_url(url, false, false)
                .map(drop)
                .map_err(|e| e.to_string())
        });
        let grants = Arc::new(Minted {
            tokens: self.tokens.clone(),
            service: config.endpoint.clone(),
        });
        let registry = Distribution::new(
            Client::with_url(http, &config.endpoint, &url),
            CAPABILITIES,
            config.ca_bundle.clone(),
            grants,
        )
        .with_upstream(upstream, check);
        Ok(Arc::new(registry))
    }
}

/// The `builtin` provider: grants from `tokens`, the registry reached at `url` (else
/// `https://<its host>`).
#[must_use]
pub fn provider(tokens: RegistryTokens, url: Option<String>) -> Arc<dyn RegistryProvider> {
    Arc::new(Zot { tokens, url })
}

/// Where zot keeps its data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// A directory of the registry's host or volume.
    Filesystem {
        /// The directory (`/var/lib/registry`).
        root: String,
    },
    /// An S3-compatible bucket (hosted: in the customer capacity). Its credentials come from zot's
    /// environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`), never from this file.
    S3 {
        /// The bucket.
        bucket: String,
        /// Its region.
        region: String,
        /// Its endpoint, for a store that is not AWS (`https://s3.example.com`).
        endpoint: Option<String>,
        /// The prefix inside the bucket (`/registry`).
        root: String,
        /// The local directory zot keeps its metadata in.
        cache: String,
    },
}

/// What zot's configuration says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZotSettings {
    /// The registry's host (references name it; the tokens' audience and zot's `service`).
    pub host: String,
    /// The token server's URL (`https://api.example.com/v1/registry/token`), sent in the challenge.
    pub realm: String,
    /// Where zot reads the certificate of the token key ([`certificate`]).
    pub certificate_path: String,
    /// The port zot listens on.
    pub port: u16,
    /// Where zot keeps its data.
    pub storage: Storage,
}

/// zot's `config.json`: deduplication, garbage collection of what nothing references after an
/// hour (decision 30), bearer authentication against One's token server.
#[must_use]
pub fn zot_config(settings: &ZotSettings) -> Value {
    let mut storage = json!({
        "dedupe": true,
        "gc": true,
        "gcDelay": "1h",
        "gcInterval": "24h",
    });
    match &settings.storage {
        Storage::Filesystem { root } => {
            storage["rootDirectory"] = json!(root);
        }
        Storage::S3 {
            bucket,
            region,
            endpoint,
            root,
            cache,
        } => {
            storage["rootDirectory"] = json!(cache);
            let mut driver = json!({
                "name": "s3",
                "bucket": bucket,
                "region": region,
                "rootdirectory": root,
                "secure": true,
                "skipverify": false,
            });
            if let Some(endpoint) = endpoint {
                driver["regionendpoint"] = json!(endpoint);
            }
            storage["storageDriver"] = driver;
        }
    }
    json!({
        "distSpecVersion": "1.1.1",
        "storage": storage,
        "http": {
            "address": "0.0.0.0",
            "port": settings.port.to_string(),
            "realm": "Ever One",
            "auth": {
                "bearer": {
                    "realm": settings.realm,
                    "service": settings.host,
                    "cert": settings.certificate_path,
                },
            },
        },
        "log": { "level": "info" },
    })
}

/// The certificate zot trusts the tokens with (`http.auth.bearer.cert`): self-signed by the token
/// key (`ONE_REGISTRY_TOKEN_KEY`, PKCS#8 or PKCS#1 PEM), so its public key is the key's. PEM.
///
/// # Errors
/// A key that is not an RSA private key in PEM.
pub fn certificate(key_pem: &str) -> Result<String, String> {
    let pkcs8 = pkcs8_pem(key_pem)?;
    let key = rcgen::KeyPair::from_pem_and_sign_algo(&pkcs8, &rcgen::PKCS_RSA_SHA256)
        .map_err(|e| format!("the token key: {e}"))?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
        .map_err(|e| format!("the certificate: {e}"))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Ever One registry tokens");
    params
        .self_signed(&key)
        .map(|cert| cert.pem())
        .map_err(|e| format!("the certificate: {e}"))
}

/// The key as a PKCS#8 PEM (`PRIVATE KEY`): as given, or a PKCS#1 key (`RSA PRIVATE KEY`) wrapped.
/// `\n` escapes (an environment variable's) are read as line breaks.
fn pkcs8_pem(pem: &str) -> Result<String, String> {
    let pem = pem.replace("\\n", "\n");
    let begin = pem.find("-----BEGIN ").ok_or("the token key is not PEM")?;
    let rest = &pem[begin + 11..];
    let (label, rest) = rest.split_once("-----").ok_or("the token key is not PEM")?;
    let end = rest.find("-----END ").ok_or("the token key is not PEM")?;
    let body: String = rest[..end].chars().filter(|c| !c.is_whitespace()).collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| "the token key is not PEM")?;
    let der = match label {
        "PRIVATE KEY" => der,
        "RSA PRIVATE KEY" => {
            // PrivateKeyInfo { version 0, rsaEncryption with NULL parameters, the PKCS#1 key }.
            const VERSION_AND_ALGORITHM: [u8; 18] = [
                0x02, 0x01, 0x00, 0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01,
                0x01, 0x01, 0x05, 0x00,
            ];
            let mut body = VERSION_AND_ALGORITHM.to_vec();
            body.extend(der_element(0x04, &der));
            der_element(0x30, &body)
        }
        other => {
            return Err(format!(
                "the token key is a `{other}`, not an RSA private key"
            ));
        }
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(64)
        .filter_map(|c| std::str::from_utf8(c).ok())
        .collect();
    Ok(format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        lines.join("\n")
    ))
}

/// One DER element: `tag`, the definite length, `body`.
fn der_element(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match u8::try_from(body.len()) {
        Ok(n) if n < 0x80 => out.push(n),
        _ => {
            let len = body.len().to_be_bytes();
            let first = len.iter().position(|b| *b != 0).unwrap_or(len.len() - 1);
            let digits = &len[first..];
            out.push(0x80 | u8::try_from(digits.len()).unwrap_or(8));
            out.extend_from_slice(digits);
        }
    }
    out.extend_from_slice(body);
    out
}

/// The plugin: registers the `builtin` provider into the [`ImageRegistries`] slot.
#[derive(Debug, Default)]
pub struct RegistryZotPlugin;

impl RegistryZotPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for RegistryZotPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "maxLength": 300, "description": "Where One reaches the built-in registry (http://zot:5000 inside the installation); else https://<its host>." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let r = cx.resources();
        let tokens = r.require::<RegistryTokens>(MANIFEST.id)?;
        r.require::<ImageRegistries>(MANIFEST.id)?
            .register(provider(tokens, settings.url));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Storage, ZotSettings, certificate, check_url, pkcs8_pem, settings, zot_config};

    fn pkcs8() -> (String, Vec<u8>) {
        use aws_lc_rs::encoding::AsDer as _;
        use base64::Engine as _;
        let pair = aws_lc_rs::rsa::KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).unwrap();
        let der = pair.as_der().unwrap().as_ref().to_vec();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(&der)
        );
        (pem, der)
    }

    #[test]
    fn the_configuration_points_zot_at_the_token_server() {
        let mut s = ZotSettings {
            host: "registry.example.com".into(),
            realm: "https://api.example.com/v1/registry/token".into(),
            certificate_path: "/etc/zot/token.pem".into(),
            port: 5000,
            storage: Storage::Filesystem {
                root: "/var/lib/registry".into(),
            },
        };
        let c = zot_config(&s);
        assert_eq!(
            c["http"]["auth"]["bearer"],
            json!({
                "realm": "https://api.example.com/v1/registry/token",
                "service": "registry.example.com",
                "cert": "/etc/zot/token.pem",
            })
        );
        assert_eq!(c["http"]["port"], "5000");
        assert_eq!(c["storage"]["rootDirectory"], "/var/lib/registry");
        assert_eq!(c["storage"]["gc"], true);
        assert_eq!(c["storage"]["dedupe"], true);
        assert_eq!(c["storage"]["gcDelay"], "1h");
        assert!(c["storage"].get("storageDriver").is_none());
        s.storage = Storage::S3 {
            bucket: "images".into(),
            region: "eu-central-1".into(),
            endpoint: Some("https://s3.example.com".into()),
            root: "/registry".into(),
            cache: "/var/lib/registry".into(),
        };
        let c = zot_config(&s);
        let driver = &c["storage"]["storageDriver"];
        assert_eq!(driver["name"], "s3");
        assert_eq!(driver["bucket"], "images");
        assert_eq!(driver["regionendpoint"], "https://s3.example.com");
        assert!(
            driver.get("accesskey").is_none() && driver.get("secretkey").is_none(),
            "credentials come from zot's environment"
        );
    }

    #[test]
    fn the_certificate_carries_the_token_keys_public_key() {
        let (pem, der) = pkcs8();
        let signer = ever_one_crypto::RsaSigner::from_pem(&pem).unwrap();
        let cert = certificate(&pem).unwrap();
        assert!(cert.starts_with("-----BEGIN CERTIFICATE-----"), "{cert}");
        let cert_der = {
            use base64::Engine as _;
            let body: String = cert.lines().filter(|l| !l.starts_with("-----")).collect();
            base64::engine::general_purpose::STANDARD
                .decode(body)
                .unwrap()
        };
        let spki = signer.public_key_der();
        assert!(
            cert_der.windows(spki.len()).any(|w| w == spki.as_slice()),
            "the certificate's public key is the token key's"
        );

        // The same key as PKCS#1 (`RSA PRIVATE KEY`, the OCTET STRING inside PKCS#8) and with
        // `\n` escapes, as an environment variable holds it.
        let pkcs1 = &der[26..];
        let pkcs1_pem = {
            use base64::Engine as _;
            format!(
                "-----BEGIN RSA PRIVATE KEY-----\\n{}\\n-----END RSA PRIVATE KEY-----",
                base64::engine::general_purpose::STANDARD.encode(pkcs1)
            )
        };
        let wrapped = pkcs8_pem(&pkcs1_pem).unwrap();
        assert_eq!(
            ever_one_crypto::RsaSigner::from_pem(&wrapped)
                .unwrap()
                .kid(),
            signer.kid(),
            "PKCS#1 wrapped into PKCS#8 is the same key"
        );
        assert!(certificate(&pkcs1_pem).is_ok());
        assert!(certificate("not a key").is_err());
        assert!(
            certificate("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----").is_err()
        );
    }

    /// The built-in registry mints each grant for exactly its scopes (a token naming those
    /// repositories and actions), which is what lets untrusted builds push to it: builds refuse
    /// them on a registry whose grants do not narrow. Read from the
    /// registry the provider opens, as builds read it.
    #[test]
    fn the_built_in_registry_narrows_every_grant() {
        use ever_one_image_registry_api::{Flavour, RegistryConfig, RegistryTokens};

        let registry = super::provider(RegistryTokens::new(), Some("http://zot:5000".into()))
            .open(&RegistryConfig {
                id: "reg_builtin".into(),
                workspace: None,
                provider: super::KIND.into(),
                flavour: Flavour::Builtin,
                endpoint: "registry.example.com".into(),
                namespace: None,
                credential: None,
                ca_bundle: None,
            })
            .unwrap();
        assert!(
            registry.capabilities().scoped_grants,
            "the built-in registry mints a token for exactly a grant's scopes: untrusted builds \
             push to it, and the refusal and the docs send them there"
        );
    }

    #[test]
    fn the_url_is_http_or_https_without_credentials() {
        assert!(check_url("http://zot:5000").is_ok());
        assert!(check_url("https://registry.internal").is_ok());
        assert!(check_url("ftp://zot").is_err());
        assert!(check_url("http://user:pw@zot").is_err());
        assert!(check_url("zot:5000").is_err());
        assert!(settings(&json!({ "url": "http://zot:5000" })).is_ok());
        assert!(settings(&json!({ "url": "nope" })).is_err());
        assert!(settings(&json!({ "other": 1 })).is_err());
        assert!(settings(&serde_json::Value::Null).unwrap().url.is_none());
    }
}
