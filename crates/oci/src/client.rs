//! The distribution API (OCI distribution specification 1.1), spoken with one grant.
//!
//! A [`Client`] is one registry; a [`Session`] is that registry seen with one grant. A token
//! grant is sent as a bearer token. A password grant answers the registry's `Bearer` challenge at
//! its token service (with basic authentication), or is sent as basic authentication; the tokens
//! it gets are kept for the session, by scope. An anonymous grant sends nothing and answers a
//! challenge anonymously. A grant past its `expires_at` is never sent, and a grant is never used
//! beyond its scopes (a registry that takes a standing password cannot tell).
//!
//! A URL the registry hands over that is not on the registry itself (its token service, an upload
//! location, where a blob is redirected to) is fetched only when the client's [`UrlCheck`] admits
//! it. A blob's redirect is followed by hand, at most [`REDIRECTS_MAX`] hops, without the
//! registry's credential when it leaves the registry.

mod referrers;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use ever_one_image_registry_api::reference::{api_host, on_this_machine};
use ever_one_image_registry_api::{Digest, GrantSecret, RegistryError, RegistryGrant, ScopeAction};
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Method, Response, StatusCode};
use serde_json::Value;
use time::OffsetDateTime;

/// The media types a manifest is asked for in: OCI and Docker, manifests and indexes.
pub const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// The largest manifest read (the distribution specification's advice is 4 MiB).
pub const MANIFEST_MAX: usize = 4 * 1024 * 1024;

/// The longest error message kept from a registry's answer.
const MESSAGE_MAX: usize = 300;

/// The most redirects a blob's read follows.
pub const REDIRECTS_MAX: usize = 3;

/// Whether One may fetch a URL a registry handed it that is not on the registry itself (its token
/// service, an upload location elsewhere, a blob's redirect): `Err` says why not. A provider whose
/// HTTP client reaches only public addresses passes the same rule here, so an address written
/// as an IP literal, which skips the client's name check, is refused too.
#[derive(Clone)]
pub struct UrlCheck(Arc<CheckFn>);

/// What a [`UrlCheck`] runs.
type CheckFn = dyn Fn(&str) -> Result<(), String> + Send + Sync;

impl UrlCheck {
    /// A check that runs `check`.
    #[must_use]
    pub fn new(check: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }
}

impl std::fmt::Debug for UrlCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UrlCheck")
    }
}

/// A manifest or index as the registry holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// The SHA-256 of its bytes.
    pub digest: Digest,
    /// Its media type (the answer's `Content-Type`, else its own `mediaType`).
    pub media_type: String,
    /// Its bytes, as stored.
    pub bytes: Vec<u8>,
}

impl Manifest {
    /// Its bytes as JSON.
    ///
    /// # Errors
    /// [`RegistryError::Failed`] for bytes that are not JSON.
    pub fn json(&self) -> Result<Value, RegistryError> {
        serde_json::from_slice(&self.bytes)
            .map_err(|e| RegistryError::Failed(format!("manifest {}: {e}", self.digest)))
    }

    /// Whether it is an index (OCI) or a manifest list (Docker).
    #[must_use]
    pub fn is_index(&self) -> bool {
        self.media_type.contains("index") || self.media_type.contains("manifest.list")
    }
}

/// One page of tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tags {
    /// The tags, as the registry listed them.
    pub tags: Vec<String>,
    /// Whether the registry said more follow (a `Link` header).
    pub more: bool,
}

/// One registry.
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    endpoint: String,
    base: String,
    check: Option<UrlCheck>,
}

impl Client {
    /// The registry at `endpoint` (a host, with its port), reached with `http`: over HTTPS, or
    /// plain HTTP for a registry on this machine (`localhost`, `127.0.0.1`, `[::1]`, judged by the
    /// host a URL parser reads: [`on_this_machine`]); Docker Hub
    /// (`docker.io`) at its API host. The caller builds `http` (its certificate authorities, its
    /// outbound policy).
    #[must_use]
    pub fn new(http: reqwest::Client, endpoint: &str) -> Self {
        let scheme = if on_this_machine(endpoint) {
            "http"
        } else {
            "https"
        };
        Self {
            http,
            endpoint: endpoint.to_owned(),
            base: format!("{scheme}://{}", api_host(endpoint)),
            check: None,
        }
    }

    /// Fetches the URLs the registry hands over elsewhere only when `check` admits them.
    #[must_use]
    pub fn with_check(mut self, check: UrlCheck) -> Self {
        self.check = Some(check);
        self
    }

    /// Whether `url` is on the registry itself.
    fn own(&self, url: &str) -> bool {
        url.strip_prefix(&self.base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
    }

    /// Whether One may fetch `url`: on the registry itself, else as the check says.
    fn may_fetch(&self, url: &str) -> Result<(), RegistryError> {
        match &self.check {
            Some(check) if !self.own(url) => (check.0)(url).map_err(|why| {
                RegistryError::Denied(format!(
                    "the registry pointed at an address One does not reach ({why})"
                ))
            }),
            _ => Ok(()),
        }
    }

    /// The registry at `endpoint` (the host references name), reached at `url` instead
    /// (`https://zot.internal:5000`: One talks to the built-in registry inside the installation,
    /// builders and nodes at its public host). A trailing `/` is dropped.
    #[must_use]
    pub fn with_url(http: reqwest::Client, endpoint: &str, url: &str) -> Self {
        Self {
            http,
            endpoint: endpoint.to_owned(),
            base: url.trim_end_matches('/').to_owned(),
            check: None,
        }
    }

    /// The registry's host.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The HTTP client it was built with.
    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// The check it fetches URLs elsewhere with, when it has one.
    #[must_use]
    pub fn check(&self) -> Option<&UrlCheck> {
        self.check.as_ref()
    }

    /// This registry seen with `grant` (`None`: anonymously).
    ///
    /// # Errors
    /// [`RegistryError::Expired`] for a grant past its `expires_at`.
    pub fn session<'a>(
        &'a self,
        grant: Option<&'a RegistryGrant>,
    ) -> Result<Session<'a>, RegistryError> {
        if grant.is_some_and(|g| g.expired(OffsetDateTime::now_utc())) {
            return Err(RegistryError::Expired);
        }
        Ok(Session {
            client: self,
            grant,
            tokens: BTreeMap::new(),
        })
    }
}

/// A request's body: bytes (sent again after a challenge) or a stream (sent once).
enum Body {
    Empty,
    Bytes(Vec<u8>),
    Stream(reqwest::Body),
}

/// One registry seen with one grant.
pub struct Session<'a> {
    client: &'a Client,
    grant: Option<&'a RegistryGrant>,
    tokens: BTreeMap<String, String>,
}

impl Session<'_> {
    fn pin<'r>(
        &self,
        reference: &'r ever_one_image_registry_api::Reference,
    ) -> Result<&'r Digest, RegistryError> {
        let wrong = || RegistryError::Invalid("expected a SHA-256 pin on this registry".into());
        if reference.registry() != self.client.endpoint() || reference.tag().is_some() {
            return Err(wrong());
        }
        if let Some(grant) = self.grant {
            if grant.expired(OffsetDateTime::now_utc()) {
                return Err(RegistryError::Expired);
            }
            if grant.registry != reference.registry()
                || !grant.allows(reference.repository(), ScopeAction::Pull)
            {
                return Err(RegistryError::Denied("wrong registry or scope".into()));
            }
        }
        reference
            .digest()
            .filter(|d| d.algorithm() == "sha256")
            .ok_or_else(wrong)
    }
}

#[async_trait::async_trait]
impl ever_one_image_registry_api::PinnedReader for Session<'_> {
    async fn pinned_manifest(
        &mut self,
        reference: &ever_one_image_registry_api::Reference,
    ) -> Result<Vec<u8>, RegistryError> {
        let digest = self.pin(reference)?;
        let manifest = self
            .manifest(reference.repository(), &digest.to_string())
            .await?;
        if manifest.media_type != ever_one_image_registry_api::artifact::MANIFEST_MEDIA_TYPE {
            return Err(RegistryError::Invalid("expected an OCI manifest".into()));
        }
        Ok(manifest.bytes)
    }

    async fn pinned_blob(
        &mut self,
        reference: &ever_one_image_registry_api::Reference,
        max: usize,
    ) -> Result<Vec<u8>, RegistryError> {
        let digest = self.pin(reference)?;
        self.blob(reference.repository(), digest, max).await
    }
}

impl std::fmt::Debug for Session<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("endpoint", &self.client.endpoint)
            .field("grant", &self.grant)
            .field("tokens", &self.tokens.len())
            .finish()
    }
}

/// The scope a request on `repository` needs: `pull`, `pull,push` or `delete`.
fn scope(repository: &str, actions: &str) -> String {
    format!("repository:{repository}:{actions}")
}

impl Session<'_> {
    /// The grant's credential, when it has one to send (an anonymous grant has none).
    fn credential(&self) -> Option<&RegistryGrant> {
        self.grant.filter(|g| !g.is_anonymous())
    }

    /// The URL of `path` (`/v2/…`), or `location` as the registry gave it (absolute, or a path).
    fn url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            path.to_owned()
        } else {
            format!("{}{path}", self.client.base)
        }
    }

    /// Sends `method path` with the grant's credential; a `Bearer` challenge is answered once
    /// for a password grant (or anonymously), and the request sent again.
    async fn send(
        &mut self,
        method: Method,
        path: &str,
        wanted: &str,
        headers: HeaderMap,
        body: Body,
    ) -> Result<Response, RegistryError> {
        if let Some(grant) = self.grant
            && !within(grant, wanted)
        {
            return Err(RegistryError::Denied(format!(
                "the grant does not allow {wanted}"
            )));
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            self.client.may_fetch(path)?;
        }
        let mut body = Some(body);
        for attempt in 0..2 {
            let mut request = self
                .client
                .http
                .request(method.clone(), self.url(path))
                .headers(headers.clone());
            let token = match self.grant.map(|g| &g.secret) {
                Some(GrantSecret::Token(token)) => Some(token.as_str()),
                _ => self.tokens.get(wanted).map(String::as_str),
            };
            request = match (token, self.credential()) {
                (Some(token), _) => request.bearer_auth(token),
                (None, Some(g)) => request.basic_auth(&g.username, Some(g.secret.expose())),
                (None, None) => request,
            };
            let resend = match body.take() {
                Some(Body::Empty) | None => {
                    body = Some(Body::Empty);
                    true
                }
                Some(Body::Bytes(bytes)) => {
                    request = request.body(bytes.clone());
                    body = Some(Body::Bytes(bytes));
                    true
                }
                Some(Body::Stream(stream)) => {
                    request = request.body(stream);
                    false
                }
            };
            let response = request.send().await.map_err(transport)?;
            let password = !matches!(self.grant.map(|g| &g.secret), Some(GrantSecret::Token(_)));
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 && resend && password {
                let challenge = response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                if let Some(token) = self.token(&challenge, wanted).await? {
                    self.tokens.insert(wanted.to_owned(), token);
                    continue;
                }
            }
            return Ok(response);
        }
        Err(RegistryError::Denied(format!(
            "the registry refused the grant for {path}"
        )))
    }

    /// The token a `Bearer realm=…,service=…,scope=…` challenge hands for `wanted` (the
    /// challenge's own scope when it names one).
    async fn token(&self, challenge: &str, wanted: &str) -> Result<Option<String>, RegistryError> {
        let Some(params) = challenge
            .get(..7)
            .filter(|s| s.eq_ignore_ascii_case("bearer "))
            .map(|_| &challenge[7..])
        else {
            return Ok(None);
        };
        let fields = challenge_fields(params);
        let Some(realm) = fields.get("realm") else {
            return Ok(None);
        };
        if self.credential().is_some() && !realm_allowed(&self.client.base, realm) {
            return Err(RegistryError::Denied(
                "the registry's token service is not HTTPS: its credential is not sent there"
                    .into(),
            ));
        }
        self.client.may_fetch(realm)?;
        let mut query = Vec::new();
        if let Some(service) = fields.get("service") {
            query.push(("service", service.clone()));
        }
        let asked = fields.get("scope").map_or(wanted, String::as_str);
        for one in asked.split(' ').filter(|s| !s.is_empty()) {
            query.push(("scope", one.to_owned()));
        }
        let mut request = self.client.http.get(realm).query(&query);
        if let Some(g) = self.credential() {
            request = request.basic_auth(&g.username, Some(g.secret.expose()));
        }
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(RegistryError::Denied(format!(
                "the registry's token service answered {status}"
            )));
        }
        if !status.is_success() {
            return Err(RegistryError::Unavailable(format!(
                "the registry's token service answered {status}"
            )));
        }
        let body = read_capped(response, 64 * 1024).await?;
        let body: Value = serde_json::from_slice(&body)
            .map_err(|e| RegistryError::Failed(format!("the registry's token: {e}")))?;
        Ok(body
            .get("token")
            .or_else(|| body.get("access_token"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    /// A refusal as the contract's error.
    async fn refused(&self, response: Response, what: &str) -> RegistryError {
        let status = response.status();
        let body = read_capped(response, 64 * 1024).await.unwrap_or_default();
        refusal(status, &body, what, self.grant)
    }

    /// The manifest (or index) `reference` (a tag or a digest) of `repository`.
    ///
    /// # Errors
    /// `NotFound`, `Denied`, `Expired`; `Failed` when the bytes are not the digest asked for.
    pub async fn manifest(
        &mut self,
        repository: &str,
        reference: &str,
    ) -> Result<Manifest, RegistryError> {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, HeaderValue::from_static(ACCEPT));
        let path = format!("/v2/{repository}/manifests/{reference}");
        let response = self
            .send(
                Method::GET,
                &path,
                &scope(repository, "pull"),
                headers,
                Body::Empty,
            )
            .await?;
        let what = format!("{repository}:{reference}");
        if !response.status().is_success() {
            return Err(self.refused(response, &what).await);
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_owned())
            .filter(|v| v.starts_with("application/vnd."));
        let bytes = read_capped(response, MANIFEST_MAX).await?;
        let digest = Digest::sha256_of(&bytes);
        if let Ok(asked) = reference.parse::<Digest>()
            && asked.algorithm() == "sha256"
            && asked != digest
        {
            return Err(RegistryError::Failed(format!(
                "the registry answered other bytes than {asked} for {repository}"
            )));
        }
        let media_type = match content_type {
            Some(t) => t,
            None => serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| {
                    v.get("mediaType")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default(),
        };
        Ok(Manifest {
            digest,
            media_type,
            bytes,
        })
    }

    /// Stores `bytes` (a manifest or index of `media_type`) as `reference` (a tag or its digest)
    /// of `repository`; its digest.
    ///
    /// # Errors
    /// `Denied`, `Expired`, `Invalid` (a manifest the registry refuses), `NotFound` (a blob it
    /// names is missing).
    pub async fn put_manifest(
        &mut self,
        repository: &str,
        reference: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> Result<Digest, RegistryError> {
        self.put_manifest_bytes(repository, reference, media_type, bytes, HeaderMap::new())
            .await?;
        Ok(Digest::sha256_of(bytes))
    }

    async fn put_manifest_bytes(
        &mut self,
        repository: &str,
        reference: &str,
        media_type: &str,
        bytes: &[u8],
        mut headers: HeaderMap,
    ) -> Result<Response, RegistryError> {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(media_type)
                .map_err(|_| RegistryError::Invalid(format!("media type {media_type}")))?,
        );
        let path = format!("/v2/{repository}/manifests/{reference}");
        let response = self
            .send(
                Method::PUT,
                &path,
                &scope(repository, "pull,push"),
                headers,
                Body::Bytes(bytes.to_vec()),
            )
            .await?;
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}:{reference}"))
                .await);
        }
        Ok(response)
    }

    /// Deletes the manifest `digest` of `repository`.
    ///
    /// # Errors
    /// `NotFound`, `Denied`, `Expired`, `Unsupported` (a registry that does not delete).
    pub async fn delete_manifest(
        &mut self,
        repository: &str,
        digest: &Digest,
    ) -> Result<(), RegistryError> {
        let path = format!("/v2/{repository}/manifests/{digest}");
        let response = self
            .send(
                Method::DELETE,
                &path,
                &scope(repository, "delete"),
                HeaderMap::new(),
                Body::Empty,
            )
            .await?;
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await);
        }
        Ok(())
    }

    /// At most `n` tags of `repository` after `last`.
    ///
    /// # Errors
    /// `NotFound`, `Denied`, `Expired`.
    pub async fn tags(
        &mut self,
        repository: &str,
        n: usize,
        last: Option<&str>,
    ) -> Result<Tags, RegistryError> {
        let mut path = format!("/v2/{repository}/tags/list?n={n}");
        if let Some(last) = last {
            path.push_str("&last=");
            path.push_str(&encode(last));
        }
        let response = self
            .send(
                Method::GET,
                &path,
                &scope(repository, "pull"),
                HeaderMap::new(),
                Body::Empty,
            )
            .await?;
        if !response.status().is_success() {
            return Err(self.refused(response, repository).await);
        }
        let more = response.headers().contains_key(header::LINK);
        let body = read_capped(response, MANIFEST_MAX).await?;
        let body: Value = serde_json::from_slice(&body)
            .map_err(|e| RegistryError::Failed(format!("the tags of {repository}: {e}")))?;
        let tags = body
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Tags { tags, more })
    }

    /// The referrers index of `digest` in `repository`; `None` where the registry has no
    /// referrers API.
    ///
    /// # Errors
    /// `Denied`, `Expired`.
    pub async fn referrers(
        &mut self,
        repository: &str,
        digest: &Digest,
    ) -> Result<Option<Value>, RegistryError> {
        self.read_referrers(repository, digest, false).await
    }

    async fn read_referrers(
        &mut self,
        repository: &str,
        digest: &Digest,
        require_complete: bool,
    ) -> Result<Option<Value>, RegistryError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/vnd.oci.image.index.v1+json"),
        );
        let path = format!("/v2/{repository}/referrers/{digest}");
        let response = self
            .send(
                Method::GET,
                &path,
                &scope(repository, "pull"),
                headers,
                Body::Empty,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await);
        }
        if require_complete && response.headers().contains_key(header::LINK) {
            return Err(RegistryError::Unsupported(
                "incomplete referrers index".into(),
            ));
        }
        let body = read_capped(response, MANIFEST_MAX).await?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| RegistryError::Failed(format!("the referrers of {digest}: {e}")))
    }

    /// Whether the blob `digest` is in `repository`.
    ///
    /// # Errors
    /// `Denied`, `Expired`.
    pub async fn has_blob(
        &mut self,
        repository: &str,
        digest: &Digest,
    ) -> Result<bool, RegistryError> {
        let path = format!("/v2/{repository}/blobs/{digest}");
        let response = self
            .send(
                Method::HEAD,
                &path,
                &scope(repository, "pull"),
                HeaderMap::new(),
                Body::Empty,
            )
            .await?;
        match response.status() {
            // A redirect sends the read to where the registry keeps the blob: it has it.
            s if s.is_success() || s.is_redirection() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await),
        }
    }

    /// The blob `digest` of `repository`, at most `max` bytes, checked against its digest.
    ///
    /// # Errors
    /// `NotFound`, `Denied`, `Expired`; `Failed` for a larger blob or other bytes.
    pub async fn blob(
        &mut self,
        repository: &str,
        digest: &Digest,
        max: usize,
    ) -> Result<Vec<u8>, RegistryError> {
        let response = self.blob_response(repository, digest).await?;
        let bytes = read_capped(response, max).await?;
        if digest.algorithm() == "sha256" && Digest::sha256_of(&bytes) != *digest {
            return Err(RegistryError::Failed(format!(
                "the registry answered other bytes than {digest}"
            )));
        }
        Ok(bytes)
    }

    /// The answer to a blob's `GET`, its body not read yet (a copy streams it). A redirect is
    /// followed (at most [`REDIRECTS_MAX`] hops): on the registry with the grant, elsewhere (a
    /// storage service's signed URL) without it, where the client's check admits.
    async fn blob_response(
        &mut self,
        repository: &str,
        digest: &Digest,
    ) -> Result<Response, RegistryError> {
        let path = format!("/v2/{repository}/blobs/{digest}");
        let wanted = scope(repository, "pull");
        let mut response = self
            .send(Method::GET, &path, &wanted, HeaderMap::new(), Body::Empty)
            .await?;
        let mut hops = 0;
        while response.status().is_redirection() {
            if hops == REDIRECTS_MAX {
                return Err(RegistryError::Failed(format!(
                    "{repository}@{digest}: the registry redirected the blob more than \
                     {REDIRECTS_MAX} times"
                )));
            }
            hops += 1;
            let target = redirect_target(&response).ok_or_else(|| {
                RegistryError::Failed(format!(
                    "{repository}@{digest}: the registry redirected the blob nowhere"
                ))
            })?;
            response = if self.client.own(&target) {
                self.send(Method::GET, &target, &wanted, HeaderMap::new(), Body::Empty)
                    .await?
            } else {
                self.client.may_fetch(&target)?;
                self.client
                    .http
                    .get(target)
                    .send()
                    .await
                    .map_err(transport)?
            };
        }
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await);
        }
        Ok(response)
    }

    /// Starts an upload into `repository`: where to send the bytes.
    async fn start_upload(&mut self, repository: &str) -> Result<String, RegistryError> {
        let path = format!("/v2/{repository}/blobs/uploads/");
        let response = self
            .send(
                Method::POST,
                &path,
                &scope(repository, "pull,push"),
                HeaderMap::new(),
                Body::Bytes(Vec::new()),
            )
            .await?;
        if !response.status().is_success() {
            return Err(self.refused(response, repository).await);
        }
        location(&response)
    }

    /// Finishes the upload at `location` as `digest`, sending `body` with it.
    async fn finish_upload(
        &mut self,
        repository: &str,
        location: &str,
        digest: &Digest,
        body: Body,
    ) -> Result<(), RegistryError> {
        let separator = if location.contains('?') { '&' } else { '?' };
        let url = format!(
            "{location}{separator}digest={}",
            encode(&digest.to_string())
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let response = self
            .send(
                Method::PUT,
                &url,
                &scope(repository, "pull,push"),
                headers,
                body,
            )
            .await?;
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await);
        }
        Ok(())
    }

    /// Stores `bytes` as a blob of `repository` (nothing is sent when it is there already); its
    /// digest.
    ///
    /// # Errors
    /// `Denied`, `Expired`.
    pub async fn push_blob(
        &mut self,
        repository: &str,
        bytes: &[u8],
    ) -> Result<Digest, RegistryError> {
        let digest = Digest::sha256_of(bytes);
        if self.has_blob(repository, &digest).await? {
            return Ok(digest);
        }
        let location = self.start_upload(repository).await?;
        self.finish_upload(repository, &location, &digest, Body::Bytes(bytes.to_vec()))
            .await?;
        Ok(digest)
    }

    /// Copies the blob `digest` of `from_repository`, read with `from`, into `repository` here,
    /// streaming it (nothing is sent when it is there already).
    ///
    /// # Errors
    /// Either registry's refusal.
    pub async fn copy_blob(
        &mut self,
        from: &mut Session<'_>,
        from_repository: &str,
        repository: &str,
        digest: &Digest,
    ) -> Result<(), RegistryError> {
        if self.has_blob(repository, digest).await? {
            return Ok(());
        }
        let source = from.blob_response(from_repository, digest).await?;
        let location = self.start_upload(repository).await?;
        let stream = reqwest::Body::wrap_stream(source.bytes_stream());
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        let response = self
            .send(
                Method::PATCH,
                &location,
                &scope(repository, "pull,push"),
                headers,
                Body::Stream(stream),
            )
            .await?;
        if !response.status().is_success() {
            return Err(self
                .refused(response, &format!("{repository}@{digest}"))
                .await);
        }
        let location = location_or(&response, &location);
        self.finish_upload(repository, &location, digest, Body::Bytes(Vec::new()))
            .await
    }
}

/// The `Location` of an upload, resolved against nothing: absolute, or a path the session joins
/// to its base.
fn location(response: &Response) -> Result<String, RegistryError> {
    response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| RegistryError::Failed("the registry gave no upload location".into()))
}

/// Whether `grant` allows every action of `wanted` (`repository:<name>:<actions>`).
fn within(grant: &RegistryGrant, wanted: &str) -> bool {
    let Some((repository, actions)) = wanted
        .strip_prefix("repository:")
        .and_then(|rest| rest.rsplit_once(':'))
    else {
        return false;
    };
    actions.split(',').all(|action| {
        let action = match action {
            "pull" => ScopeAction::Pull,
            "push" => ScopeAction::Push,
            "delete" => ScopeAction::Delete,
            _ => return false,
        };
        grant.allows(repository, action)
    })
}

/// Where a redirect points, resolved against the URL that answered it.
fn redirect_target(response: &Response) -> Option<String> {
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())?;
    response.url().join(location).ok().map(String::from)
}

/// The `Location` of an answer, else `previous`.
fn location_or(response: &Response, previous: &str) -> String {
    location(response).unwrap_or_else(|_| previous.to_owned())
}

/// A transport failure (unreachable, timed out, TLS): worth asking again later.
fn transport(e: reqwest::Error) -> RegistryError {
    RegistryError::Unavailable(e.without_url().to_string())
}

/// Percent-encodes a query value.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Reads at most `max` bytes of `response`'s body.
///
/// # Errors
/// `Failed` for a larger body; `Unavailable` when the transfer breaks.
pub async fn read_capped(mut response: Response, max: usize) -> Result<Vec<u8>, RegistryError> {
    let limit = u64::try_from(max).unwrap_or(u64::MAX);
    if response.content_length().is_some_and(|n| n > limit) {
        return Err(RegistryError::Failed(format!(
            "the registry's answer is larger than {max} bytes"
        )));
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if out.len() + chunk.len() > max {
            return Err(RegistryError::Failed(format!(
                "the registry's answer is larger than {max} bytes"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// What a registry's refusal means: by the distribution error code when the body has one, else by
/// the status.
#[must_use]
pub fn refusal(
    status: StatusCode,
    body: &[u8],
    what: &str,
    grant: Option<&RegistryGrant>,
) -> RegistryError {
    let first = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        v.get("errors")
            .and_then(Value::as_array)
            .and_then(|errors| errors.first().cloned())
    });
    let code = first
        .as_ref()
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let message: String = first
        .as_ref()
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(MESSAGE_MAX)
        .collect();
    let said = if code.is_empty() {
        format!("{what}: the registry answered {status}")
    } else {
        format!("{what}: the registry answered {status} ({code}: {message})")
    };
    match (status, code.as_str()) {
        (_, "NAME_UNKNOWN" | "MANIFEST_UNKNOWN" | "BLOB_UNKNOWN" | "BLOB_UPLOAD_UNKNOWN")
        | (StatusCode::NOT_FOUND, _) => RegistryError::NotFound(said),
        (StatusCode::UNAUTHORIZED, _)
            if grant.is_some_and(|g| g.expired(OffsetDateTime::now_utc())) =>
        {
            RegistryError::Expired
        }
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) | (_, "DENIED" | "UNAUTHORIZED") => {
            RegistryError::Denied(said)
        }
        (StatusCode::METHOD_NOT_ALLOWED, _) | (_, "UNSUPPORTED") => {
            RegistryError::Unsupported(said)
        }
        (
            StatusCode::TOO_MANY_REQUESTS
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT,
            _,
        )
        | (_, "TOOMANYREQUESTS") => RegistryError::Unavailable(said),
        (s, _) if s.is_client_error() => RegistryError::Invalid(said),
        _ => RegistryError::Failed(said),
    }
}

/// Whether a challenge's token service may be sent the grant: over HTTPS, or plain HTTP only when
/// the registry itself is reached over plain HTTP (one on this machine).
fn realm_allowed(base: &str, realm: &str) -> bool {
    let realm = realm.to_ascii_lowercase();
    realm.starts_with("https://") || (realm.starts_with("http://") && base.starts_with("http://"))
}

/// `realm="…",service="…",scope="…"` as a map (keys in lower case).
#[must_use]
pub fn challenge_fields(params: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    let mut rest = params.trim();
    while let Some((key, after)) = rest.split_once('=') {
        let key = key
            .trim()
            .trim_start_matches(',')
            .trim()
            .to_ascii_lowercase();
        let (value, next) = if let Some(quoted) = after.strip_prefix('"') {
            match quoted.split_once('"') {
                Some((value, next)) => (value.to_owned(), next),
                None => (quoted.to_owned(), ""),
            }
        } else {
            match after.split_once(',') {
                Some((value, next)) => (value.trim().to_owned(), next),
                None => (after.trim().to_owned(), ""),
            }
        };
        fields.insert(key, value);
        rest = next.trim_start_matches(',').trim();
    }
    fields
}

#[cfg(test)]
mod tests {
    use ever_one_image_registry_api::{GrantSecret, RegistryError, RegistryGrant, RepoScope};
    use reqwest::StatusCode;
    use time::{Duration, OffsetDateTime};

    use super::{Client, challenge_fields, encode, realm_allowed, refusal, within};

    fn grant(expires_in: Duration) -> RegistryGrant {
        RegistryGrant {
            registry: "registry.test".into(),
            username: "one".into(),
            secret: GrantSecret::Token("t".into()),
            scopes: vec![RepoScope::pull("a/b")],
            expires_at: OffsetDateTime::now_utc() + expires_in,
        }
    }

    #[test]
    fn a_challenge_is_read_with_quotes_and_commas() {
        let f = challenge_fields(
            r#"realm="https://auth.test/token",service="registry.test",scope="repository:a/b:pull,push""#,
        );
        assert_eq!(f["realm"], "https://auth.test/token");
        assert_eq!(f["service"], "registry.test");
        assert_eq!(f["scope"], "repository:a/b:pull,push");
        let f = challenge_fields("Realm=https://auth.test/token, service=registry.test");
        assert_eq!(f["realm"], "https://auth.test/token");
        assert_eq!(f["service"], "registry.test");
    }

    #[test]
    fn refusals_are_read_by_code_then_status() {
        let body = |code: &str| format!(r#"{{"errors":[{{"code":"{code}","message":"m"}}]}}"#);
        let live = grant(Duration::minutes(5));
        let gone = grant(Duration::minutes(-5));
        let cases: [(StatusCode, String, Option<&RegistryGrant>, &str); 10] = [
            (
                StatusCode::NOT_FOUND,
                body("MANIFEST_UNKNOWN"),
                None,
                "NotFound",
            ),
            (
                StatusCode::BAD_REQUEST,
                body("NAME_UNKNOWN"),
                None,
                "NotFound",
            ),
            (StatusCode::NOT_FOUND, String::new(), None, "NotFound"),
            (
                StatusCode::UNAUTHORIZED,
                body("UNAUTHORIZED"),
                Some(&live),
                "Denied",
            ),
            (
                StatusCode::UNAUTHORIZED,
                body("UNAUTHORIZED"),
                Some(&gone),
                "Expired",
            ),
            (StatusCode::FORBIDDEN, String::new(), None, "Denied"),
            (
                StatusCode::METHOD_NOT_ALLOWED,
                body("UNSUPPORTED"),
                None,
                "Unsupported",
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                String::new(),
                None,
                "Unavailable",
            ),
            (
                StatusCode::BAD_REQUEST,
                body("TAG_INVALID"),
                None,
                "Invalid",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                String::new(),
                None,
                "Failed",
            ),
        ];
        for (status, body, grant, want) in cases {
            let got = refusal(status, body.as_bytes(), "a/b", grant);
            let name = format!("{got:?}");
            assert!(name.starts_with(want), "{status} {body}: {name}");
        }
        let said = refusal(
            StatusCode::NOT_FOUND,
            body("MANIFEST_UNKNOWN").as_bytes(),
            "a/b",
            None,
        );
        assert_eq!(
            said,
            RegistryError::NotFound(
                "a/b: the registry answered 404 Not Found (MANIFEST_UNKNOWN: m)".into()
            )
        );
    }

    #[test]
    fn a_registry_is_plain_http_only_when_its_parsed_host_is_this_machine() {
        let http = reqwest::Client::new();
        // A user name in front of a local host: the request goes to the host after the `@`.
        for endpoint in [
            "localhost:80@evil.example.com",
            "127.0.0.1:5000@evil.example.com",
            "[::1]:5000@evil.example.com",
            "localhost.evil.example.com:5000",
        ] {
            let base = Client::new(http.clone(), endpoint).base;
            assert_eq!(base, format!("https://{endpoint}"), "{endpoint}");
        }
        assert_eq!(Client::new(http, "[::1]:5000").base, "http://[::1]:5000");
    }

    #[test]
    fn a_local_registry_is_plain_http_and_an_expired_grant_is_never_sent() {
        let http = reqwest::Client::new();
        assert_eq!(
            Client::new(http.clone(), "127.0.0.1:5000").base,
            "http://127.0.0.1:5000"
        );
        assert_eq!(
            Client::new(http.clone(), "localhost").base,
            "http://localhost"
        );
        assert_eq!(
            Client::new(http.clone(), "localhost.example.com").base,
            "https://localhost.example.com"
        );
        assert_eq!(
            Client::with_url(http.clone(), "registry.test", "http://zot:5000/").base,
            "http://zot:5000"
        );
        let client = Client::new(http, "registry.test");
        assert!(client.session(Some(&grant(Duration::minutes(5)))).is_ok());
        assert!(matches!(
            client.session(Some(&grant(Duration::seconds(-1)))),
            Err(RegistryError::Expired)
        ));
        assert!(client.session(None).is_ok());
        assert_eq!(encode("sha256:ab/c d"), "sha256%3Aab%2Fc%20d");
        assert!(realm_allowed(
            "https://registry.test",
            "https://auth.test/token"
        ));
        assert!(
            !realm_allowed("https://registry.test", "http://auth.test/token"),
            "a credential never goes to a plain-HTTP token service of an HTTPS registry"
        );
        assert!(!realm_allowed(
            "https://registry.test",
            "ftp://auth.test/token"
        ));
        assert!(realm_allowed(
            "http://127.0.0.1:5000",
            "http://127.0.0.1:9/token"
        ));
    }

    #[test]
    fn a_grant_is_used_only_within_its_scopes() {
        let mut g = grant(Duration::minutes(5));
        g.scopes = vec![RepoScope::push("a/b"), RepoScope::pull("c")];
        assert!(within(&g, "repository:a/b:pull,push"));
        assert!(within(&g, "repository:a/b:pull"));
        assert!(within(&g, "repository:c:pull"));
        assert!(!within(&g, "repository:c:pull,push"));
        assert!(!within(&g, "repository:a/b:delete"));
        assert!(!within(&g, "repository:a/b/c:pull"));
        assert!(!within(&g, "repository:a:pull"));
        assert!(!within(&g, "registry:catalog:*"));
    }

    #[test]
    fn docker_hub_is_reached_at_its_api_host_and_elsewhere_only_where_the_check_admits() {
        let http = reqwest::Client::new();
        let hub = Client::new(http.clone(), "docker.io");
        assert_eq!(hub.endpoint(), "docker.io");
        assert_eq!(hub.base, "https://registry-1.docker.io");
        let client = Client::new(http, "registry.test").with_check(super::UrlCheck::new(|url| {
            if url.starts_with("https://storage.test/") {
                Ok(())
            } else {
                Err("not admitted".into())
            }
        }));
        assert!(client.own("https://registry.test/v2/a/b/blobs/uploads/1"));
        assert!(client.own("https://registry.test?x"));
        assert!(
            !client.own("https://registry.test.evil/v2/"),
            "a longer host is another host"
        );
        assert!(client.may_fetch("https://registry.test/v2/a").is_ok());
        assert!(client.may_fetch("https://storage.test/blob?sig=1").is_ok());
        assert!(matches!(
            client.may_fetch("https://169.254.169.254/latest"),
            Err(RegistryError::Denied(why)) if why.contains("not admitted")
        ));
    }
}
