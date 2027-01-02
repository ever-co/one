//! `ever-one-k8s-apply` — the one Kubernetes API client of Ever One (spec 028 / H07 decision 1).
//!
//! It is the `hosting` plugin's client grown into a crate, so that `hosting`, `runner-k8s` and the
//! `kubernetes` target adapter talk to a cluster the same way: plain REST over `reqwest` with
//! rustls, objects as [`serde_json::Value`], no generated API types.
//!
//! - [`Client::apply`] is a server-side apply owned by the field manager `ever-one` (forced), so
//!   a second apply of the same object is idempotent.
//! - [`Client::delete`] treats an object that is already gone as done.
//! - [`Client::call`] is the general request the other verbs are built on: it answers the status
//!   and the body whatever the status, and fails only when the API server was not reached.
//!
//! **The request shapes are a contract.** `hosting` and `runner-k8s` sent these exact requests
//! before this crate existed (method, path and query, `Content-Type`, body bytes); the tests of
//! this crate pin them byte for byte against [`testing::FakeApiServer`].
//!
//! A [`Client`] does not build its own HTTP client: the plugin that owns the connection builds it
//! (`ever-one-outbound` limits it to the plugin's declared hosts, rule R14) and hands it over with
//! the API server's base URL and the bearer token. [`connect`] reads the two connections every user
//! shares: the pod's own service account, or a configured API server.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod attached;
pub mod connect;
pub mod kubeconfig;
pub mod stream;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use ever_one_core::OneError;
use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, StatusCode};
use serde_json::Value;

/// The field manager every object Ever One applies is owned by.
pub const FIELD_MANAGER: &str = "ever-one";

/// The `Content-Type` of a server-side apply.
pub const APPLY_CONTENT_TYPE: &str = "application/apply-patch+yaml";

/// The `Content-Type` of a JSON merge patch.
pub const MERGE_PATCH_CONTENT_TYPE: &str = "application/merge-patch+json";

/// The `Accept` of [`Client::list_metadata`]: the API server answers each object's metadata
/// only (a `PartialObjectMetadataList`), so a Secret's data never leaves the cluster. A server
/// that cannot answer that form falls back to plain JSON (the second entry).
pub const METADATA_LIST_ACCEPT: &str =
    "application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1,application/json";

/// How much of an API server's error body an error message carries.
const ERROR_BODY_CHARS: usize = 300;

/// The largest answer read from an API server. A cluster is attached by a workspace and may
/// answer anything; a larger body is refused rather than held in memory.
pub const MAX_ANSWER_BYTES: usize = 32 * 1024 * 1024;

/// The page size of [`Client::list`].
const PAGE: usize = 500;

/// Pages a list may take beyond the ones its items can fill: an API server may answer a page
/// with fewer items than asked for (a label selector filters after paging), but not forever.
const PAGE_SLACK: usize = 10;

/// Why a call to a cluster failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KubeError {
    /// The API server was not reached (DNS, TCP, TLS, a timeout).
    #[error("{0}")]
    Transport(String),
    /// The API server answered something that cannot be used: a body larger than
    /// [`MAX_ANSWER_BYTES`], or a list answer that is not a list (a proxy's sign-in page).
    #[error("{0}")]
    Invalid(String),
    /// The API server answered with a status the verb does not accept.
    #[error("{status} {doing} {path}: {body}")]
    Status {
        /// The status it answered.
        status: StatusCode,
        /// What was being done, in the words the message uses (`applying`, `deleting`).
        doing: &'static str,
        /// The object's path.
        path: String,
        /// The start of the body it answered.
        body: String,
    },
}

impl KubeError {
    /// The status the API server answered, when it answered.
    #[must_use]
    pub const fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Transport(_) | Self::Invalid(_) => None,
            Self::Status { status, .. } => Some(*status),
        }
    }

    fn refused(doing: &'static str, path: &str, answer: &Answer) -> Self {
        Self::Status {
            status: answer.status,
            doing,
            path: path.to_owned(),
            body: answer.text().chars().take(ERROR_BODY_CHARS).collect(),
        }
    }
}

impl From<KubeError> for OneError {
    fn from(e: KubeError) -> Self {
        Self::Upstream {
            service: "kubernetes".into(),
            message: e.to_string(),
        }
    }
}

/// What a request carries.
#[derive(Debug, Clone, Copy)]
pub enum Body<'a> {
    /// Nothing.
    None,
    /// A JSON document (`Content-Type: application/json`).
    Json(&'a Value),
    /// A JSON merge patch.
    MergePatch(&'a Value),
    /// A server-side apply configuration.
    Apply(&'a Value),
}

/// What an API server answered: any status, with the body as it came.
#[derive(Debug, Clone)]
pub struct Answer {
    /// The status.
    pub status: StatusCode,
    bytes: Vec<u8>,
}

impl Answer {
    /// The body as JSON; `Null` when it is not JSON.
    #[must_use]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }

    /// The body as text.
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    /// The body as it came.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// What a process answered through the API server's proxy ([`Client::proxy`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxied {
    /// The status.
    pub status: StatusCode,
    /// The headers, without the hop-by-hop ones.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

/// Headers a proxy hop never passes on (RFC 9110 §7.6.1), the length the client sets itself, and
/// `Authorization`, which carries the API server's credential.
const NOT_FORWARDED: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
    "authorization",
];

/// How a server-side apply is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyOpts {
    /// Take fields another manager owns (`force=true`). On by default: Ever One owns what it
    /// applies.
    pub force: bool,
    /// Validate and answer what would be stored, without storing it (`dryRun=All`).
    pub dry_run: bool,
}

impl Default for ApplyOpts {
    fn default() -> Self {
        Self {
            force: true,
            dry_run: false,
        }
    }
}

/// A connection to one cluster's API server.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    api: String,
    token: String,
    streams: Option<std::sync::Arc<stream::StreamConfig>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the token.
        f.debug_struct("Client")
            .field("api", &self.api)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for the API server at `api` (its base URL; a trailing `/` is dropped), sending
    /// `token` as the bearer token on every request. `http` carries the trust roots, the timeout
    /// and the host allow-list its owner built it with.
    #[must_use]
    pub fn new(http: reqwest::Client, api: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            http,
            api: api.into().trim_end_matches('/').to_owned(),
            token: token.into(),
            streams: None,
        }
    }

    /// The same client, able to open streams (`pods/exec`) as `config` says.
    #[must_use]
    pub fn with_streams(mut self, config: stream::StreamConfig) -> Self {
        self.streams = Some(std::sync::Arc::new(config));
        self
    }

    /// Opens an exec session at `path` (`/api/v1/namespaces/…/pods/…/exec?…`).
    ///
    /// # Errors
    /// [`KubeError::Transport`] when the client has no stream configuration or the server was
    /// not reached; [`KubeError::Status`] when it refused.
    pub async fn exec(&self, path: &str) -> Result<stream::ExecStream, KubeError> {
        let config = self
            .streams
            .as_ref()
            .ok_or_else(|| KubeError::Transport("this connection cannot open streams".into()))?;
        stream::ExecStream::open(config, path).await
    }

    /// The API server's base URL.
    #[must_use]
    pub fn api(&self) -> &str {
        &self.api
    }

    /// One request: `path` is the object's path, with its query when it has one. Answers the
    /// status and the body whatever the status.
    ///
    /// # Errors
    /// [`KubeError::Transport`] when the API server was not reached.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
    ) -> Result<Answer, KubeError> {
        self.send(method, path, body, None).await
    }

    /// Calls a process through the API server's proxy (a path like
    /// `/api/v1/namespaces/<ns>/services/<name>:<port>/proxy/<path>`; spec 028): `method`,
    /// `headers` and `body` as given, except the hop-by-hop headers and `Authorization`, which
    /// carries the API server's own credential (the API server drops it before proxying). The
    /// answer is the process's status, headers and body, refused past `max_bytes`.
    ///
    /// # Errors
    /// [`KubeError::Invalid`] for a header that is not one, or an answer larger than `max_bytes`;
    /// [`KubeError::Transport`] when the API server was not reached.
    pub async fn proxy(
        &self,
        method: Method,
        path: &str,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_bytes: usize,
    ) -> Result<Proxied, KubeError> {
        let mut request = self.http.request(method, format!("{}{path}", self.api));
        for (name, value) in headers {
            if NOT_FORWARDED.iter().any(|n| name.eq_ignore_ascii_case(n)) {
                continue;
            }
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| KubeError::Invalid(format!("`{name}` is not a header name")))?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
                KubeError::Invalid(format!("the `{name}` header's value is not one"))
            })?;
            request = request.header(name, value);
        }
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        if !body.is_empty() {
            request = request.body(body);
        }
        let mut response = request.send().await.map_err(|e| transport(&e))?;
        let status = response.status();
        let headers = response
            .headers()
            .iter()
            .filter(|(name, _)| {
                !NOT_FORWARDED
                    .iter()
                    .any(|n| name.as_str().eq_ignore_ascii_case(n))
            })
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|v| (name.as_str().to_owned(), v.to_owned()))
            })
            .collect();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| transport(&e))? {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(KubeError::Invalid(format!(
                    "the answer is larger than {max_bytes} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Proxied {
            status,
            headers,
            body: bytes,
        })
    }

    /// [`Client::call`] with an `Accept` header when `accept` is given.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        accept: Option<&str>,
    ) -> Result<Answer, KubeError> {
        let request = self.http.request(method, format!("{}{path}", self.api));
        let request = match accept {
            Some(accept) => request.header(reqwest::header::ACCEPT, accept),
            None => request,
        };
        // A connection that signs in with a client certificate has no token: no header then.
        let request = if self.token.is_empty() {
            request
        } else {
            request.bearer_auth(&self.token)
        };
        let request = match body {
            Body::None => request,
            Body::Json(value) => request.json(value),
            Body::MergePatch(value) => request
                .header(CONTENT_TYPE, MERGE_PATCH_CONTENT_TYPE)
                .body(value.to_string()),
            Body::Apply(value) => request
                .header(CONTENT_TYPE, APPLY_CONTENT_TYPE)
                .body(value.to_string()),
        };
        let mut response = request.send().await.map_err(|e| transport(&e))?;
        let status = response.status();
        // The status is the answer; a body that cannot be read to its end counts as empty (as
        // the callers this client was factored from treated it). A body is read chunk by chunk
        // and refused past `MAX_ANSWER_BYTES`, so an API server cannot make this process hold
        // what it likes.
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > MAX_ANSWER_BYTES {
                        return Err(KubeError::Invalid(format!(
                            "the answer to {} is larger than {} MiB",
                            path.split('?').next().unwrap_or(path),
                            MAX_ANSWER_BYTES / (1024 * 1024)
                        )));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(_) => {
                    bytes.clear();
                    break;
                }
            }
        }
        Ok(Answer { status, bytes })
    }

    /// Server-side apply: create or update, idempotently, owned by [`FIELD_MANAGER`].
    ///
    /// # Errors
    /// The API server was not reached, or refused the object.
    pub async fn apply(&self, path: &str, object: &Value) -> Result<(), KubeError> {
        self.apply_with(path, object, ApplyOpts::default())
            .await
            .map(|_| ())
    }

    /// Server-side apply with options; answers the object as the API server holds it (or, in a
    /// dry run, as it would).
    ///
    /// # Errors
    /// The API server was not reached, or refused the object.
    pub async fn apply_with(
        &self,
        path: &str,
        object: &Value,
        opts: ApplyOpts,
    ) -> Result<Value, KubeError> {
        let mut query = format!("{path}?fieldManager={FIELD_MANAGER}");
        if opts.force {
            query.push_str("&force=true");
        }
        if opts.dry_run {
            query.push_str("&dryRun=All");
        }
        let answer = self
            .call(Method::PATCH, &query, Body::Apply(object))
            .await?;
        if answer.status.is_success() {
            Ok(answer.json())
        } else {
            Err(KubeError::refused("applying", path, &answer))
        }
    }

    /// Deletes an object; one that is already gone is fine.
    ///
    /// # Errors
    /// The API server was not reached, or refused the delete.
    pub async fn delete(&self, path: &str) -> Result<(), KubeError> {
        let answer = self.call(Method::DELETE, path, Body::None).await?;
        if answer.status.is_success() || answer.status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(KubeError::refused("deleting", path, &answer))
        }
    }

    /// Lists a collection: every item, following `continue` pages of 500 items, at most
    /// `max_items` in all (a longer list is cut and says so), and at most `max_items / 500 + 10`
    /// pages (a server that keeps answering `continue` is cut there too). Each page's body is
    /// at most [`MAX_ANSWER_BYTES`]. `query` is added to every page's request
    /// (`labelSelector=…`).
    ///
    /// # Errors
    /// The API server was not reached, refused the read (a missing collection is an empty
    /// list), or answered a success that is not a list ([`KubeError::Invalid`]).
    pub async fn list(
        &self,
        path: &str,
        query: &str,
        max_items: usize,
    ) -> Result<Listed, KubeError> {
        self.list_as(path, query, max_items, None).await
    }

    /// [`Client::list`] asking for each object's **metadata only** ([`METADATA_LIST_ACCEPT`]):
    /// names, labels and annotations, never a `data` or `spec`. What a caller reads from Secrets
    /// it must not see the values of.
    ///
    /// # Errors
    /// As [`Client::list`].
    pub async fn list_metadata(
        &self,
        path: &str,
        query: &str,
        max_items: usize,
    ) -> Result<Listed, KubeError> {
        self.list_as(path, query, max_items, Some(METADATA_LIST_ACCEPT))
            .await
    }

    async fn list_as(
        &self,
        path: &str,
        query: &str,
        max_items: usize,
        accept: Option<&str>,
    ) -> Result<Listed, KubeError> {
        let max_pages = max_items / PAGE + PAGE_SLACK;
        let mut items = Vec::new();
        let mut next: Option<String> = None;
        for _ in 0..max_pages {
            let mut url = format!("{path}?limit={PAGE}");
            if !query.is_empty() {
                url.push('&');
                url.push_str(query);
            }
            if let Some(token) = &next {
                url.push_str("&continue=");
                url.push_str(&encode_query(token));
            }
            let answer = self.send(Method::GET, &url, Body::None, accept).await?;
            if answer.status == StatusCode::NOT_FOUND {
                return Ok(Listed { items, cut: false });
            }
            if !answer.status.is_success() {
                return Err(KubeError::refused("listing", path, &answer));
            }
            let body = answer.json();
            // A success that is not a list (an authenticating proxy's page, an empty object) is
            // not an empty list: taking it for one would make everything listed before vanish.
            let Some(page) = body["items"].as_array() else {
                return Err(KubeError::Invalid(format!(
                    "the answer listing {path} is not a list"
                )));
            };
            for item in page {
                if items.len() == max_items {
                    return Ok(Listed { items, cut: true });
                }
                items.push(item.clone());
            }
            match body["metadata"]["continue"].as_str() {
                Some(token) if !token.is_empty() => next = Some(token.to_owned()),
                _ => return Ok(Listed { items, cut: false }),
            }
        }
        // More pages than the items asked for can fill: say the list was cut.
        Ok(Listed { items, cut: true })
    }

    /// Reads an object; `None` when it does not exist.
    ///
    /// # Errors
    /// The API server was not reached, or refused the read.
    pub async fn get(&self, path: &str) -> Result<Option<Value>, KubeError> {
        let answer = self.call(Method::GET, path, Body::None).await?;
        if answer.status == StatusCode::NOT_FOUND {
            Ok(None)
        } else if answer.status.is_success() {
            Ok(Some(answer.json()))
        } else {
            Err(KubeError::refused("reading", path, &answer))
        }
    }
}

/// What [`Client::list`] read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listed {
    /// The items, in the order the API server gave them.
    pub items: Vec<Value>,
    /// More items existed than were asked for.
    pub cut: bool,
}

/// `text` percent-encoded for a query value (a `continue` token is base64 with `=` and `+`;
/// an exec command's arguments are anything).
#[must_use]
pub fn encode_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
    out
}

fn transport(e: &reqwest::Error) -> KubeError {
    KubeError::Transport(e.to_string())
}

#[cfg(test)]
mod tests {
    use reqwest::{Method, StatusCode};
    use serde_json::json;

    use super::testing::FakeApiServer;
    use super::{ApplyOpts, Body, Client, KubeError};

    async fn client(fake: &FakeApiServer) -> Client {
        Client::new(reqwest::Client::new(), fake.serve().await, "t0ken")
    }

    /// The request `hosting` sent for an apply before this crate existed, byte for byte.
    #[tokio::test]
    async fn an_apply_is_the_request_hosting_always_sent() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        let object = json!({ "apiVersion": "v1", "kind": "Secret", "metadata": { "name": "s" },
                             "stringData": { "B": "2", "A": "1" } });
        kube.apply("/api/v1/namespaces/sites/secrets/s", &object)
            .await
            .unwrap();
        let calls = fake.take();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.method, Method::PATCH);
        assert_eq!(call.path, "/api/v1/namespaces/sites/secrets/s");
        assert_eq!(
            call.query.as_deref(),
            Some("fieldManager=ever-one&force=true")
        );
        assert_eq!(
            call.content_type.as_deref(),
            Some("application/apply-patch+yaml")
        );
        assert_eq!(call.authorization.as_deref(), Some("Bearer t0ken"));
        assert_eq!(call.body, object.to_string().into_bytes());
        assert_eq!(
            String::from_utf8(call.body.clone()).unwrap(),
            r#"{"apiVersion":"v1","kind":"Secret","metadata":{"name":"s"},"stringData":{"A":"1","B":"2"}}"#,
            "the body is the object's compact JSON"
        );
    }

    #[tokio::test]
    async fn a_dry_run_says_so_and_a_gentle_apply_does_not_force() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        let dry = ApplyOpts {
            force: true,
            dry_run: true,
        };
        kube.apply_with("/api/v1/namespaces/n/configmaps/c", &json!({}), dry)
            .await
            .unwrap();
        let gentle = ApplyOpts {
            force: false,
            dry_run: false,
        };
        kube.apply_with("/api/v1/namespaces/n/configmaps/c", &json!({}), gentle)
            .await
            .unwrap();
        let queries: Vec<_> = fake.take().into_iter().map(|c| c.query).collect();
        assert_eq!(
            queries,
            [
                Some("fieldManager=ever-one&force=true&dryRun=All".to_owned()),
                Some("fieldManager=ever-one".to_owned()),
            ]
        );
    }

    /// The delete `hosting` sent: no query, no body; an object already gone is done.
    #[tokio::test]
    async fn a_delete_carries_nothing_and_tolerates_a_missing_object() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        let path = "/apis/apps/v1/namespaces/sites/deployments/d";
        kube.delete(path).await.unwrap();
        let call = fake.take().remove(0);
        assert_eq!(call.method, Method::DELETE);
        assert_eq!(call.query, None);
        assert_eq!(call.content_type, None);
        assert_eq!(call.body, Vec::<u8>::new());

        fake.answer_with(|_| Some((StatusCode::NOT_FOUND, json!({ "kind": "Status" }))));
        kube.delete(path).await.unwrap();

        // The control: any other refusal is an error, in the words `hosting` always used.
        fake.answer_with(|_| Some((StatusCode::SERVICE_UNAVAILABLE, json!({ "why": "down" }))));
        let error = kube.delete(path).await.unwrap_err();
        assert_eq!(error.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(
            error.to_string(),
            r#"503 Service Unavailable deleting /apis/apps/v1/namespaces/sites/deployments/d: {"why":"down"}"#
        );
    }

    #[tokio::test]
    async fn a_refused_apply_names_the_status_the_path_and_the_start_of_the_body() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        let long = "x".repeat(1000);
        fake.answer_with(move |_| Some((StatusCode::UNPROCESSABLE_ENTITY, json!(long))));
        let error = kube
            .apply("/api/v1/namespaces/n/secrets/s", &json!({}))
            .await
            .unwrap_err();
        let KubeError::Status { status, body, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(*status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body.chars().count(), 300, "the body is cut");
        assert!(
            error
                .to_string()
                .starts_with("422 Unprocessable Entity applying /api/v1/namespaces/n/secrets/s: "),
            "{error}"
        );
        let one: ever_one_core::OneError = error.into();
        assert!(
            matches!(&one, ever_one_core::OneError::Upstream { service, .. } if service == "kubernetes"),
            "{one:?}"
        );
    }

    /// The requests `runner-k8s` sent: a JSON create, a merge patch, a delete with a body.
    #[tokio::test]
    async fn the_general_call_sends_each_body_kind_as_runner_k8s_did() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        let doc = json!({ "b": 1, "a": 2 });
        let created = kube
            .call(
                Method::POST,
                "/api/v1/namespaces/n/secrets",
                Body::Json(&doc),
            )
            .await
            .unwrap();
        assert!(created.status.is_success());
        kube.call(
            Method::PATCH,
            "/api/v1/namespaces/n/secrets/s",
            Body::MergePatch(&doc),
        )
        .await
        .unwrap();
        kube.call(
            Method::DELETE,
            "/apis/batch/v1/namespaces/n/jobs/j",
            Body::Json(&doc),
        )
        .await
        .unwrap();
        let calls = fake.take();
        assert_eq!(calls[0].content_type.as_deref(), Some("application/json"));
        assert_eq!(calls[0].body, br#"{"a":2,"b":1}"#);
        assert_eq!(
            calls[1].content_type.as_deref(),
            Some("application/merge-patch+json")
        );
        assert_eq!(calls[1].body, br#"{"a":2,"b":1}"#);
        assert_eq!(calls[2].method, Method::DELETE);
        assert_eq!(calls[2].body, br#"{"a":2,"b":1}"#);
    }

    #[tokio::test]
    async fn a_list_follows_continue_pages_and_stops_at_its_cap() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        fake.answer_with(|call| {
            let query = call.query.clone().unwrap_or_default();
            let body = if query.contains("continue=t%2B1%3D") {
                json!({ "items": [{ "n": 3 }], "metadata": {} })
            } else {
                json!({ "items": [{ "n": 1 }, { "n": 2 }], "metadata": { "continue": "t+1=" } })
            };
            Some((StatusCode::OK, body))
        });
        let all = kube
            .list("/api/v1/nodes", "labelSelector=a%3Db", 10)
            .await
            .unwrap();
        assert_eq!(all.items.len(), 3);
        assert!(!all.cut);
        let calls = fake.take();
        assert_eq!(
            calls[0].query.as_deref(),
            Some("limit=500&labelSelector=a%3Db")
        );
        assert_eq!(
            calls[1].query.as_deref(),
            Some("limit=500&labelSelector=a%3Db&continue=t%2B1%3D")
        );
        let cut = kube.list("/api/v1/nodes", "", 2).await.unwrap();
        assert_eq!((cut.items.len(), cut.cut), (2, true));
        // A collection the cluster does not serve is an empty list.
        fake.answer_with(|_| Some((StatusCode::NOT_FOUND, json!({}))));
        assert_eq!(
            kube.list("/apis/x/v1/ys", "", 5).await.unwrap().items.len(),
            0
        );
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_list_or_never_ends_or_is_too_large_is_refused() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        // A sign-in page behind a proxy, answered 200: not an empty list.
        fake.answer_with(|_| Some((StatusCode::OK, json!({ "login": "please" }))));
        let error = kube.list("/apis/apps/v1/deployments", "", 10).await;
        assert!(matches!(error, Err(KubeError::Invalid(_))), "{error:?}");
        // The control: an empty list is a list.
        fake.answer_with(|_| Some((StatusCode::OK, json!({ "items": [], "metadata": {} }))));
        assert_eq!(
            kube.list("/apis/apps/v1/deployments", "", 10)
                .await
                .unwrap()
                .items,
            Vec::<serde_json::Value>::new()
        );

        // A server that answers `continue` forever: cut after a bounded number of pages.
        fake.answer_with(|_| {
            Some((
                StatusCode::OK,
                json!({ "items": [], "metadata": { "continue": "again" } }),
            ))
        });
        let _ = fake.take();
        let listed = kube
            .list("/apis/apps/v1/deployments", "", 1000)
            .await
            .unwrap();
        assert!(listed.cut);
        assert_eq!(fake.take().len(), 1000 / super::PAGE + super::PAGE_SLACK);

        // A body past the cap is refused, not held.
        let big = "x".repeat(super::MAX_ANSWER_BYTES);
        fake.answer_with(move |_| Some((StatusCode::OK, json!({ "items": [big] }))));
        let error = kube
            .list("/apis/apps/v1/deployments", "", 10)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, KubeError::Invalid(why) if why.contains("larger than 32 MiB")),
            "{error:?}"
        );
        let error = kube.get("/apis/apps/v1/namespaces/a/deployments/b").await;
        assert!(matches!(error, Err(KubeError::Invalid(_))));
    }

    #[tokio::test]
    async fn a_metadata_list_asks_for_metadata_only_and_a_plain_list_asks_for_nothing() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        fake.answer_with(|_| {
            Some((
                StatusCode::OK,
                json!({ "items": [{ "metadata": { "name": "a" } }], "metadata": {} }),
            ))
        });
        let listed = kube
            .list_metadata("/api/v1/secrets", "labelSelector=owner%3Dhelm", 10)
            .await
            .unwrap();
        assert_eq!(listed.items.len(), 1);
        kube.list("/api/v1/nodes", "", 10).await.unwrap();
        let calls = fake.take();
        assert_eq!(
            calls[0].accept.as_deref(),
            Some(super::METADATA_LIST_ACCEPT)
        );
        assert_eq!(
            calls[0].query.as_deref(),
            Some("limit=500&labelSelector=owner%3Dhelm")
        );
        // The control: a plain list's request is what it always was.
        assert_ne!(
            calls[1].accept.as_deref(),
            Some(super::METADATA_LIST_ACCEPT)
        );
    }

    #[tokio::test]
    async fn a_client_without_a_token_sends_no_authorization() {
        let fake = FakeApiServer::new();
        let kube = Client::new(reqwest::Client::new(), fake.serve().await, "");
        kube.get("/version").await.unwrap();
        assert_eq!(fake.take()[0].authorization, None);
    }

    #[tokio::test]
    async fn the_stand_in_also_serves_tls_with_its_own_ca() {
        let fake = FakeApiServer::new();
        let (url, ca) = fake.serve_tls().await;
        assert!(url.starts_with("https://127.0.0.1:"), "{url}");
        let roots = super::connect::cluster_ca(ca.as_bytes(), "the fake's CA").unwrap();
        let mut builder = reqwest::Client::builder().tls_built_in_root_certs(false);
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        let kube = Client::new(builder.build().unwrap(), &url, "t");
        assert_eq!(kube.get("/version").await.unwrap(), Some(json!({})));
        // The control: a client that does not trust the fake's CA is refused.
        let stranger = Client::new(reqwest::Client::new(), &url, "t");
        assert!(matches!(
            stranger.get("/version").await,
            Err(KubeError::Transport(_))
        ));
    }

    /// Spec 028: a proxied call carries the method, path, headers and body as given, except the
    /// hop-by-hop headers and the caller's `Authorization` (the client's own credential goes
    /// there); the answer comes back with its status, headers and body, and one larger than the cap
    /// is refused. Control: the same answer under the cap is returned whole.
    #[tokio::test]
    async fn a_proxied_call_passes_the_request_through_and_caps_the_answer() {
        use axum::http::HeaderMap;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        let app = axum::Router::new().fallback(
            move |method: axum::http::Method,
                  uri: axum::http::Uri,
                  headers: HeaderMap,
                  body: axum::body::Bytes| {
                let record = record.clone();
                async move {
                    let header = |n: &str| {
                        headers
                            .get(n)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("-")
                            .to_owned()
                    };
                    record.lock().unwrap().push(format!(
                        "{method} {uri} x-check={} authorization={} connection={} body={}",
                        header("x-check"),
                        header("authorization"),
                        header("connection"),
                        String::from_utf8_lossy(&body)
                    ));
                    (
                        axum::http::StatusCode::IM_A_TEAPOT,
                        [("x-answer", "yes")],
                        "short and stout",
                    )
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let kube = Client::new(reqwest::Client::new(), &url, "the-api-token");
        let path = "/api/v1/namespaces/n/services/web:http/proxy/ready?deep=1";
        let headers = vec![
            ("x-check".to_owned(), "1".to_owned()),
            ("Authorization".to_owned(), "Bearer someone-else".to_owned()),
            ("Connection".to_owned(), "x-check".to_owned()),
        ];
        let answer = kube
            .proxy(Method::POST, path, &headers, b"ping".to_vec(), 1024)
            .await
            .unwrap();
        assert_eq!(answer.status.as_u16(), 418);
        assert_eq!(answer.body, b"short and stout");
        assert!(
            answer
                .headers
                .iter()
                .any(|(n, v)| n == "x-answer" && v == "yes"),
            "{:?}",
            answer.headers
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [format!(
                "POST {path} x-check=1 authorization=Bearer the-api-token connection=- body=ping"
            )]
        );
        let capped = kube.proxy(Method::GET, path, &[], Vec::new(), 4).await;
        assert!(matches!(capped, Err(KubeError::Invalid(_))), "{capped:?}");
        let bad = kube
            .proxy(
                Method::GET,
                path,
                &[("bad header".into(), "x".into())],
                Vec::new(),
                1024,
            )
            .await;
        assert!(matches!(bad, Err(KubeError::Invalid(_))), "{bad:?}");
    }

    #[tokio::test]
    async fn a_get_answers_none_for_a_missing_object() {
        let fake = FakeApiServer::new();
        let kube = client(&fake).await;
        fake.answer_with(|call| {
            call.path
                .ends_with("/missing")
                .then(|| (StatusCode::NOT_FOUND, json!({})))
        });
        assert_eq!(
            kube.get("/api/v1/namespaces/n/pods/missing").await.unwrap(),
            None
        );
        assert_eq!(
            kube.get("/api/v1/namespaces/n/pods/there").await.unwrap(),
            Some(json!({}))
        );
    }

    #[tokio::test]
    async fn an_unreachable_api_server_is_a_transport_error() {
        // A port nothing listens on: bind one, then free it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let kube = Client::new(
            reqwest::Client::new(),
            format!("http://127.0.0.1:{port}/"),
            "s3cret-token",
        );
        assert_eq!(
            kube.api(),
            format!("http://127.0.0.1:{port}"),
            "the trailing slash is dropped"
        );
        let error = kube.get("/version").await.unwrap_err();
        assert_eq!(error.status(), None);
        assert!(matches!(error, KubeError::Transport(_)));
        assert!(
            !format!("{kube:?}").contains("s3cret-token"),
            "the token is never printed"
        );
    }
}
