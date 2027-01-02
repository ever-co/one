//! An in-memory **S3-compatible object store** (spec 019 decision 17): the fake beside the
//! provisioner's `s3` archive client, the way the Hetzner and Proxmox doubles stand beside their
//! backends. Path-style addressing, SigV4 on every request (header-signed or presigned, checked
//! with the same canonicalisation the client uses), multipart uploads with S3's part-size rule,
//! versioning with delete markers, and `ListObjectVersions`. It never talks to a real store.

#![allow(
    clippy::format_push_string,
    clippy::single_match_else,
    reason = "a test double building small XML answers"
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use ever_one_crypto::sigv4::{self, Credentials, Request, UNSIGNED_PAYLOAD};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

use crate::lock;

/// The double's configuration.
#[derive(Debug, Clone)]
pub struct S3Config {
    /// The access key id it accepts.
    pub access_key: String,
    /// Its secret.
    pub secret_key: String,
    /// The signing region.
    pub region: String,
    /// The buckets that exist (versioning on).
    pub buckets: Vec<String>,
    /// S3's minimum size of every part but the last (5 MiB).
    pub min_part_size: usize,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            access_key: "s3-mock-access".to_owned(),
            secret_key: "s3-mock-secret".to_owned(),
            region: "us-east-1".to_owned(),
            buckets: vec!["ever-one-archive-test".to_owned()],
            min_part_size: 5 * 1024 * 1024,
        }
    }
}

/// One version of an object; `data: None` is a delete marker.
#[derive(Debug, Clone)]
struct Version {
    id: String,
    data: Option<Bytes>,
    etag: String,
    at: OffsetDateTime,
}

#[derive(Debug, Clone)]
struct Upload {
    bucket: String,
    key: String,
    parts: BTreeMap<u32, (String, Bytes)>,
}

#[derive(Debug, Default)]
struct S3State {
    /// `(bucket, key)` → versions, oldest first.
    objects: BTreeMap<(String, String), Vec<Version>>,
    uploads: BTreeMap<String, Upload>,
}

/// One version as a test sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectVersion {
    /// The key.
    pub key: String,
    /// The version id.
    pub version_id: String,
    /// A delete marker.
    pub delete_marker: bool,
    /// Bytes (0 for a marker).
    pub size: usize,
}

#[derive(Clone)]
struct Mock {
    config: Arc<S3Config>,
    state: Arc<Mutex<S3State>>,
    next: Arc<AtomicU64>,
    requests: Arc<AtomicU64>,
}

/// A running double.
#[derive(Clone)]
pub struct S3Mock {
    /// `http://127.0.0.1:<port>` (path-style: `<base_url>/<bucket>/<key>`).
    pub base_url: String,
    mock: Mock,
}

impl std::fmt::Debug for S3Mock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Mock")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl S3Mock {
    /// Starts the double on a free loopback port.
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn spawn(config: S3Config) -> std::io::Result<Self> {
        Self::spawn_on("127.0.0.1:0", config).await
    }

    /// Starts the double on `addr`.
    ///
    /// # Errors
    /// The socket cannot be bound.
    pub async fn spawn_on(addr: &str, config: S3Config) -> std::io::Result<Self> {
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let port = listener.local_addr()?.port();
        let mock = Mock {
            config: Arc::new(config),
            state: Arc::new(Mutex::new(S3State::default())),
            next: Arc::new(AtomicU64::new(1)),
            requests: Arc::new(AtomicU64::new(0)),
        };
        // Parts are 5 MiB and more: no 2 MiB request limit here (S3 takes 5 GiB per part).
        let router = Router::new()
            .fallback(handle)
            .layer(DefaultBodyLimit::disable())
            .with_state(mock.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            base_url: format!("http://127.0.0.1:{port}"),
            mock,
        })
    }

    /// The access key, its secret and the region (what a client is configured with).
    #[must_use]
    pub fn credentials(&self) -> (String, String, String) {
        (
            self.mock.config.access_key.clone(),
            self.mock.config.secret_key.clone(),
            self.mock.config.region.clone(),
        )
    }

    /// Every version and delete marker under `prefix` in `bucket`.
    #[must_use]
    pub fn versions(&self, bucket: &str, prefix: &str) -> Vec<ObjectVersion> {
        let st = lock(&self.mock.state);
        st.objects
            .iter()
            .filter(|((b, k), _)| b == bucket && k.starts_with(prefix))
            .flat_map(|((_, k), vs)| {
                vs.iter().map(|v| ObjectVersion {
                    key: k.clone(),
                    version_id: v.id.clone(),
                    delete_marker: v.data.is_none(),
                    size: v.data.as_ref().map_or(0, Bytes::len),
                })
            })
            .collect()
    }

    /// The latest version of an object, if it is not a delete marker.
    #[must_use]
    pub fn object(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        let st = lock(&self.mock.state);
        st.objects
            .get(&(bucket.to_owned(), key.to_owned()))
            .and_then(|vs| vs.last())
            .and_then(|v| v.data.as_ref().map(|d| d.to_vec()))
    }

    /// Replaces the latest version's bytes in place (a test's corruption at rest).
    pub fn tamper(&self, bucket: &str, key: &str, edit: impl FnOnce(&mut Vec<u8>)) {
        let mut st = lock(&self.mock.state);
        if let Some(v) = st
            .objects
            .get_mut(&(bucket.to_owned(), key.to_owned()))
            .and_then(|vs| vs.last_mut())
            && let Some(data) = &v.data
        {
            let mut bytes = data.to_vec();
            edit(&mut bytes);
            v.data = Some(Bytes::from(bytes));
        }
    }

    /// Requests served (authenticated or not).
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.mock.requests.load(Ordering::Relaxed)
    }

    /// Multipart uploads still open.
    #[must_use]
    pub fn open_uploads(&self) -> usize {
        lock(&self.mock.state).uploads.len()
    }

    /// Opens a multipart upload directly (a test standing in for Ever One's `POST …/exports`):
    /// answers the upload id.
    #[must_use]
    pub fn begin_upload(&self, bucket: &str, key: &str) -> String {
        let upload_id = format!("up-{}", self.mock.next.fetch_add(1, Ordering::Relaxed));
        lock(&self.mock.state).uploads.insert(
            upload_id.clone(),
            Upload {
                bucket: bucket.to_owned(),
                key: key.to_owned(),
                parts: BTreeMap::new(),
            },
        );
        upload_id
    }

    /// `count` presigned `UploadPart` URLs (parts 1…`count`) valid `ttl_s` seconds, signed with this
    /// double's own credentials the way the provisioner signs them.
    #[must_use]
    pub fn presign_parts(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        count: u32,
        ttl_s: u64,
    ) -> Vec<String> {
        (1..=count)
            .map(|n| {
                self.presign(
                    "PUT",
                    bucket,
                    key,
                    &[
                        ("partNumber".to_owned(), n.to_string()),
                        ("uploadId".to_owned(), upload_id.to_owned()),
                    ],
                    ttl_s,
                )
            })
            .collect()
    }

    /// A presigned `GetObject` URL valid `ttl_s` seconds.
    #[must_use]
    pub fn presign_get(&self, bucket: &str, key: &str, ttl_s: u64) -> String {
        self.presign("GET", bucket, key, &[], ttl_s)
    }

    fn presign(
        &self,
        method: &str,
        bucket: &str,
        key: &str,
        extra: &[(String, String)],
        ttl_s: u64,
    ) -> String {
        let config = &self.mock.config;
        let creds = Credentials {
            access_key: &config.access_key,
            secret_key: &config.secret_key,
            region: &config.region,
        };
        let host = self.base_url.trim_start_matches("http://");
        let path = format!(
            "/{}/{}",
            sigv4::uri_encode(bucket, false),
            sigv4::uri_encode(key, true)
        );
        let now = OffsetDateTime::now_utc()
            .format(time::macros::format_description!(
                "[year][month][day]T[hour][minute][second]Z"
            ))
            .unwrap_or_default();
        let query = creds.presign(method, host, &path, extra, &now, ttl_s);
        format!("{}{path}?{query}", self.base_url)
    }

    /// The parts of an open upload joined in part order, with their sizes (`None` for an unknown
    /// upload).
    #[must_use]
    pub fn upload_bytes(&self, upload_id: &str) -> Option<(Vec<u8>, Vec<usize>)> {
        let st = lock(&self.mock.state);
        st.uploads.get(upload_id).map(|u| {
            let sizes = u.parts.values().map(|(_, b)| b.len()).collect();
            let joined = u
                .parts
                .values()
                .flat_map(|(_, b)| b.iter().copied())
                .collect();
            (joined, sizes)
        })
    }

    /// Stores an object version directly (a test standing in for a completed upload or a hand-over
    /// copy).
    pub fn put_object(&self, bucket: &str, key: &str, data: Vec<u8>) {
        let id = format!("v-{}", self.mock.next.fetch_add(1, Ordering::Relaxed));
        let etag = etag(&data);
        lock(&self.mock.state)
            .objects
            .entry((bucket.to_owned(), key.to_owned()))
            .or_default()
            .push(Version {
                id,
                data: Some(Bytes::from(data)),
                etag,
                at: OffsetDateTime::now_utc(),
            });
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        [("content-type", "application/xml")],
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{}</Message></Error>",
            xml_escape(message)
        ),
    )
        .into_response()
}

fn xml(body: String) -> Response {
    (
        StatusCode::OK,
        [("content-type", "application/xml")],
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>{body}"),
    )
        .into_response()
}

fn etag(bytes: &[u8]) -> String {
    format!("\"{}\"", &hex::encode(Sha256::digest(bytes))[..32])
}

fn parse_amz_date(s: &str) -> Option<i64> {
    let format = time::macros::format_description!("[year][month][day]T[hour][minute][second]Z");
    time::PrimitiveDateTime::parse(s, format)
        .ok()
        .map(|t| t.assume_utc().unix_timestamp())
}

/// SigV4: a presigned query or an `Authorization` header, nothing else.
fn authenticate(
    mock: &Mock,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    query: &[(String, String)],
    body: &[u8],
) -> Result<(), Response> {
    let creds = Credentials {
        access_key: &mock.config.access_key,
        secret_key: &mock.config.secret_key,
        region: &mock.config.region,
    };
    let host = headers
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let refused = |e: sigv4::PresignError| {
        let (status, code) = match e {
            sigv4::PresignError::Expired => (StatusCode::FORBIDDEN, "AccessDenied"),
            sigv4::PresignError::UnknownKey => (StatusCode::FORBIDDEN, "InvalidAccessKeyId"),
            sigv4::PresignError::Signature => (StatusCode::FORBIDDEN, "SignatureDoesNotMatch"),
            sigv4::PresignError::Malformed(_) => {
                (StatusCode::BAD_REQUEST, "AuthorizationQueryParametersError")
            }
        };
        error(status, code, &format!("{e:?}"))
    };
    if query.iter().any(|(k, _)| k == "X-Amz-Signature") {
        return sigv4::verify_presigned(
            &creds,
            method.as_str(),
            host,
            uri.path(),
            query,
            OffsetDateTime::now_utc().unix_timestamp(),
            parse_amz_date,
        )
        .map_err(refused);
    }
    let Some(authorization) = headers.get("authorization").and_then(|h| h.to_str().ok()) else {
        return Err(error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            "anonymous access",
        ));
    };
    let amz_date = headers
        .get("x-amz-date")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let at = parse_amz_date(amz_date).ok_or_else(|| {
        error(
            StatusCode::FORBIDDEN,
            "AccessDenied",
            "x-amz-date is missing",
        )
    })?;
    if (OffsetDateTime::now_utc().unix_timestamp() - at).abs() > 900 {
        return Err(error(
            StatusCode::FORBIDDEN,
            "RequestTimeTooSkewed",
            "x-amz-date is too far off",
        ));
    }
    let payload = headers
        .get("x-amz-content-sha256")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if payload != UNSIGNED_PAYLOAD && payload != sigv4::sha256_hex(body) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "XAmzContentSHA256Mismatch",
            "the body does not match x-amz-content-sha256",
        ));
    }
    let named: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    sigv4::verify_header_signed(
        &creds,
        &Request {
            method: method.as_str(),
            path: uri.path(),
            query,
            headers: &named,
            payload_sha256: &payload,
        },
        authorization,
        amz_date,
    )
    .map_err(refused)
}

#[allow(clippy::too_many_lines, reason = "one arm per S3 operation")]
async fn handle(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    mock.requests.fetch_add(1, Ordering::Relaxed);
    let query = sigv4::parse_query(uri.query().unwrap_or_default());
    if let Err(refused) = authenticate(&mock, &method, &uri, &headers, &query, &body) {
        return refused;
    }
    let path = uri.path().trim_start_matches('/');
    let (bucket, key) = path.split_once('/').unwrap_or((path, ""));
    let (bucket, key) = (sigv4::uri_decode(bucket), sigv4::uri_decode(key));
    if !mock.config.buckets.contains(&bucket) {
        return error(StatusCode::NOT_FOUND, "NoSuchBucket", &bucket);
    }
    let q = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let mut st = lock(&mock.state);
    let id = || format!("v{:012}", mock.next.fetch_add(1, Ordering::Relaxed));
    match (method.as_str(), key.is_empty()) {
        ("GET", true) if q("versions").is_some() => {
            let prefix = q("prefix").unwrap_or_default();
            let mut out = String::from("<ListVersionsResult>");
            out.push_str(&format!(
                "<Name>{}</Name><Prefix>{}</Prefix><IsTruncated>false</IsTruncated>",
                xml_escape(&bucket),
                xml_escape(&prefix)
            ));
            for ((b, k), versions) in &st.objects {
                if b != &bucket || !k.starts_with(&prefix) {
                    continue;
                }
                for (i, v) in versions.iter().enumerate().rev() {
                    let latest = i + 1 == versions.len();
                    match &v.data {
                        Some(d) => out.push_str(&format!(
                            "<Version><Key>{}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest><ETag>{}</ETag><Size>{}</Size></Version>",
                            xml_escape(k), v.id, xml_escape(&v.etag), d.len()
                        )),
                        None => out.push_str(&format!(
                            "<DeleteMarker><Key>{}</Key><VersionId>{}</VersionId><IsLatest>{latest}</IsLatest></DeleteMarker>",
                            xml_escape(k), v.id
                        )),
                    }
                }
            }
            out.push_str("</ListVersionsResult>");
            xml(out)
        }
        ("GET", true) if q("uploads").is_some() => {
            let prefix = q("prefix").unwrap_or_default();
            let mut out =
                String::from("<ListMultipartUploadsResult><IsTruncated>false</IsTruncated>");
            for (id, u) in &st.uploads {
                if u.bucket == bucket && u.key.starts_with(&prefix) {
                    out.push_str(&format!(
                        "<Upload><Key>{}</Key><UploadId>{id}</UploadId></Upload>",
                        xml_escape(&u.key)
                    ));
                }
            }
            out.push_str("</ListMultipartUploadsResult>");
            xml(out)
        }
        ("GET", true) if q("list-type").as_deref() == Some("2") => {
            // ListObjectsV2: each key's current version, delete markers hiding it; one page.
            let prefix = q("prefix").unwrap_or_default();
            let mut out = String::from("<ListBucketResult>");
            out.push_str(&format!(
                "<Name>{}</Name><Prefix>{}</Prefix><IsTruncated>false</IsTruncated>",
                xml_escape(&bucket),
                xml_escape(&prefix)
            ));
            for ((b, k), versions) in &st.objects {
                if b != &bucket || !k.starts_with(&prefix) {
                    continue;
                }
                if let Some(Version {
                    data: Some(d),
                    etag,
                    ..
                }) = versions.last()
                {
                    out.push_str(&format!(
                        "<Contents><Key>{}</Key><ETag>{}</ETag><Size>{}</Size></Contents>",
                        xml_escape(k),
                        xml_escape(etag),
                        d.len()
                    ));
                }
            }
            out.push_str("</ListBucketResult>");
            xml(out)
        }
        // Every bucket of the double keeps versions and has no object lock.
        ("GET", true) if q("versioning").is_some() => xml(
            "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"
                .to_owned(),
        ),
        ("GET", true) if q("object-lock").is_some() => error(
            StatusCode::NOT_FOUND,
            "ObjectLockConfigurationNotFoundError",
            &bucket,
        ),
        (_, true) => error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "a key is required",
        ),
        ("POST", false) if q("uploads").is_some() => {
            let upload_id = format!("up-{}", mock.next.fetch_add(1, Ordering::Relaxed));
            st.uploads.insert(
                upload_id.clone(),
                Upload {
                    bucket: bucket.clone(),
                    key: key.clone(),
                    parts: BTreeMap::new(),
                },
            );
            xml(format!(
                "<InitiateMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>",
                xml_escape(&bucket),
                xml_escape(&key)
            ))
        }
        ("PUT", false) if q("uploadId").is_some() => {
            let upload_id = q("uploadId").unwrap_or_default();
            let Some(part) = q("partNumber")
                .and_then(|p| p.parse::<u32>().ok())
                .filter(|p| (1..=10_000).contains(p))
            else {
                return error(
                    StatusCode::BAD_REQUEST,
                    "InvalidArgument",
                    "partNumber is 1–10000",
                );
            };
            let Some(upload) = st
                .uploads
                .get_mut(&upload_id)
                .filter(|u| u.bucket == bucket && u.key == key)
            else {
                return error(StatusCode::NOT_FOUND, "NoSuchUpload", &upload_id);
            };
            let tag = etag(&body);
            upload.parts.insert(part, (tag.clone(), body));
            (StatusCode::OK, [("etag", tag)]).into_response()
        }
        ("GET", false) if q("uploadId").is_some() => {
            let upload_id = q("uploadId").unwrap_or_default();
            let Some(upload) = st
                .uploads
                .get(&upload_id)
                .filter(|u| u.bucket == bucket && u.key == key)
            else {
                return error(StatusCode::NOT_FOUND, "NoSuchUpload", &upload_id);
            };
            let mut out = format!(
                "<ListPartsResult><UploadId>{upload_id}</UploadId><IsTruncated>false</IsTruncated>"
            );
            for (n, (tag, data)) in &upload.parts {
                out.push_str(&format!(
                    "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag><Size>{}</Size></Part>",
                    xml_escape(tag),
                    data.len()
                ));
            }
            out.push_str("</ListPartsResult>");
            xml(out)
        }
        ("POST", false) if q("uploadId").is_some() => {
            let upload_id = q("uploadId").unwrap_or_default();
            let Some(upload) = st
                .uploads
                .get(&upload_id)
                .filter(|u| u.bucket == bucket && u.key == key)
                .cloned()
            else {
                return error(StatusCode::NOT_FOUND, "NoSuchUpload", &upload_id);
            };
            let text = String::from_utf8_lossy(&body);
            let mut named = Vec::new();
            for part in text.split("<Part>").skip(1) {
                let n = between(part, "PartNumber").and_then(|n| n.trim().parse::<u32>().ok());
                let tag = between(part, "ETag").map(|t| t.replace("&quot;", "\""));
                match (n, tag) {
                    (Some(n), Some(tag)) => named.push((n, tag)),
                    _ => {
                        return error(
                            StatusCode::BAD_REQUEST,
                            "MalformedXML",
                            "a part needs PartNumber and ETag",
                        );
                    }
                }
            }
            if named.is_empty() || named.windows(2).any(|w| w[0].0 >= w[1].0) {
                return error(
                    StatusCode::BAD_REQUEST,
                    "InvalidPartOrder",
                    "parts must be listed in ascending order",
                );
            }
            let mut data = Vec::new();
            for (i, (n, tag)) in named.iter().enumerate() {
                let Some((stored, bytes)) = upload.parts.get(n) else {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "InvalidPart",
                        &format!("part {n} was not uploaded"),
                    );
                };
                if stored != tag {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "InvalidPart",
                        &format!("part {n}'s ETag differs"),
                    );
                }
                if i + 1 < named.len() && bytes.len() < mock.config.min_part_size {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "EntityTooSmall",
                        &format!("part {n} is smaller than the minimum"),
                    );
                }
                data.extend_from_slice(bytes);
            }
            st.uploads.remove(&upload_id);
            let tag = format!(
                "\"{}-{}\"",
                &hex::encode(Sha256::digest(&data))[..32],
                named.len()
            );
            let version = Version {
                id: id(),
                data: Some(Bytes::from(data)),
                etag: tag.clone(),
                at: OffsetDateTime::now_utc(),
            };
            st.objects
                .entry((bucket.clone(), key.clone()))
                .or_default()
                .push(version);
            xml(format!(
                "<CompleteMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><ETag>{}</ETag></CompleteMultipartUploadResult>",
                xml_escape(&bucket),
                xml_escape(&key),
                xml_escape(&tag)
            ))
        }
        ("DELETE", false) if q("uploadId").is_some() => {
            st.uploads.remove(&q("uploadId").unwrap_or_default());
            StatusCode::NO_CONTENT.into_response()
        }
        ("PUT", false) if headers.contains_key("x-amz-copy-source") => {
            // CopyObject within the double: the source's current version becomes a new version.
            let source = headers
                .get("x-amz-copy-source")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            let source = sigv4::uri_decode(source.trim_start_matches('/'));
            let Some((from_bucket, from_key)) = source.split_once('/') else {
                return error(
                    StatusCode::BAD_REQUEST,
                    "InvalidArgument",
                    "x-amz-copy-source",
                );
            };
            let found = st
                .objects
                .get(&(from_bucket.to_owned(), from_key.to_owned()))
                .and_then(|vs| vs.last())
                .and_then(|v| v.data.clone());
            let Some(data) = found else {
                return error(StatusCode::NOT_FOUND, "NoSuchKey", from_key);
            };
            let tag = etag(&data);
            let version = Version {
                id: id(),
                data: Some(data),
                etag: tag.clone(),
                at: OffsetDateTime::now_utc(),
            };
            st.objects.entry((bucket, key)).or_default().push(version);
            xml(format!(
                "<CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                xml_escape(&tag)
            ))
        }
        ("PUT", false) => {
            let tag = etag(&body);
            let version = Version {
                id: id(),
                data: Some(body),
                etag: tag.clone(),
                at: OffsetDateTime::now_utc(),
            };
            let vid = version.id.clone();
            st.objects.entry((bucket, key)).or_default().push(version);
            (StatusCode::OK, [("etag", tag), ("x-amz-version-id", vid)]).into_response()
        }
        ("GET" | "HEAD", false) => {
            let versions = st.objects.get(&(bucket, key.clone()));
            let found = match q("versionId") {
                Some(v) => versions.and_then(|vs| vs.iter().find(|x| x.id == v)),
                None => versions.and_then(|vs| vs.last()),
            };
            let Some(Version {
                data: Some(data),
                etag,
                id,
                at,
            }) = found
            else {
                return error(StatusCode::NOT_FOUND, "NoSuchKey", &key);
            };
            let range = headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .map(|r| byte_range(r, data.len()));
            let headers = [
                ("etag", etag.clone()),
                ("x-amz-version-id", id.clone()),
                ("content-length", data.len().to_string()),
                ("last-modified", at.unix_timestamp().to_string()),
            ];
            match (method == Method::HEAD, range) {
                (true, _) => (StatusCode::OK, headers).into_response(),
                (false, None) => (StatusCode::OK, headers, data.clone()).into_response(),
                (false, Some(Some((start, end)))) => (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        ("etag", etag.clone()),
                        (
                            "content-range",
                            format!("bytes {start}-{end}/{}", data.len()),
                        ),
                    ],
                    data.slice(start..=end),
                )
                    .into_response(),
                (false, Some(None)) => {
                    error(StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange", &key)
                }
            }
        }
        ("DELETE", false) => {
            match q("versionId") {
                Some(v) => {
                    if let Some(vs) = st.objects.get_mut(&(bucket.clone(), key.clone())) {
                        vs.retain(|x| x.id != v);
                        if vs.is_empty() {
                            st.objects.remove(&(bucket, key));
                        }
                    }
                }
                None => {
                    let marker = Version {
                        id: id(),
                        data: None,
                        etag: String::new(),
                        at: OffsetDateTime::now_utc(),
                    };
                    st.objects.entry((bucket, key)).or_default().push(marker);
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => error(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            method.as_str(),
        ),
    }
}

/// A `Range: bytes=start-end` (or `start-`) of `len` bytes, clamped to the end; `None` when it
/// cannot be satisfied.
fn byte_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let (start, end) = header.strip_prefix("bytes=")?.split_once('-')?;
    let start: usize = start.trim().parse().ok()?;
    let end = match end.trim() {
        "" => len.checked_sub(1)?,
        e => e.parse::<usize>().ok()?.min(len.checked_sub(1)?),
    };
    (start <= end && start < len).then_some((start, end))
}

/// The text between `<tag>` and `</tag>` (the double's requests are flat).
fn between<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

#[cfg(test)]
mod tests {
    use ever_one_crypto::sigv4::{Credentials, EMPTY_SHA256, Request, sha256_hex};

    use super::{S3Config, S3Mock};

    fn amz_now() -> String {
        let f = time::macros::format_description!("[year][month][day]T[hour][minute][second]Z");
        time::OffsetDateTime::now_utc().format(f).unwrap()
    }

    #[tokio::test]
    async fn presigned_and_signed_requests_are_checked() {
        let s3 = S3Mock::spawn(S3Config::default()).await.unwrap();
        let (ak, sk, region) = s3.credentials();
        let creds = Credentials {
            access_key: &ak,
            secret_key: &sk,
            region: &region,
        };
        let host = s3.base_url.trim_start_matches("http://").to_owned();
        let http = reqwest::Client::new();
        // A presigned PUT works once signed for this path, and a tampered one is refused.
        let path = "/ever-one-archive-test/t/a.bin";
        let query = creds.presign("PUT", &host, path, &[], &amz_now(), 600);
        let ok = http
            .put(format!("{}{path}?{query}", s3.base_url))
            .body("hello")
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        assert_eq!(
            s3.object("ever-one-archive-test", "t/a.bin").as_deref(),
            Some(&b"hello"[..])
        );
        let bad = http
            .put(format!(
                "{}/ever-one-archive-test/t/b.bin?{query}",
                s3.base_url
            ))
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 403);
        let anonymous = http
            .get(format!("{}{path}", s3.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), 403);
        // A header-signed GET.
        let date = amz_now();
        let headers = vec![
            ("host".to_owned(), host.clone()),
            ("x-amz-content-sha256".to_owned(), EMPTY_SHA256.to_owned()),
            ("x-amz-date".to_owned(), date.clone()),
        ];
        let auth = creds.authorization(
            &Request {
                method: "GET",
                path,
                query: &[],
                headers: &headers,
                payload_sha256: EMPTY_SHA256,
            },
            &date,
        );
        let got = http
            .get(format!("{}{path}", s3.base_url))
            .header("authorization", auth)
            .header("x-amz-date", &date)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .send()
            .await
            .unwrap();
        assert_eq!(got.status(), 200);
        assert_eq!(got.bytes().await.unwrap().as_ref(), b"hello");
        assert_eq!(sha256_hex(b""), EMPTY_SHA256);
    }
}
