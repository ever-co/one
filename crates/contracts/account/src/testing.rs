//! The conformance kit (spec 081 A-H60-1; feature `testing`): one suite every account provider
//! passes, the fake against its fixtures and each real provider against its recorded answers.
//!
//! [`run`] checks, on a [`Subject`]:
//!
//! 1. **verify**: the working credential is accepted and names an account;
//! 2. **paging**: every kind of [`AccountProvider::capabilities`] is listed page by page until the
//!    last, and every object the subject expects comes **exactly once** (none skipped, none twice,
//!    none of another kind); then the first object of each kind is **described**, plainly and with
//!    values (a provider without values answers `Unsupported`);
//! 3. **rate limits**: a scripted 429 with `Retry-After` comes back as
//!    [`AccountError::RateLimited`] carrying that delay, and the next call (no longer scripted)
//!    answers (the control);
//! 4. **a revoked credential** is [`AccountError::Unauthorized`], for verify and for a listing;
//! 5. **read calls only**: every request the provider sent is a `GET` (or `HEAD`), or a `POST` to
//!    one of [`AccountProvider::read_posts`] whose body asks for no change (no GraphQL
//!    `mutation`, [`mutates`]). Describing counts: a provider that writes there fails too.
//!
//! [`RecordingStandIn`] is the in-process HTTP double real providers are tested against: it serves
//! recorded answers and logs each request's method, path, query and body, which is the read-only
//! proof.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use ever_one_core::WorkspaceId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AccountCx, AccountError, AccountProvider, Credential};

/// One request a provider sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// The HTTP method (`GET`), or the operation's equivalent for a provider that makes no HTTP
    /// call (the fake records `GET` for each read).
    pub method: String,
    /// The path.
    pub path: String,
    /// The query string, without `?`.
    #[serde(default)]
    pub query: String,
    /// The body, as text.
    #[serde(default)]
    pub body: String,
}

/// What the suite runs against.
#[async_trait]
pub trait Subject: Send + Sync {
    /// The provider under test.
    fn provider(&self) -> Arc<dyn AccountProvider>;

    /// The workspace its calls are made for.
    fn workspace(&self) -> WorkspaceId;

    /// A credential the provider accepts.
    fn credential(&self) -> Credential;

    /// A credential the provider refuses (revoked).
    fn revoked(&self) -> Credential;

    /// Every object the provider holds for [`Subject::credential`]: native ids by kind.
    fn expected(&self) -> BTreeMap<String, BTreeSet<String>>;

    /// Makes the provider's next call answer 429 with `Retry-After: retry_after`.
    async fn rate_limit_next(&self, retry_after: Duration);

    /// Every request the provider sent so far, in order.
    fn requests(&self) -> Vec<Recorded>;
}

/// What a passing run saw.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Kinds listed.
    pub kinds: usize,
    /// Objects seen.
    pub objects: usize,
    /// Pages read.
    pub pages: usize,
    /// Requests checked for being reads.
    pub requests: usize,
    /// Objects described.
    pub described: usize,
}

/// The most pages one kind may take before the suite calls it a loop.
const MAX_PAGES: usize = 10_000;

/// The delay the suite scripts for its 429.
const RETRY_AFTER: Duration = Duration::from_secs(3);

/// The context of one suite call.
fn cx_for(workspace: WorkspaceId, credential: &Credential) -> AccountCx<'_> {
    AccountCx {
        workspace,
        connection: "acc_conformance",
        credential,
        deadline: Instant::now() + Duration::from_secs(30),
    }
}

/// Check 2 for one kind: every page until the last, each expected object exactly once.
async fn page_through(
    provider: &dyn AccountProvider,
    cx: &AccountCx<'_>,
    kind: &str,
    want: &BTreeSet<String>,
    failures: &mut Vec<String>,
    report: &mut Report,
) {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut page: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        if pages > MAX_PAGES {
            failures.push(format!("paging: {kind} never reached its last page"));
            break;
        }
        match provider.list(cx, kind, page.as_deref()).await {
            Ok(listed) => {
                for object in listed.objects {
                    if object.kind != kind {
                        failures.push(format!(
                            "paging: listing {kind} answered an object of {}",
                            object.kind
                        ));
                    }
                    *seen.entry(object.native_id).or_default() += 1;
                }
                match listed.next {
                    Some(next) => page = Some(next),
                    None => break,
                }
            }
            Err(e) => {
                failures.push(format!("paging: listing {kind} failed: {e}"));
                break;
            }
        }
    }
    report.pages += pages;
    report.kinds += 1;
    report.objects += seen.len();
    for (id, times) in &seen {
        if *times > 1 {
            failures.push(format!("paging: {kind} {id} came {times} times"));
        }
    }
    let got: BTreeSet<String> = seen.into_keys().collect();
    let missing: Vec<&String> = want.difference(&got).collect();
    let extra: Vec<&String> = got.difference(want).collect();
    if !missing.is_empty() {
        failures.push(format!("paging: {kind} never listed {missing:?}"));
    }
    if !extra.is_empty() {
        failures.push(format!("paging: {kind} listed unexpected {extra:?}"));
    }
}

/// Check 5: every request is a read.
fn check_reads(read_posts: &[&str], requests: &[Recorded], failures: &mut Vec<String>) {
    for request in requests {
        let method = request.method.to_ascii_uppercase();
        let reads = matches!(method.as_str(), "GET" | "HEAD")
            || (method == "POST" && read_posts.contains(&request.path.as_str()));
        if !reads {
            failures.push(format!(
                "read only: the provider sent {} {}",
                request.method, request.path
            ));
        } else if method == "POST" && mutates(&request.body) {
            failures.push(format!(
                "read only: the provider sent a mutation to the query endpoint {}",
                request.path
            ));
        }
    }
    if requests.is_empty() {
        failures.push("read only: no request was recorded (the proof cannot run)".to_owned());
    }
}

/// Whether a query endpoint's body asks for a change: a GraphQL document (the body's `query`, or
/// the body itself) with a `mutation` operation (or a `subscription`, which a read never needs).
#[must_use]
pub fn mutates(body: &str) -> bool {
    let mut documents = Vec::new();
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(fields)) => {
            if let Some(Value::String(query)) = fields.get("query") {
                documents.push(query.clone());
            }
        }
        Ok(Value::Array(batch)) => documents.extend(
            batch
                .iter()
                .filter_map(|op| op.get("query").and_then(Value::as_str).map(str::to_owned)),
        ),
        _ => documents.push(body.to_owned()),
    }
    documents.iter().any(|document| {
        // String literals and comments say nothing about the operation.
        let mut words = String::new();
        let mut in_string = false;
        let mut in_comment = false;
        for c in document.chars() {
            match c {
                '\n' if in_comment => in_comment = false,
                _ if in_comment => {}
                '"' => in_string = !in_string,
                _ if in_string => {}
                '#' => in_comment = true,
                c if c.is_ascii_alphanumeric() || c == '_' => words.push(c),
                _ => words.push(' '),
            }
        }
        words
            .split_whitespace()
            .any(|word| word == "mutation" || word == "subscription")
    })
}

/// Runs the suite on `subject`; `Err` lists every failure.
///
/// # Errors
/// One line per failed check.
#[allow(
    clippy::too_many_lines,
    reason = "the suite's checks, one after the other, read top to bottom"
)]
pub async fn run(subject: &dyn Subject) -> Result<Report, Vec<String>> {
    let provider = subject.provider();
    let workspace = subject.workspace();
    let good = subject.credential();
    let mut failures = Vec::new();
    let mut report = Report::default();

    // 1. verify
    match provider.verify(&cx_for(workspace, &good)).await {
        Ok(verified) if !verified.external_id.is_empty() => {}
        Ok(_) => failures.push("verify: the account has no external id".to_owned()),
        Err(e) => failures.push(format!("verify: the working credential was refused: {e}")),
    }

    // 2. paging
    let expected = subject.expected();
    let capabilities = provider.capabilities();
    for kind in expected.keys() {
        if !capabilities.contains(&kind.as_str()) {
            failures.push(format!(
                "paging: {kind} holds objects but is not a capability"
            ));
        }
    }
    for kind in &capabilities {
        let want = expected.get(*kind).cloned().unwrap_or_default();
        page_through(
            provider.as_ref(),
            &cx_for(workspace, &good),
            kind,
            &want,
            &mut failures,
            &mut report,
        )
        .await;
    }

    // 2b. describe: the first expected object of each kind, plain and with values (a provider
    // without values answers `Unsupported`); what it sends is checked as a read in step 5.
    for (kind, ids) in &expected {
        let Some(id) = ids.iter().next() else {
            continue;
        };
        report.described += 1;
        match provider
            .describe(&cx_for(workspace, &good), kind, id, false)
            .await
        {
            Ok(described) if described.object.native_id == *id => {}
            Ok(described) => failures.push(format!(
                "describe: {kind} {id} answered {}",
                described.object.native_id
            )),
            Err(e) => failures.push(format!("describe: {kind} {id} failed: {e}")),
        }
        match provider
            .describe(&cx_for(workspace, &good), kind, id, true)
            .await
        {
            Ok(_) | Err(AccountError::Unsupported(_)) => {}
            Err(e) => failures.push(format!("describe with values: {kind} {id} failed: {e}")),
        }
    }

    // 3. a scripted 429, then the control
    if let Some(kind) = capabilities.first() {
        subject.rate_limit_next(RETRY_AFTER).await;
        match provider.list(&cx_for(workspace, &good), kind, None).await {
            Err(AccountError::RateLimited {
                retry_after: Some(after),
            }) if after == RETRY_AFTER => {}
            other => failures.push(format!(
                "rate limit: a 429 with Retry-After {}s answered {other:?}",
                RETRY_AFTER.as_secs()
            )),
        }
        if let Err(e) = provider.list(&cx_for(workspace, &good), kind, None).await {
            failures.push(format!(
                "rate limit: the call after the scripted 429 failed: {e}"
            ));
        }
    }

    // 4. a revoked credential
    let revoked = subject.revoked();
    match provider.verify(&cx_for(workspace, &revoked)).await {
        Err(AccountError::Unauthorized(_)) => {}
        other => failures.push(format!(
            "revoked: verify answered {:?}",
            other.map(|v| v.external_id)
        )),
    }
    if let Some(kind) = capabilities.first() {
        match provider
            .list(&cx_for(workspace, &revoked), kind, None)
            .await
        {
            Err(AccountError::Unauthorized(_)) => {}
            other => failures.push(format!(
                "revoked: listing {kind} answered {:?}",
                other.map(|page| page.objects.len())
            )),
        }
    }

    // 5. read calls only
    let requests = subject.requests();
    report.requests = requests.len();
    check_reads(provider.read_posts(), &requests, &mut failures);

    if failures.is_empty() {
        Ok(report)
    } else {
        Err(failures)
    }
}

/// One recorded answer of a [`RecordingStandIn`] (the file format of `tests/recorded/*.json`: a
/// JSON array of these).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    /// The method it answers (`GET`).
    pub method: String,
    /// The path it answers.
    pub path: String,
    /// The query it answers (parameters in any order).
    #[serde(default)]
    pub query: String,
    /// The status.
    #[serde(default = "ok")]
    pub status: u16,
    /// Headers to send.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The body: a JSON value, or text when it is a string.
    #[serde(default)]
    pub body: Value,
}

const fn ok() -> u16 {
    200
}

impl Recording {
    /// A `GET path?query` answered 200 with `body`.
    #[must_use]
    pub fn get(path: &str, query: &str, body: Value) -> Self {
        Self {
            method: "GET".into(),
            path: path.into(),
            query: query.into(),
            status: 200,
            headers: BTreeMap::new(),
            body,
        }
    }
}

#[derive(Debug, Default)]
struct StandIn {
    answers: Vec<Recording>,
    requests: Vec<Recorded>,
    /// The next this many requests answer 429.
    limited: u32,
    retry_after: Duration,
    /// When set, a request without `Authorization: Bearer <this>` answers 401.
    bearer: Option<String>,
}

type Shared = Arc<Mutex<StandIn>>;

fn lock(state: &Shared) -> std::sync::MutexGuard<'_, StandIn> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A query string with its parameters sorted, so `b=2&a=1` matches `a=1&b=2`.
fn normal_query(query: &str) -> String {
    let mut pairs: Vec<&str> = query.split('&').filter(|p| !p.is_empty()).collect();
    pairs.sort_unstable();
    pairs.join("&")
}

/// An in-process HTTP double that serves recorded answers and records every request.
#[derive(Debug)]
pub struct RecordingStandIn {
    url: String,
    state: Shared,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for RecordingStandIn {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RecordingStandIn {
    /// Starts a stand-in on a free local port serving `answers`.
    ///
    /// # Errors
    /// The port cannot be bound.
    pub async fn start(answers: Vec<Recording>) -> std::io::Result<Self> {
        let state: Shared = Arc::new(Mutex::new(StandIn {
            answers,
            ..StandIn::default()
        }));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let url = format!("http://{}", listener.local_addr()?);
        let app = Router::new().fallback(answer).with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { url, state, task })
    }

    /// The recorded answers in the file at `path` (a JSON array of [`Recording`]s).
    ///
    /// # Errors
    /// The file cannot be read or is not such an array.
    pub fn load(path: &std::path::Path) -> std::io::Result<Vec<Recording>> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(std::io::Error::other)
    }

    /// The base URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Every request so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<Recorded> {
        lock(&self.state).requests.clone()
    }

    /// Adds or replaces an answer.
    pub fn answer(&self, recording: Recording) {
        let mut state = lock(&self.state);
        let query = normal_query(&recording.query);
        state.answers.retain(|a| {
            !(a.method.eq_ignore_ascii_case(&recording.method)
                && a.path == recording.path
                && normal_query(&a.query) == query)
        });
        state.answers.push(recording);
    }

    /// Makes the next `calls` requests answer 429 with `Retry-After: retry_after` (in seconds).
    pub fn rate_limit_next(&self, calls: u32, retry_after: Duration) {
        let mut state = lock(&self.state);
        state.limited = calls;
        state.retry_after = retry_after;
    }

    /// Accepts only `Authorization: Bearer <token>`; any other request answers 401.
    pub fn require_bearer(&self, token: &str) {
        lock(&self.state).bearer = Some(token.to_owned());
    }
}

async fn answer(
    State(state): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut stand_in = lock(&state);
    stand_in.requests.push(Recorded {
        method: method.as_str().to_owned(),
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or_default().to_owned(),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    if let Some(token) = &stand_in.bearer {
        let given = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if given != Some(token.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"id":"unauthorized","message":"Unable to authenticate you"}"#,
            )
                .into_response();
        }
    }
    if stand_in.limited > 0 {
        stand_in.limited -= 1;
        let after = stand_in.retry_after.as_secs().to_string();
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, after)],
            r#"{"id":"too_many_requests"}"#,
        )
            .into_response();
    }
    let query = normal_query(uri.query().unwrap_or_default());
    let found = stand_in
        .answers
        .iter()
        .find(|a| {
            a.method.eq_ignore_ascii_case(method.as_str())
                && a.path == uri.path()
                && normal_query(&a.query) == query
        })
        .cloned();
    drop(stand_in);
    let Some(recording) = found else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json")],
            r#"{"id":"not_found"}"#,
        )
            .into_response();
    };
    let status = StatusCode::from_u16(recording.status).unwrap_or(StatusCode::OK);
    let (content_type, text) = match recording.body {
        Value::String(text) => ("text/plain", text),
        other => ("application/json", other.to_string()),
    };
    let mut response = (status, text).into_response();
    if let Ok(value) = content_type.parse() {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    for (name, value) in recording.headers {
        if let (Ok(name), Ok(value)) = (
            name.parse::<header::HeaderName>(),
            value.parse::<header::HeaderValue>(),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use serde_json::{Value, json};

    use super::{Recorded, Recording, RecordingStandIn, Subject, mutates, run};
    use crate::{
        AccountCx, AccountError, AccountProvider, ConnectMethod, Credential, Described, Family,
        Field, ListPage, Method, ProviderObject, RateBudget, Verified,
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Good,
        Deletes,
        SkipsPage,
        /// Describing an object also patches it.
        DescribeWrites,
        /// Reads through a query endpoint (the control of `Mutation`).
        QueryRead,
        /// Sends a mutation to its query endpoint.
        Mutation,
    }

    /// A provider over HTTP, as a real one is, with one deliberate fault per mode.
    struct Double {
        base: String,
        mode: Mode,
        client: reqwest::Client,
    }

    impl Double {
        fn bearer(cx: &AccountCx<'_>) -> String {
            cx.credential
                .get("token")
                .map(|t| t.expose().to_owned())
                .unwrap_or_default()
        }

        async fn get(
            &self,
            cx: &AccountCx<'_>,
            path_and_query: &str,
        ) -> Result<Value, AccountError> {
            let response = self
                .client
                .get(format!("{}{path_and_query}", self.base))
                .bearer_auth(Self::bearer(cx))
                .send()
                .await
                .map_err(|e| AccountError::Transient(e.to_string()))?;
            match response.status().as_u16() {
                200 => response
                    .json()
                    .await
                    .map_err(|e| AccountError::Invalid(e.to_string())),
                401 => Err(AccountError::Unauthorized("refused".into())),
                429 => Err(AccountError::RateLimited {
                    retry_after: response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse().ok())
                        .map(Duration::from_secs),
                }),
                other => Err(AccountError::Transient(format!("status {other}"))),
            }
        }
    }

    #[async_trait]
    impl AccountProvider for Double {
        fn id(&self) -> &'static str {
            "double"
        }
        fn source_kind(&self) -> &'static str {
            "account.double"
        }
        fn title(&self) -> &'static str {
            "Double"
        }
        fn family(&self) -> Family {
            Family::Cloud
        }
        fn connect_methods(&self) -> Vec<ConnectMethod> {
            const FIELDS: &[Field] = &[Field {
                name: "token",
                label: "Token",
                secret: true,
                multiline: false,
                help: "",
            }];
            vec![ConnectMethod {
                method: Method::Token,
                fields: FIELDS,
                scopes: "read",
            }]
        }
        fn capabilities(&self) -> Vec<&'static str> {
            vec!["cloud.server"]
        }
        fn rate_budget(&self) -> RateBudget {
            RateBudget {
                per_hour: 100,
                burst: 10,
            }
        }
        fn read_posts(&self) -> &'static [&'static str] {
            match self.mode {
                Mode::QueryRead | Mode::Mutation => &["/graphql"],
                _ => &[],
            }
        }
        async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError> {
            let body = self.get(cx, "/v1/account").await?;
            let query = match self.mode {
                Mode::QueryRead => {
                    Some(r#"{"query":"query Me { viewer { id } } # no mutation here"}"#)
                }
                Mode::Mutation => Some(r#"{"query":"mutation Wipe { deleteAll { id } }"}"#),
                _ => None,
            };
            if let Some(query) = query {
                let _ = self
                    .client
                    .post(format!("{}/graphql", self.base))
                    .bearer_auth(Self::bearer(cx))
                    .body(query)
                    .send()
                    .await;
            }
            Ok(Verified {
                external_id: body["id"].as_str().unwrap_or_default().to_owned(),
                external_name: body["name"].as_str().unwrap_or_default().to_owned(),
                ..Verified::default()
            })
        }
        async fn list(
            &self,
            cx: &AccountCx<'_>,
            kind: &str,
            page: Option<&str>,
        ) -> Result<ListPage, AccountError> {
            let page = page.unwrap_or("1");
            let body = self
                .get(cx, &format!("/v1/objects?kind={kind}&page={page}"))
                .await?;
            let objects: Vec<ProviderObject> = body["objects"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| {
                    ProviderObject::new(
                        kind,
                        o["id"].as_str().unwrap_or_default(),
                        o["name"].as_str().unwrap_or_default(),
                    )
                })
                .collect();
            if self.mode == Mode::Deletes
                && let Some(first) = objects.first()
            {
                // The fault: a "cleanup" that writes at the provider.
                let _ = self
                    .client
                    .delete(format!("{}/v1/objects/{}", self.base, first.native_id))
                    .bearer_auth(Self::bearer(cx))
                    .send()
                    .await;
            }
            let mut next = body["next"].as_str().map(str::to_owned);
            if self.mode == Mode::SkipsPage && next.as_deref() == Some("2") {
                // The fault: an off-by-one that jumps over page 2.
                next = Some("3".into());
            }
            Ok(ListPage {
                objects,
                next,
                calls: 1,
            })
        }
        async fn describe(
            &self,
            cx: &AccountCx<'_>,
            kind: &str,
            native_id: &str,
            values: bool,
        ) -> Result<Described, AccountError> {
            if values {
                return Err(AccountError::Unsupported("values".into()));
            }
            let body = self.get(cx, &format!("/v1/objects/{native_id}")).await?;
            if self.mode == Mode::DescribeWrites {
                // The fault: describing "touches" the object at the provider.
                let _ = self
                    .client
                    .patch(format!("{}/v1/objects/{native_id}", self.base))
                    .bearer_auth(Self::bearer(cx))
                    .body("{}")
                    .send()
                    .await;
            }
            Ok(Described {
                object: ProviderObject::new(
                    kind,
                    body["id"].as_str().unwrap_or_default(),
                    body["name"].as_str().unwrap_or_default(),
                ),
                details: body,
                values: None,
            })
        }
    }

    struct OverHttp {
        stand_in: RecordingStandIn,
        provider: Arc<Double>,
        workspace: WorkspaceId,
    }

    #[async_trait]
    impl Subject for OverHttp {
        fn provider(&self) -> Arc<dyn AccountProvider> {
            self.provider.clone()
        }
        fn workspace(&self) -> WorkspaceId {
            self.workspace
        }
        fn credential(&self) -> Credential {
            Credential::new().with("token", "good-token")
        }
        fn revoked(&self) -> Credential {
            Credential::new().with("token", "revoked-token")
        }
        fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
            let ids = ["s1", "s2", "s3", "s4", "s5"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            BTreeMap::from([("cloud.server".to_owned(), ids)])
        }
        async fn rate_limit_next(&self, retry_after: Duration) {
            self.stand_in.rate_limit_next(1, retry_after);
        }
        fn requests(&self) -> Vec<Recorded> {
            self.stand_in.requests()
        }
    }

    fn recordings() -> Vec<Recording> {
        let page = |n: u32, ids: &[&str], next: Option<&str>| {
            Recording::get(
                "/v1/objects",
                &format!("page={n}&kind=cloud.server"),
                json!({
                    "objects": ids.iter().map(|id| json!({ "id": id, "name": format!("server {id}") })).collect::<Vec<_>>(),
                    "next": next,
                }),
            )
        };
        vec![
            Recording::get("/v1/account", "", json!({ "id": "team-1", "name": "Acme" })),
            page(1, &["s1", "s2"], Some("2")),
            page(2, &["s3", "s4"], Some("3")),
            page(3, &["s5"], None),
            Recording::get(
                "/v1/objects/s1",
                "",
                json!({ "id": "s1", "name": "server s1" }),
            ),
            Recording {
                method: "POST".into(),
                path: "/graphql".into(),
                query: String::new(),
                status: 200,
                headers: BTreeMap::new(),
                body: json!({ "data": {} }),
            },
        ]
    }

    async fn subject(mode: Mode) -> OverHttp {
        let stand_in = RecordingStandIn::start(recordings()).await.unwrap();
        stand_in.require_bearer("good-token");
        let provider = Arc::new(Double {
            base: stand_in.url().to_owned(),
            mode,
            client: reqwest::Client::new(),
        });
        OverHttp {
            stand_in,
            provider,
            workspace: WorkspaceId::new(),
        }
    }

    #[tokio::test]
    async fn a_well_behaved_provider_passes_the_suite() {
        let subject = subject(Mode::Good).await;
        let report = run(&subject).await.unwrap();
        assert_eq!(report.kinds, 1);
        assert_eq!(report.objects, 5);
        assert_eq!(report.pages, 3, "every page once");
        assert_eq!(report.described, 1);
        assert!(report.requests >= 5);
        // The stand-in recorded method, path and query of each request.
        let requests = subject.stand_in.requests();
        assert!(
            requests.iter().any(|r| r.path == "/v1/objects"
                && r.query.contains("page=2")
                && r.method == "GET")
        );
    }

    #[tokio::test]
    async fn the_suite_fails_a_provider_that_sends_one_delete() {
        let failures = run(&subject(Mode::Deletes).await).await.unwrap_err();
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("read only:") && f.contains("DELETE")),
            "{failures:?}"
        );
    }

    #[tokio::test]
    async fn the_suite_fails_a_provider_that_writes_through_describe() {
        let failures = run(&subject(Mode::DescribeWrites).await).await.unwrap_err();
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("read only:") && f.contains("PATCH")),
            "{failures:?}"
        );
    }

    #[tokio::test]
    async fn the_suite_fails_a_provider_that_sends_a_mutation_to_its_query_endpoint() {
        let failures = run(&subject(Mode::Mutation).await).await.unwrap_err();
        assert!(
            failures.iter().any(|f| f.contains("mutation")),
            "{failures:?}"
        );
        // Control: the same endpoint with a query passes.
        let subject = subject(Mode::QueryRead).await;
        run(&subject).await.unwrap();
        assert!(
            subject
                .stand_in
                .requests()
                .iter()
                .any(|r| r.method == "POST" && r.path == "/graphql")
        );
    }

    #[test]
    fn a_mutation_is_found_in_any_shape_of_body() {
        assert!(mutates(r#"{"query":"mutation { a }"}"#));
        assert!(mutates(
            r#"[{"query":"query { a }"},{"query":"mutation M { b }"}]"#
        ));
        assert!(mutates("mutation { raw }"));
        assert!(mutates(
            r#"{"query":"fragment F on X { id }\nmutation { a }"}"#
        ));
        // Controls: a query, a comment or a string that names the word.
        assert!(!mutates(r#"{"query":"query { a }"}"#));
        assert!(!mutates(r#"{"query":"query { a } # mutation"}"#));
        assert!(!mutates(r#"{"query":"query { a(note: \"mutation\") }"}"#));
        assert!(!mutates(""));
    }

    #[tokio::test]
    async fn the_suite_fails_a_provider_that_skips_a_page() {
        let failures = run(&subject(Mode::SkipsPage).await).await.unwrap_err();
        assert!(
            failures
                .iter()
                .any(|f| f.starts_with("paging:") && f.contains("s3") && f.contains("s4")),
            "{failures:?}"
        );
        assert!(
            !failures.iter().any(|f| f.starts_with("read only:")),
            "it only reads: {failures:?}"
        );
    }

    #[tokio::test]
    async fn the_stand_in_matches_queries_in_any_order_and_loads_files() {
        let stand_in = RecordingStandIn::start(recordings()).await.unwrap();
        let client = reqwest::Client::new();
        let body: Value = client
            .get(format!(
                "{}/v1/objects?kind=cloud.server&page=3",
                stand_in.url()
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["objects"][0]["id"], "s5");
        let missing = client
            .get(format!("{}/v1/nothing", stand_in.url()))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status().as_u16(), 404);
        let dir = std::env::temp_dir().join(format!("one-standin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("recorded.json");
        std::fs::write(&file, serde_json::to_string(&recordings()).unwrap()).unwrap();
        assert_eq!(RecordingStandIn::load(&file).unwrap(), recordings());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
