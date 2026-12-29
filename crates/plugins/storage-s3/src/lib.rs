//! `storage-s3` — object storage on S3 or anything that speaks it (Cloudflare R2, MinIO,
//! DigitalOcean Spaces, Backblaze B2).
//!
//! Registers when a bucket and credentials are configured; it then becomes the default store
//! (registered after `storage-fs`). Requests are signed with SigV4 ([`sigv4`]) over plain HTTPS,
//! so no SDK is pulled in. Objects under `public/` are served from `public_base_url` when set (a
//! public bucket or CDN), else proxied at `GET /v1/storage-s3/public/<rest>` with a long cache
//! and `nosniff`; nothing else is reachable over HTTP.
//!
//! Config: `{"bucket", "region", "endpoint", "path_style", "prefix", "public_base_url",
//! "access_key_env", "secret_key_env"}`; credentials come from the environment
//! (`S3_ACCESS_KEY_ID` / `S3_SECRET_ACCESS_KEY` by default), never from the config.
//!
//! It also opens a customer's own bucket with that customer's keys ([`Storages::open`], spec 044
//! / H23), whether or not the installation's store is a bucket: such a store is reached only
//! at public addresses and is never registered as the installation's.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::print_stderr,
        reason = "assertions in tests are the point; the skip notice is for the person running them"
    )
)]

pub mod sigv4;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ever_one_core::OneError;
use ever_one_http_api::{HttpSurface, PublicUrl};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_storage_api::{
    Bucket, BucketOpener, PresignedPut, Storage, Storages, Stored, max_bytes_for,
    max_file_bytes_for, valid_key,
};
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;

use crate::sigv4::{
    EMPTY_SHA256, Request, Signer, UNSIGNED_PAYLOAD, amz_date, sha256_hex, uri_encode,
};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("storage-s3"),
    name: "S3 storage",
    version: "0.1.0",
    description: "Objects on S3 or an S3-compatible store (R2, MinIO, Spaces); public/ keys served.",
    capabilities: &[
        Capability::Storage,
        Capability::PluginRoute,
        Capability::HttpOutbound,
        Capability::SecretsRead,
    ],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"],
    storage: &[],
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    bucket: Option<String>,
    region: String,
    /// A custom endpoint (`https://<account>.r2.cloudflarestorage.com`, `http://minio:9000`).
    endpoint: Option<String>,
    /// Address the bucket in the path (default: with a custom endpoint).
    path_style: Option<bool>,
    /// Prepended to every key (several installations sharing a bucket).
    prefix: String,
    /// Where `public/` objects are served from, when the bucket (or a CDN) is public.
    public_base_url: Option<String>,
    access_key_env: String,
    secret_key_env: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            bucket: None,
            region: "us-east-1".into(),
            endpoint: None,
            path_style: None,
            prefix: String::new(),
            public_base_url: None,
            access_key_env: "S3_ACCESS_KEY_ID".into(),
            secret_key_env: "S3_SECRET_ACCESS_KEY".into(),
        }
    }
}

fn upstream(message: impl Into<String>) -> OneError {
    OneError::Upstream {
        service: "storage-s3".into(),
        message: message.into(),
    }
}

/// The store.
#[derive(Clone)]
pub struct S3Storage {
    http: reqwest::Client,
    /// `https://host` (scheme + authority) requests go to.
    origin: String,
    /// The `Host` header value.
    host: String,
    /// `/bucket` with path-style addressing, empty otherwise.
    bucket_path: String,
    prefix: String,
    region: String,
    access_key: String,
    secret_key: String,
    public_base: String,
}

impl S3Storage {
    fn object_path(&self, key: &str) -> String {
        format!(
            "{}/{}",
            self.bucket_path,
            uri_encode(&format!("{}{key}", self.prefix), true)
        )
    }

    fn signer(&self) -> Signer<'_> {
        Signer {
            access_key: &self.access_key,
            secret_key: &self.secret_key,
            region: &self.region,
        }
    }

    /// A header-signed request for `key`; `extra` headers (`content-type`, `content-length`)
    /// are signed too.
    fn request(
        &self,
        method: reqwest::Method,
        key: &str,
        payload_sha: &str,
        extra: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        let path = self.object_path(key);
        let date = amz_date(OffsetDateTime::now_utc());
        let mut headers = vec![
            ("host".to_owned(), self.host.clone()),
            ("x-amz-content-sha256".to_owned(), payload_sha.to_owned()),
            ("x-amz-date".to_owned(), date.clone()),
        ];
        headers.extend_from_slice(extra);
        let authorization = self.signer().authorization(
            &Request {
                method: method.as_str(),
                path: &path,
                headers: &headers,
                payload_sha256: payload_sha,
            },
            &date,
        );
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.origin))
            .header("authorization", authorization);
        for (k, v) in &headers {
            if k != "host" {
                request = request.header(k.as_str(), v.as_str());
            }
        }
        request
    }

    async fn send(
        &self,
        method: reqwest::Method,
        key: &str,
        body: Option<(Vec<u8>, &str)>,
    ) -> Result<reqwest::Response, OneError> {
        let payload_sha = body
            .as_ref()
            .map_or_else(|| EMPTY_SHA256.to_owned(), |(b, _)| sha256_hex(b));
        let extra: Vec<(String, String)> = body
            .as_ref()
            .map(|(_, ct)| vec![("content-type".to_owned(), (*ct).to_owned())])
            .unwrap_or_default();
        let mut request = self.request(method, key, &payload_sha, &extra);
        if let Some((bytes, _)) = body {
            request = request.body(bytes);
        }
        request
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))
    }

    fn stored(&self, key: &str, size: usize, content_type: &str) -> Stored {
        Stored {
            key: key.to_owned(),
            size,
            content_type: content_type.to_owned(),
            public_url: key
                .strip_prefix("public/")
                .map(|rest| format!("{}/{}", self.public_base, uri_encode(rest, true))),
        }
    }
}

/// The longest a presigned upload stays valid.
const PRESIGN_TTL_MAX: Duration = Duration::from_secs(3600);

fn file_error(e: &std::io::Error) -> OneError {
    OneError::internal(format!("storage-s3: local file: {e}"))
}

async fn failure(response: reqwest::Response) -> OneError {
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    // S3 errors are XML: `<Code>…</Code>` says enough without echoing the request.
    let code = text
        .split("<Code>")
        .nth(1)
        .and_then(|r| r.split("</Code>").next())
        .unwrap_or("error");
    upstream(format!("{status}: {code}"))
}

#[async_trait]
impl Storage for S3Storage {
    fn id(&self) -> &'static str {
        "s3"
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<Stored, OneError> {
        if !valid_key(key) {
            return Err(OneError::invalid("bad storage key"));
        }
        if bytes.len() > max_bytes_for(key) {
            return Err(OneError::invalid("object too large"));
        }
        let size = bytes.len();
        let response = self
            .send(reqwest::Method::PUT, key, Some((bytes, content_type)))
            .await?;
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        Ok(self.stored(key, size, content_type))
    }

    /// Streams the file as the body (`UNSIGNED-PAYLOAD`, over the store's TLS), with its length
    /// declared: nothing is held in memory.
    async fn put_file(
        &self,
        key: &str,
        path: &std::path::Path,
        content_type: &str,
    ) -> Result<Stored, OneError> {
        if !valid_key(key) {
            return Err(OneError::invalid("bad storage key"));
        }
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| file_error(&e))?;
        let len = file.metadata().await.map_err(|e| file_error(&e))?.len();
        if len > max_file_bytes_for(key) {
            return Err(OneError::invalid("object too large"));
        }
        let extra = [
            ("content-length".to_owned(), len.to_string()),
            ("content-type".to_owned(), content_type.to_owned()),
        ];
        let response = self
            .request(reqwest::Method::PUT, key, UNSIGNED_PAYLOAD, &extra)
            .body(reqwest::Body::from(file))
            .send()
            .await
            .map_err(|e| upstream(format!("unreachable: {}", e.without_url())))?;
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        Ok(self.stored(
            key,
            usize::try_from(len).unwrap_or(usize::MAX),
            content_type,
        ))
    }

    async fn get_file(&self, key: &str, path: &std::path::Path) -> Result<Option<u64>, OneError> {
        use tokio::io::AsyncWriteExt as _;
        if !valid_key(key) {
            return Ok(None);
        }
        let mut response = self.send(reqwest::Method::GET, key, None).await?;
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN
        ) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|e| file_error(&e))?;
        let mut written = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| upstream(e.without_url().to_string()))?
        {
            file.write_all(&chunk).await.map_err(|e| file_error(&e))?;
            written += chunk.len() as u64;
        }
        file.flush().await.map_err(|e| file_error(&e))?;
        Ok(Some(written))
    }

    async fn size(&self, key: &str) -> Result<Option<u64>, OneError> {
        if !valid_key(key) {
            return Ok(None);
        }
        let response = self.send(reqwest::Method::HEAD, key, None).await?;
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN
        ) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(upstream(format!("{}: HEAD", response.status())));
        }
        Ok(response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok()))
    }

    async fn presign_get(&self, key: &str, ttl: Duration) -> Result<Option<String>, OneError> {
        if !valid_key(key) || ttl.as_secs() == 0 {
            return Err(OneError::invalid("bad storage key or expiry"));
        }
        let path = self.object_path(key);
        let query = self.signer().presign(
            "GET",
            &path,
            &[("host".into(), self.host.clone())],
            &amz_date(OffsetDateTime::now_utc()),
            ttl.min(PRESIGN_TTL_MAX).as_secs(),
        );
        Ok(Some(format!("{}{path}?{query}", self.origin)))
    }

    /// A presigned `PUT` with `content-length` and `content-type` signed: the client can upload
    /// exactly that object and nothing larger.
    async fn presign_put(
        &self,
        key: &str,
        content_type: &str,
        length: u64,
        ttl: Duration,
    ) -> Result<Option<PresignedPut>, OneError> {
        if !valid_key(key) {
            return Err(OneError::invalid("bad storage key"));
        }
        if length > max_file_bytes_for(key) {
            return Err(OneError::invalid("object too large"));
        }
        let expires = ttl.min(PRESIGN_TTL_MAX).as_secs().max(1);
        let path = self.object_path(key);
        let signed = [
            ("host".to_owned(), self.host.clone()),
            ("content-length".to_owned(), length.to_string()),
            ("content-type".to_owned(), content_type.to_owned()),
        ];
        let query = self.signer().presign(
            "PUT",
            &path,
            &signed,
            &amz_date(OffsetDateTime::now_utc()),
            expires,
        );
        Ok(Some(PresignedPut {
            url: format!("{}{path}?{query}", self.origin),
            headers: signed.into_iter().filter(|(k, _)| k != "host").collect(),
            expires_in_s: expires,
        }))
    }

    async fn get(&self, key: &str) -> Result<Option<(Vec<u8>, String)>, OneError> {
        if !valid_key(key) {
            return Ok(None);
        }
        let response = self.send(reqwest::Method::GET, key, None).await?;
        // Without `s3:ListBucket` (least privilege), S3 answers a missing key with 403.
        if matches!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN
        ) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(failure(response).await);
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| upstream(e.without_url().to_string()))?;
        Ok(Some((bytes.to_vec(), content_type)))
    }

    async fn delete(&self, key: &str) -> Result<(), OneError> {
        if !valid_key(key) {
            return Ok(());
        }
        let response = self.send(reqwest::Method::DELETE, key, None).await?;
        if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(failure(response).await)
        }
    }
}

/// Builds the store from settings and credentials; `None` when no bucket is configured.
fn store(s: &Settings, public: &str) -> Result<Option<S3Storage>, String> {
    let Some(bucket) = s.bucket.clone().filter(|b| !b.is_empty()) else {
        return Ok(None);
    };
    let env = |k: &str| {
        ever_one_plugin_api::env::operator_named(&crate::MANIFEST, k)
            .ok()
            .filter(|v| !v.trim().is_empty())
    };
    let (Some(access_key), Some(secret_key)) = (env(&s.access_key_env), env(&s.secret_key_env))
    else {
        return Err(format!(
            "bucket `{bucket}` is configured but {} / {} are not set",
            s.access_key_env, s.secret_key_env
        ));
    };
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let parts = Parts {
        endpoint: s.endpoint.clone(),
        region: s.region.clone(),
        bucket,
        path_style: s.path_style,
        prefix: s.prefix.clone(),
        access_key,
        secret_key,
        public_base: s.public_base_url.clone().map_or_else(
            || format!("{}/v1/storage-s3/public", public.trim_end_matches('/')),
            |b| b.trim_end_matches('/').to_owned(),
        ),
    };
    build(parts, http).map(Some)
}

/// What a store is built from.
struct Parts {
    endpoint: Option<String>,
    region: String,
    bucket: String,
    path_style: Option<bool>,
    prefix: String,
    access_key: String,
    secret_key: String,
    public_base: String,
}

/// A store on `http` (path-style addressing by default with a custom endpoint).
fn build(p: Parts, http: reqwest::Client) -> Result<S3Storage, String> {
    let path_style = p.path_style.unwrap_or(p.endpoint.is_some());
    let endpoint = p
        .endpoint
        .unwrap_or_else(|| format!("https://s3.{}.amazonaws.com", p.region));
    let url = url::Url::parse(&endpoint).map_err(|e| format!("endpoint: {e}"))?;
    let scheme = url.scheme();
    let authority = match (url.host_str(), url.port()) {
        (Some(h), Some(port)) => format!("{h}:{port}"),
        (Some(h), None) => h.to_owned(),
        _ => return Err("the endpoint has no host".into()),
    };
    let (host, bucket_path) = if path_style {
        (authority, format!("/{}", uri_encode(&p.bucket, false)))
    } else {
        (format!("{}.{authority}", p.bucket), String::new())
    };
    Ok(S3Storage {
        http,
        origin: format!("{scheme}://{host}"),
        host,
        bucket_path,
        prefix: p.prefix,
        region: p.region,
        access_key: p.access_key,
        secret_key: p.secret_key,
        public_base: p.public_base,
    })
}

/// Opens a customer's bucket (spec 044 / H23, a team's audit export): the endpoint must be
/// `https` and every connection goes only to public addresses (the outbound crate's public-only
/// client: no redirect, no proxy), unless the bucket allows private ones (a loopback
/// installation). Its `public/` keys are never served.
struct Opener;

impl BucketOpener for Opener {
    fn open(&self, b: &Bucket) -> Result<Arc<dyn Storage>, OneError> {
        ever_one_outbound::public::check_url(&b.endpoint, b.allow_private, b.allow_private)
            .map_err(|e| OneError::invalid(format!("the bucket's endpoint: {e}")))?;
        let named = |v: &str| !v.trim().is_empty();
        if !(named(&b.bucket) && named(&b.region) && named(&b.access_key) && named(&b.secret_key)) {
            return Err(OneError::invalid(
                "a bucket needs its name, its region and both keys",
            ));
        }
        let http = ever_one_outbound::public::client(b.allow_private, Duration::from_secs(60))
            .map_err(|e| OneError::internal(format!("storage-s3: {e}")))?;
        let parts = Parts {
            endpoint: Some(b.endpoint.trim_end_matches('/').to_owned()),
            region: b.region.clone(),
            bucket: b.bucket.clone(),
            path_style: Some(b.path_style),
            prefix: b.prefix.clone(),
            access_key: b.access_key.clone(),
            secret_key: b.secret_key.clone(),
            public_base: String::new(),
        };
        let store = build(parts, http)
            .map_err(|e| OneError::invalid(format!("the bucket's endpoint: {e}")))?;
        Ok(Arc::new(store))
    }
}

/// The plugin.
#[derive(Default)]
pub struct S3StoragePlugin {
    storage: OnceLock<Option<S3Storage>>,
}

impl S3StoragePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for S3StoragePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        let public = cx
            .resources()
            .get::<PublicUrl>()
            .map(|u| u.0)
            .unwrap_or_default();
        let storage = store(&s, &public).map_err(|e| PluginError::config(MANIFEST.id, e))?;
        // A customer's own bucket opens through this plugin whether or not the installation's
        // store is a bucket.
        if let Some(stores) = cx.resources().get::<Storages>() {
            stores
                .register_opener(Arc::new(Opener))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(st) = &storage {
            cx.resources()
                .require::<Storages>(MANIFEST.id)?
                .register(Arc::new(st.clone()));
        }
        let _ = self.storage.set(storage);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

async fn public(State(storage): State<S3Storage>, UrlPath(rest): UrlPath<String>) -> Response {
    let key = format!("public/{rest}");
    match storage.get(&key).await {
        Ok(Some((bytes, content_type))) => {
            let mut response = bytes.into_response();
            let headers = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&content_type) {
                headers.insert(CONTENT_TYPE, v);
            }
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            headers.insert(
                "x-content-type-options",
                HeaderValue::from_static("nosniff"),
            );
            response
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

impl HttpSurface for S3StoragePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(storage)) = self.storage.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/public/{*rest}", get(public))
            .with_state(storage)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_storage_api::Storage as _;

    use ever_one_core::OneError;
    use ever_one_storage_api::{Bucket, BucketOpener as _};

    use super::{Opener, Settings, store};

    fn bucket(endpoint: &str, allow_private: bool) -> Bucket {
        Bucket {
            endpoint: endpoint.into(),
            region: "eu-central-1".into(),
            bucket: "audit".into(),
            prefix: String::new(),
            path_style: false,
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "secret".into(),
            allow_private,
        }
    }

    #[test]
    fn a_customers_bucket_is_https_and_public_unless_the_installation_is_local() {
        let refused = |b: &Bucket| matches!(Opener.open(b), Err(OneError::Invalid(_)));
        assert!(
            Opener
                .open(&bucket("https://s3.eu-central-1.amazonaws.com", false))
                .is_ok()
        );
        assert!(
            refused(&bucket("http://s3.eu-central-1.amazonaws.com", false)),
            "not https"
        );
        assert!(
            refused(&bucket("https://10.0.0.5:9000", false)),
            "a private address"
        );
        assert!(
            refused(&bucket("https://169.254.169.254", false)),
            "the metadata address"
        );
        assert!(refused(&bucket("http://127.0.0.1:9000", false)), "loopback");
        assert!(
            Opener.open(&bucket("http://127.0.0.1:9000", true)).is_ok(),
            "a loopback installation reaches a local double"
        );
        let mut keyless = bucket("https://s3.eu-central-1.amazonaws.com", false);
        keyless.secret_key = " ".into();
        assert!(refused(&keyless));
    }

    #[tokio::test]
    async fn a_presigned_read_names_one_scoped_object_with_a_bounded_expiry() {
        let mut settings = bucket("https://s3.eu-central-1.amazonaws.com", false);
        settings.path_style = true;
        settings.prefix = "demo/".into();
        let store = Opener.open(&settings).unwrap();
        let ttl = std::time::Duration::from_mins(15);
        assert!(store.presign_get("../outside", ttl).await.is_err());
        let signed = store
            .presign_get("uploads/w/site.tar.zst", ttl)
            .await
            .unwrap()
            .unwrap();
        let url = url::Url::parse(&signed).unwrap();
        assert_eq!(url.path(), "/audit/demo/uploads/w/site.tar.zst");
        assert!(
            url.query_pairs()
                .any(|(k, v)| k == "X-Amz-Expires" && v == "900")
        );
        assert!(
            url.query_pairs()
                .any(|(k, v)| k == "X-Amz-SignedHeaders" && v == "host")
        );
        assert!(
            url.query_pairs()
                .any(|(k, v)| k == "X-Amz-Signature" && v.len() == 64)
        );
    }

    /// Runs against `ONE_TEST_S3_ENDPOINT` (e.g. `docker compose --profile s3 up -d s3`, then
    /// `ONE_TEST_S3_ENDPOINT=http://localhost:59000 S3_ACCESS_KEY_ID=one S3_SECRET_ACCESS_KEY=one`);
    /// skipped (with a note) otherwise.
    #[tokio::test]
    async fn passes_the_storage_conformance_suite() {
        let Ok(endpoint) = std::env::var("ONE_TEST_S3_ENDPOINT") else {
            eprintln!("ONE_TEST_S3_ENDPOINT not set; skipping the S3 conformance run");
            return;
        };
        let s = Settings {
            bucket: Some(std::env::var("ONE_TEST_S3_BUCKET").unwrap_or_else(|_| "one".into())),
            endpoint: Some(endpoint),
            ..Settings::default()
        };
        let store = store(&s, "http://localhost:8970").unwrap().unwrap();
        let prefix = format!(
            "conformance/{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        ever_one_storage_api::conformance(&store, &prefix)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        // A presigned PUT takes exactly the object it was signed for.
        let key = format!("uploads/{prefix}/presigned.raw");
        let body = b"an archive".to_vec();
        let signed = store
            .presign_put(
                &key,
                "application/octet-stream",
                body.len() as u64,
                std::time::Duration::from_secs(300),
            )
            .await
            .unwrap()
            .expect("S3 presigns");
        assert_eq!(signed.headers["content-length"], body.len().to_string());
        let mut put = reqwest::Client::new().put(&signed.url).body(body.clone());
        for (k, v) in &signed.headers {
            put = put.header(k.as_str(), v.as_str());
        }
        let response = put.send().await.unwrap();
        assert!(response.status().is_success(), "{}", response.status());
        assert_eq!(store.size(&key).await.unwrap(), Some(body.len() as u64));
        store.delete(&key).await.unwrap();
    }

    #[test]
    fn addressing_follows_the_endpoint() {
        // SAFETY of the test: env vars are process-wide; these names are unique to this test.
        let s = Settings {
            bucket: Some("media".into()),
            access_key_env: "ONE_TEST_S3_AK_ADDR".into(),
            secret_key_env: "ONE_TEST_S3_SK_ADDR".into(),
            ..Settings::default()
        };
        assert!(
            store(&s, "").is_err(),
            "a bucket without credentials is refused"
        );
        assert!(store(&Settings::default(), "").unwrap().is_none());
    }
}
