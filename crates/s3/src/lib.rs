//! `ever-one-s3` — an S3-compatible object store client without an SDK (spec 036 / H15
//! decision 3): SigV4 from `ever-one-crypto`, presigned multipart uploads, ranged reads, listing,
//! versions, copies and deletes.
//!
//! It is the provisioner's archive client (spec 019) moved out so backups can share it, with the
//! same behaviour: callers never hold a credential beyond the [`Secrets`] they hand in, errors
//! never carry a credential or a presigned URL, and objects stream (the HTTP client must have no
//! total timeout). `storage-s3` stays apart: its contract is for small objects.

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

use bytes::Bytes;
use ever_one_crypto::sigv4::{self, Credentials, EMPTY_SHA256, Request};
use time::OffsetDateTime;

/// Where a bucket is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// What errors call the store (never a secret).
    pub name: String,
    /// `https://s3.example.com` (`http` for a local double).
    pub endpoint: String,
    /// The SigV4 region.
    pub region: String,
    /// The bucket.
    pub bucket: String,
    /// Path-style addressing (`/bucket/key`); else virtual-hosted (`bucket.host/key`).
    pub path_style: bool,
}

/// The keys a store signs with, read at each request (so a rotated key takes effect at once).
pub trait Secrets: Send + Sync {
    /// `(access key id, secret access key)`.
    ///
    /// # Errors
    /// Why they are not available (never the values).
    fn keys(&self) -> Result<(String, String), S3Error>;
}

/// Fixed keys (tests, or keys opened from a sealed column for one call).
pub struct StaticSecrets {
    access_key: String,
    secret_key: String,
}

impl StaticSecrets {
    /// The keys.
    #[must_use]
    pub fn new(access_key: impl Into<String>, secret_key: impl Into<String>) -> Self {
        Self {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
        }
    }
}

impl std::fmt::Debug for StaticSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticSecrets").finish_non_exhaustive()
    }
}

impl Secrets for StaticSecrets {
    fn keys(&self) -> Result<(String, String), S3Error> {
        Ok((self.access_key.clone(), self.secret_key.clone()))
    }
}

/// A store failure (never with credentials or a presigned URL in it); `.1` is true when the store
/// refused the request itself (a 4xx other than 404): retrying it will not help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Error(pub String, pub bool);

impl S3Error {
    /// A failure that may pass.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into(), false)
    }
}

impl std::fmt::Display for S3Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for S3Error {}

/// One version (or delete marker) of an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectVersion {
    /// The key.
    pub key: String,
    /// The version id.
    pub version_id: String,
}

/// One object of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// The key.
    pub key: String,
    /// Its size in bytes.
    pub size: u64,
}

/// An S3-compatible store.
pub struct Client {
    /// What errors call it.
    pub name: String,
    http: reqwest::Client,
    endpoint: Endpoint,
    secrets: Arc<dyn Secrets>,
    scheme: String,
    host: String,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("name", &self.name)
            .field("host", &self.host)
            .field("bucket", &self.endpoint.bucket)
            .finish_non_exhaustive()
    }
}

fn amz_date(at: OffsetDateTime) -> String {
    at.format(time::macros::format_description!(
        "[year][month][day]T[hour][minute][second]Z"
    ))
    .unwrap_or_default()
}

/// The text of every `<tag>…</tag>` in `xml`, unescaped (S3's answers are flat enough for this).
#[must_use]
pub fn tags(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        let inner = &after[..end];
        // An element holding elements is read again by its children's tags, so it stays as it is
        // (decoded once, by the leaf); a leaf's text never holds a raw `<`.
        out.push(if inner.contains('<') {
            inner.to_owned()
        } else {
            unescape(inner)
        });
        rest = &after[end + close.len()..];
    }
    out
}

/// Decodes the five named entities and numeric ones (`&#34;`, `&#x22;`) in one pass; anything
/// else stays as it is.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let decoded = tail.find(';').filter(|&j| j <= 12).and_then(|j| {
            let name = &tail[1..j];
            let c = match name {
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                _ => {
                    let code = if let Some(hex) =
                        name.strip_prefix("#x").or_else(|| name.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        name.strip_prefix('#').and_then(|d| d.parse::<u32>().ok())
                    };
                    code.and_then(char::from_u32)
                }
            };
            c.map(|c| (c, j))
        });
        if let Some((c, j)) = decoded {
            out.push(c);
            rest = &tail[j + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

impl Client {
    /// A store over `http` (a client without a total timeout: objects stream for minutes),
    /// signing with `secrets`.
    ///
    /// # Errors
    /// An endpoint that is not a URL with a host.
    pub fn new(
        http: reqwest::Client,
        endpoint: Endpoint,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Self, String> {
        let url = reqwest::Url::parse(&endpoint.endpoint)
            .map_err(|e| format!("store `{}`: {e}", endpoint.name))?;
        let host = url
            .host_str()
            .ok_or_else(|| format!("store `{}`: no host", endpoint.name))?;
        let host = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_owned(),
        };
        let host = if endpoint.path_style {
            host
        } else {
            format!("{}.{host}", endpoint.bucket)
        };
        Ok(Self {
            name: endpoint.name.clone(),
            http,
            scheme: url.scheme().to_owned(),
            host,
            endpoint,
            secrets,
        })
    }

    /// Where this store is.
    #[must_use]
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The encoded path of a key (`/bucket/key` path-style, `/key` virtual-hosted).
    fn path(&self, key: &str) -> String {
        let key = sigv4::uri_encode(key, true);
        if self.endpoint.path_style {
            format!("/{}/{key}", sigv4::uri_encode(&self.endpoint.bucket, false))
        } else {
            format!("/{key}")
        }
    }

    fn bucket_path(&self) -> String {
        if self.endpoint.path_style {
            format!("/{}", sigv4::uri_encode(&self.endpoint.bucket, false))
        } else {
            "/".to_owned()
        }
    }

    /// A header-signed request; `signed` are extra `x-amz-*` headers (signed, as S3 requires).
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(String, String)],
        signed: &[(String, String)],
        body: Bytes,
    ) -> Result<reqwest::RequestBuilder, S3Error> {
        let (access, secret) = self.secrets.keys()?;
        let creds = Credentials {
            access_key: &access,
            secret_key: &secret,
            region: &self.endpoint.region,
        };
        let date = amz_date(OffsetDateTime::now_utc());
        let payload = if body.is_empty() {
            EMPTY_SHA256.to_owned()
        } else if body.len() > 64 * 1024 {
            // A part is many MiB: hash it off the async threads.
            let part = body.clone();
            tokio::task::spawn_blocking(move || sigv4::sha256_hex(&part))
                .await
                .map_err(|_| S3Error::new("hashing a part stopped"))?
        } else {
            sigv4::sha256_hex(&body)
        };
        let mut headers = vec![
            ("host".to_owned(), self.host.clone()),
            ("x-amz-content-sha256".to_owned(), payload.clone()),
            ("x-amz-date".to_owned(), date.clone()),
        ];
        headers.extend(signed.iter().cloned());
        let authorization = creds.authorization(
            &Request {
                method: method.as_str(),
                path,
                query,
                headers: &headers,
                payload_sha256: &payload,
            },
            &date,
        );
        let mut url = format!("{}://{}{path}", self.scheme, self.host);
        if !query.is_empty() {
            url.push('?');
            url.push_str(&sigv4::canonical_query(query));
        }
        let mut request = self
            .http
            .request(method, url)
            .header("authorization", authorization)
            .header("x-amz-date", date)
            .header("x-amz-content-sha256", payload);
        for (name, value) in signed {
            request = request.header(name.as_str(), value.as_str());
        }
        Ok(request.body(body))
    }

    async fn go(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response, S3Error> {
        request.send().await.map_err(|e| {
            S3Error::new(format!(
                "store `{}` unreachable: {}",
                self.name,
                e.without_url()
            ))
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(String, String)],
        body: Bytes,
    ) -> Result<reqwest::Response, S3Error> {
        let request = self.send(method, path, query, &[], body).await?;
        self.go(request).await
    }

    async fn ok(
        &self,
        response: reqwest::Response,
        what: &str,
    ) -> Result<reqwest::Response, S3Error> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let code = tags(&body, "Code").into_iter().next().unwrap_or_default();
        Err(S3Error(
            format!("store `{}` answered {status} {code} to {what}", self.name),
            status.is_client_error() && status != reqwest::StatusCode::NOT_FOUND,
        ))
    }

    /// `CreateMultipartUpload` → the upload id.
    ///
    /// # Errors
    /// The store's.
    pub async fn create_multipart(&self, key: &str) -> Result<String, S3Error> {
        let r = self
            .call(
                reqwest::Method::POST,
                &self.path(key),
                &q(&[("uploads", "")]),
                Bytes::new(),
            )
            .await?;
        let body = self
            .ok(r, "CreateMultipartUpload")
            .await?
            .text()
            .await
            .unwrap_or_default();
        tags(&body, "UploadId")
            .into_iter()
            .next()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| S3Error::new("CreateMultipartUpload answered no UploadId"))
    }

    /// A presigned URL for `method` on `key` with the operation's own parameters.
    fn presigned(
        &self,
        method: &str,
        key: &str,
        extra: &[(String, String)],
        ttl: Duration,
    ) -> Result<String, S3Error> {
        let (access, secret) = self.secrets.keys()?;
        let creds = Credentials {
            access_key: &access,
            secret_key: &secret,
            region: &self.endpoint.region,
        };
        let path = self.path(key);
        let query = creds.presign(
            method,
            &self.host,
            &path,
            extra,
            &amz_date(OffsetDateTime::now_utc()),
            ttl.as_secs().clamp(1, 604_800),
        );
        Ok(format!("{}://{}{path}?{query}", self.scheme, self.host))
    }

    /// The presigned `UploadPart` URL of one part.
    ///
    /// # Errors
    /// The keys'.
    pub fn presign_part(
        &self,
        key: &str,
        upload_id: &str,
        part: u32,
        ttl: Duration,
    ) -> Result<String, S3Error> {
        self.presigned(
            "PUT",
            key,
            &q(&[("partNumber", &part.to_string()), ("uploadId", upload_id)]),
            ttl,
        )
    }

    /// A presigned `GetObject` URL.
    ///
    /// # Errors
    /// The keys'.
    pub fn presign_get(&self, key: &str, ttl: Duration) -> Result<String, S3Error> {
        self.presigned("GET", key, &[], ttl)
    }

    /// A presigned `PutObject` URL (one object, at most 5 GiB).
    ///
    /// # Errors
    /// The keys'.
    pub fn presign_put(&self, key: &str, ttl: Duration) -> Result<String, S3Error> {
        self.presigned("PUT", key, &[], ttl)
    }

    /// Every uploaded part: `(number, etag)`, in order (`ListParts`, followed across pages).
    ///
    /// # Errors
    /// The store's.
    pub async fn list_parts(
        &self,
        key: &str,
        upload_id: &str,
    ) -> Result<Vec<(u32, String)>, S3Error> {
        let mut parts = Vec::new();
        let mut marker = String::new();
        loop {
            let mut query = q(&[("uploadId", upload_id)]);
            if !marker.is_empty() {
                query.push(("part-number-marker".to_owned(), marker.clone()));
            }
            let r = self
                .call(reqwest::Method::GET, &self.path(key), &query, Bytes::new())
                .await?;
            let body = self
                .ok(r, "ListParts")
                .await?
                .text()
                .await
                .unwrap_or_default();
            for part in tags(&body, "Part") {
                let n = tags(&part, "PartNumber")
                    .first()
                    .and_then(|n| n.trim().parse::<u32>().ok());
                let etag = tags(&part, "ETag").into_iter().next();
                if let (Some(n), Some(etag)) = (n, etag) {
                    parts.push((n, etag));
                }
            }
            let truncated = tags(&body, "IsTruncated")
                .first()
                .is_some_and(|t| t == "true");
            let next = tags(&body, "NextPartNumberMarker").into_iter().next();
            match next {
                Some(n) if truncated && n != marker => marker = n,
                _ => break,
            }
        }
        parts.sort_by_key(|(n, _)| *n);
        parts.dedup_by_key(|(n, _)| *n);
        Ok(parts)
    }

    /// `CompleteMultipartUpload` with `parts`.
    ///
    /// # Errors
    /// The store's, including a 200 answer with an `<Error>` body.
    pub async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<(), S3Error> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (n, etag) in parts {
            body.push_str("<Part><PartNumber>");
            body.push_str(&n.to_string());
            body.push_str("</PartNumber><ETag>");
            body.push_str(&escape(etag));
            body.push_str("</ETag></Part>");
        }
        body.push_str("</CompleteMultipartUpload>");
        let r = self
            .call(
                reqwest::Method::POST,
                &self.path(key),
                &q(&[("uploadId", upload_id)]),
                Bytes::from(body),
            )
            .await?;
        // S3 may answer 200 with an `<Error>` body for a failed completion.
        let text = self
            .ok(r, "CompleteMultipartUpload")
            .await?
            .text()
            .await
            .unwrap_or_default();
        if text.contains("<Error>") {
            let code = tags(&text, "Code").into_iter().next().unwrap_or_default();
            return Err(S3Error::new(format!(
                "CompleteMultipartUpload failed: {code}"
            )));
        }
        Ok(())
    }

    /// `AbortMultipartUpload` (best effort).
    pub async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let _ = self
            .call(
                reqwest::Method::DELETE,
                &self.path(key),
                &q(&[("uploadId", upload_id)]),
                Bytes::new(),
            )
            .await;
    }

    /// `UploadPart` from Ever One itself → its `ETag`.
    ///
    /// # Errors
    /// The store's.
    pub async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part: u32,
        body: Bytes,
    ) -> Result<String, S3Error> {
        let r = self
            .call(
                reqwest::Method::PUT,
                &self.path(key),
                &q(&[("partNumber", &part.to_string()), ("uploadId", upload_id)]),
                body,
            )
            .await?;
        let r = self.ok(r, "UploadPart").await?;
        r.headers()
            .get("etag")
            .and_then(|e| e.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| S3Error::new("UploadPart answered no ETag"))
    }

    /// `HeadObject` → its size, `None` when absent.
    ///
    /// # Errors
    /// The store's.
    pub async fn head(&self, key: &str) -> Result<Option<u64>, S3Error> {
        let r = self
            .call(reqwest::Method::HEAD, &self.path(key), &[], Bytes::new())
            .await?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let r = self.ok(r, "HeadObject").await?;
        Ok(r.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok()))
    }

    /// `GetObject`, streaming.
    ///
    /// # Errors
    /// The store's.
    pub async fn get(&self, key: &str) -> Result<reqwest::Response, S3Error> {
        let r = self
            .call(reqwest::Method::GET, &self.path(key), &[], Bytes::new())
            .await?;
        self.ok(r, "GetObject").await
    }

    /// `GetObject` of the bytes `start..=end` (inclusive, as `Range` counts them), streaming.
    ///
    /// # Errors
    /// The store's.
    pub async fn get_range(
        &self,
        key: &str,
        start: u64,
        end: u64,
    ) -> Result<reqwest::Response, S3Error> {
        let request = self
            .send(
                reqwest::Method::GET,
                &self.path(key),
                &[],
                &[],
                Bytes::new(),
            )
            .await?
            .header("range", format!("bytes={start}-{end}"));
        let r = self.go(request).await?;
        self.ok(r, "GetObject (range)").await
    }

    /// `PutObject` of a small object.
    ///
    /// # Errors
    /// The store's.
    pub async fn put(&self, key: &str, body: Bytes) -> Result<(), S3Error> {
        let r = self
            .call(reqwest::Method::PUT, &self.path(key), &[], body)
            .await?;
        self.ok(r, "PutObject").await.map(|_| ())
    }

    /// `DeleteObject` of the current version (an absent object is no error).
    ///
    /// # Errors
    /// The store's.
    pub async fn delete(&self, key: &str) -> Result<(), S3Error> {
        let r = self
            .call(reqwest::Method::DELETE, &self.path(key), &[], Bytes::new())
            .await?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.ok(r, "DeleteObject").await.map(|_| ())
    }

    /// `CopyObject` within this bucket, server-side. S3 copies at most 5 GiB this way: a caller
    /// copies a larger object part by part.
    ///
    /// # Errors
    /// The store's, including a 200 answer with an `<Error>` body.
    pub async fn copy(&self, from: &str, to: &str) -> Result<(), S3Error> {
        let source = format!(
            "/{}/{}",
            sigv4::uri_encode(&self.endpoint.bucket, false),
            sigv4::uri_encode(from, true)
        );
        let request = self
            .send(
                reqwest::Method::PUT,
                &self.path(to),
                &[],
                &[("x-amz-copy-source".to_owned(), source)],
                Bytes::new(),
            )
            .await?;
        let r = self.go(request).await?;
        let text = self
            .ok(r, "CopyObject")
            .await?
            .text()
            .await
            .unwrap_or_default();
        if text.contains("<Error>") {
            let code = tags(&text, "Code").into_iter().next().unwrap_or_default();
            return Err(S3Error::new(format!("CopyObject failed: {code}")));
        }
        Ok(())
    }

    /// Every object under `prefix` with its size (`ListObjectsV2`, across pages).
    ///
    /// # Errors
    /// The store's.
    pub async fn list(&self, prefix: &str) -> Result<Vec<Object>, S3Error> {
        let mut out = Vec::new();
        let mut token = String::new();
        loop {
            let mut query = q(&[("list-type", "2"), ("prefix", prefix)]);
            if !token.is_empty() {
                query.push(("continuation-token".to_owned(), token.clone()));
            }
            let r = self
                .call(
                    reqwest::Method::GET,
                    &self.bucket_path(),
                    &query,
                    Bytes::new(),
                )
                .await?;
            let body = self
                .ok(r, "ListObjectsV2")
                .await?
                .text()
                .await
                .unwrap_or_default();
            for entry in tags(&body, "Contents") {
                let key = tags(&entry, "Key").into_iter().next();
                let size = tags(&entry, "Size")
                    .first()
                    .and_then(|s| s.trim().parse::<u64>().ok());
                if let (Some(key), Some(size)) = (key, size) {
                    out.push(Object { key, size });
                }
            }
            let truncated = tags(&body, "IsTruncated")
                .first()
                .is_some_and(|t| t == "true");
            let next = tags(&body, "NextContinuationToken")
                .into_iter()
                .next()
                .unwrap_or_default();
            if !truncated || next.is_empty() || next == token {
                break;
            }
            token = next;
        }
        Ok(out)
    }

    /// Every version and delete marker under `prefix` (`ListObjectVersions`, across pages).
    ///
    /// # Errors
    /// The store's.
    pub async fn list_versions(&self, prefix: &str) -> Result<Vec<ObjectVersion>, S3Error> {
        let mut out = Vec::new();
        let (mut key_marker, mut version_marker) = (String::new(), String::new());
        loop {
            let mut query = q(&[("versions", ""), ("prefix", prefix)]);
            if !key_marker.is_empty() {
                query.push(("key-marker".to_owned(), key_marker.clone()));
                query.push(("version-id-marker".to_owned(), version_marker.clone()));
            }
            let r = self
                .call(
                    reqwest::Method::GET,
                    &self.bucket_path(),
                    &query,
                    Bytes::new(),
                )
                .await?;
            let body = self
                .ok(r, "ListObjectVersions")
                .await?
                .text()
                .await
                .unwrap_or_default();
            for tag in ["Version", "DeleteMarker"] {
                for entry in tags(&body, tag) {
                    let key = tags(&entry, "Key").into_iter().next();
                    let version = tags(&entry, "VersionId").into_iter().next();
                    if let (Some(key), Some(version_id)) = (key, version) {
                        out.push(ObjectVersion { key, version_id });
                    }
                }
            }
            let truncated = tags(&body, "IsTruncated")
                .first()
                .is_some_and(|t| t == "true");
            let next_key = tags(&body, "NextKeyMarker")
                .into_iter()
                .next()
                .unwrap_or_default();
            let next_version = tags(&body, "NextVersionIdMarker")
                .into_iter()
                .next()
                .unwrap_or_default();
            if !truncated
                || next_key.is_empty()
                || (next_key == key_marker && next_version == version_marker)
            {
                break;
            }
            key_marker = next_key;
            version_marker = next_version;
        }
        Ok(out)
    }

    /// Every multipart upload still open under `prefix`: `(key, upload id)`
    /// (`ListMultipartUploads`, across pages).
    ///
    /// # Errors
    /// The store's.
    pub async fn list_multipart(&self, prefix: &str) -> Result<Vec<(String, String)>, S3Error> {
        let mut out = Vec::new();
        let (mut key_marker, mut id_marker) = (String::new(), String::new());
        loop {
            let mut query = q(&[("uploads", ""), ("prefix", prefix)]);
            if !key_marker.is_empty() {
                query.push(("key-marker".to_owned(), key_marker.clone()));
                query.push(("upload-id-marker".to_owned(), id_marker.clone()));
            }
            let r = self
                .call(
                    reqwest::Method::GET,
                    &self.bucket_path(),
                    &query,
                    Bytes::new(),
                )
                .await?;
            let body = self
                .ok(r, "ListMultipartUploads")
                .await?
                .text()
                .await
                .unwrap_or_default();
            for upload in tags(&body, "Upload") {
                let key = tags(&upload, "Key").into_iter().next();
                let id = tags(&upload, "UploadId").into_iter().next();
                if let (Some(key), Some(id)) = (key, id) {
                    out.push((key, id));
                }
            }
            let truncated = tags(&body, "IsTruncated")
                .first()
                .is_some_and(|t| t == "true");
            let next_key = tags(&body, "NextKeyMarker")
                .into_iter()
                .next()
                .unwrap_or_default();
            let next_id = tags(&body, "NextUploadIdMarker")
                .into_iter()
                .next()
                .unwrap_or_default();
            if !truncated || next_key.is_empty() || (next_key == key_marker && next_id == id_marker)
            {
                break;
            }
            key_marker = next_key;
            id_marker = next_id;
        }
        Ok(out)
    }

    /// `DeleteObject` of one version (permanent).
    ///
    /// # Errors
    /// The store's.
    pub async fn delete_version(&self, key: &str, version_id: &str) -> Result<(), S3Error> {
        let r = self
            .call(
                reqwest::Method::DELETE,
                &self.path(key),
                &q(&[("versionId", version_id)]),
                Bytes::new(),
            )
            .await?;
        if r.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        self.ok(r, "DeleteObject").await.map(|_| ())
    }

    /// What the bucket says of itself (`GetBucketVersioning`, `GetObjectLockConfiguration`) and
    /// the store's clock. A store that does not answer one of them (it does not implement it, or
    /// the keys may not read it) leaves it `None`.
    ///
    /// # Errors
    /// The store unreachable.
    pub async fn bucket_facts(&self) -> Result<BucketFacts, S3Error> {
        let r = self
            .call(
                reqwest::Method::GET,
                &self.bucket_path(),
                &q(&[("versioning", "")]),
                Bytes::new(),
            )
            .await?;
        let server_time = r
            .headers()
            .get("date")
            .and_then(|d| d.to_str().ok())
            .and_then(http_date);
        let versioning = if r.status().is_success() {
            let body = r.text().await.unwrap_or_default();
            // Never enabled: no `Status`; suspended: `Suspended`.
            Some(
                tags(&body, "Status")
                    .first()
                    .is_some_and(|s| s == "Enabled"),
            )
        } else {
            None
        };
        let r = self
            .call(
                reqwest::Method::GET,
                &self.bucket_path(),
                &q(&[("object-lock", "")]),
                Bytes::new(),
            )
            .await?;
        let object_lock_days = if r.status().is_success() {
            let body = r.text().await.unwrap_or_default();
            let number = |tag: &str| {
                tags(&body, tag)
                    .first()
                    .and_then(|n| n.trim().parse::<u32>().ok())
            };
            number("Days").or_else(|| number("Years").map(|y| y.saturating_mul(365)))
        } else {
            None
        };
        Ok(BucketFacts {
            versioning,
            object_lock_days,
            server_time,
        })
    }
}

/// What [`Client::bucket_facts`] found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BucketFacts {
    /// Whether the bucket keeps versions (`None`: the store does not say).
    pub versioning: Option<bool>,
    /// The bucket's default object-lock retention, in days (`None`: none).
    pub object_lock_days: Option<u32>,
    /// The store's clock (its `Date` header, Unix seconds).
    pub server_time: Option<i64>,
}

/// An HTTP date (`Tue, 01 Dec 2026 10:00:00 GMT`) as Unix seconds.
fn http_date(text: &str) -> Option<i64> {
    let format = time::macros::format_description!(
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT"
    );
    time::PrimitiveDateTime::parse(text.trim(), format)
        .ok()
        .map(|t| t.assume_utc().unix_timestamp())
}

#[cfg(test)]
mod tests;
