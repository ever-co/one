//! The fake inference gateway (IG §3.1): mTLS with an instance certificate plus the `etlp_…`
//! bearer token, the Anthropic Messages and `OpenAI` Chat Completions / Responses routes, replaying
//! recorded responses (checked in under `recordings/`, or queued by a test) with the
//! `X-Ever-Cost-Micros` header the relay meters, and the `429 budget_exhausted` of IG §4.5.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};

use crate::ca::{ClientAuth, DevCa};
use crate::tls::{PeerInstance, ServerGuard, bind_loopback, serve_tls};

const ANTHROPIC_STREAM: &str = include_str!("../recordings/anthropic-messages-stream.sse");
const ANTHROPIC_JSON: &str = include_str!("../recordings/anthropic-messages.json");
const OPENAI_CHAT_STREAM: &str = include_str!("../recordings/openai-chat-stream.sse");
const OPENAI_CHAT_JSON: &str = include_str!("../recordings/openai-chat.json");
const OPENAI_RESPONSES_STREAM: &str = include_str!("../recordings/openai-responses-stream.sse");

/// The response header carrying a call's cost (IG §3.1).
pub const COST_HEADER: &str = "x-ever-cost-micros";

/// What the fake gateway accepts and answers.
#[derive(Debug, Clone)]
pub struct GatewayOptions {
    /// The bearer token it accepts (`None`: [`crate::Fakes::start`] uses the fake bao's
    /// `llm.token`; a standalone gateway then accepts any bearer).
    pub token: Option<String>,
    /// `X-Ever-Cost-Micros` of a recorded response.
    pub cost_micros: u64,
}

impl Default for GatewayOptions {
    fn default() -> Self {
        Self {
            token: None,
            cost_micros: 1500,
        }
    }
}

/// One request the gateway received.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewayRequest {
    /// The path (`/v1/messages`, …).
    pub path: String,
    /// The query string, if any (`beta=true`).
    pub query: Option<String>,
    /// Headers, names lowercased (the bearer kept, for assertions; never logged).
    pub headers: BTreeMap<String, String>,
    /// The JSON body (`Null` when there is none or it is not JSON).
    pub body: serde_json::Value,
}

/// A queued response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canned {
    /// The status.
    pub status: u16,
    /// `Content-Type`.
    pub content_type: String,
    /// The body (an SSE body is streamed event by event).
    pub body: Vec<u8>,
    /// `X-Ever-Cost-Micros`; `None` sends the gateway's default.
    pub cost_micros: Option<u64>,
}

impl Canned {
    /// A JSON response.
    #[must_use]
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: serde_json::to_vec(value).unwrap_or_default(),
            cost_micros: None,
        }
    }

    /// A `200` SSE stream.
    #[must_use]
    pub fn sse(text: &str) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_owned(),
            body: text.as_bytes().to_vec(),
            cost_micros: None,
        }
    }
}

#[derive(Debug, Default)]
struct Store {
    token: Option<String>,
    cost_micros: u64,
    budget_exhausted: bool,
    queue: VecDeque<Canned>,
    scenario: Option<crate::scenario::Scenario>,
    requests: Vec<GatewayRequest>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<Store>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, Store> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The fake gateway. Cheap to clone; the server stops when the last clone drops.
#[derive(Debug, Clone)]
pub struct FakeGateway {
    inner: Arc<Inner>,
    url: String,
    _guard: Arc<ServerGuard>,
}

impl FakeGateway {
    /// Starts the gateway on `127.0.0.1:<ephemeral>` (client certificates from `ca` required).
    ///
    /// # Errors
    /// Binding or TLS.
    pub async fn start(ca: Arc<DevCa>, opts: GatewayOptions) -> anyhow::Result<Self> {
        let inner = Arc::new(Inner {
            state: Mutex::new(Store {
                token: opts.token,
                cost_micros: opts.cost_micros,
                ..Store::default()
            }),
        });
        let router = Router::new()
            .route("/v1/messages", post(infer))
            .route("/v1/chat/completions", post(infer))
            .route("/v1/responses", post(infer))
            .route("/v1/messages/count_tokens", post(count_tokens))
            .route("/v1/models", get(models))
            .route("/v1/budget", get(budget))
            .with_state(inner.clone());
        let (listener, addr) = bind_loopback().await?;
        let guard = serve_tls(listener, ca.server_config(ClientAuth::Required)?, router);
        Ok(Self {
            inner,
            url: format!("https://127.0.0.1:{}", addr.port()),
            _guard: Arc::new(guard),
        })
    }

    /// `https://127.0.0.1:<port>` (the `llm_url` of enrollment).
    #[must_use]
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Sets the bearer token accepted.
    pub fn set_token(&self, token: &str) {
        self.inner.state().token = Some(token.to_owned());
    }

    /// Queues a response for the next model call.
    pub fn push_response(&self, canned: Canned) {
        self.inner.state().queue.push_back(canned);
    }

    /// Drives a real harness: every call that offers tools gets the scenario's next tool call
    /// (after the queue is empty); `None` goes back to the recordings.
    pub fn set_scenario(&self, scenario: Option<crate::scenario::Scenario>) {
        self.inner.state().scenario = scenario;
    }

    /// The default `X-Ever-Cost-Micros`.
    pub fn set_cost_micros(&self, micros: u64) {
        self.inner.state().cost_micros = micros;
    }

    /// Answers every model call `429 {"error":"budget_exhausted"}` while `true`.
    pub fn set_budget_exhausted(&self, exhausted: bool) {
        self.inner.state().budget_exhausted = exhausted;
    }

    /// The requests received, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<GatewayRequest> {
        self.inner.state().requests.clone()
    }
}

fn unauthorized(why: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": "unauthorized", "detail": why })),
    )
        .into_response()
}

/// The refusal of a request without an instance certificate or the right bearer, if any.
fn refusal(store: &Store, peer: Option<&PeerInstance>, headers: &HeaderMap) -> Option<Response> {
    if peer.and_then(|p| p.0.as_ref()).is_none() {
        return Some(unauthorized("an instance client certificate is required"));
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match (&store.token, bearer) {
        (_, None) => Some(unauthorized("a bearer token is required")),
        (Some(expected), Some(got)) if expected != got => Some(unauthorized("unknown token")),
        _ => None,
    }
}

fn recorded(path: &str, body: &serde_json::Value) -> Canned {
    let stream = body.get("stream").and_then(serde_json::Value::as_bool) == Some(true);
    let model = body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("anthropic/claude-sonnet-5-5")
        .replace('"', "");
    let text = match (path, stream) {
        ("/v1/messages", true) => ANTHROPIC_STREAM,
        ("/v1/messages", false) => ANTHROPIC_JSON,
        ("/v1/chat/completions", true) => OPENAI_CHAT_STREAM,
        ("/v1/chat/completions", false) => OPENAI_CHAT_JSON,
        _ => OPENAI_RESPONSES_STREAM,
    };
    let text = text.replace("__MODEL__", &model);
    if text.starts_with('{') {
        Canned {
            status: 200,
            content_type: "application/json".to_owned(),
            body: text.into_bytes(),
            cost_micros: None,
        }
    } else {
        Canned::sse(&text)
    }
}

fn respond(canned: Canned, default_cost: u64) -> Response {
    let status = StatusCode::from_u16(canned.status).unwrap_or(StatusCode::OK);
    let cost = canned.cost_micros.unwrap_or(default_cost).to_string();
    let builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, canned.content_type.clone())
        .header(COST_HEADER, cost.clone());
    let body = if canned.content_type.starts_with("text/event-stream") {
        // One chunk per event, so a client sees a stream rather than one buffer; the real gateway
        // closes a stream with the cost comment (spec 017 decision 25), and so does this fake.
        let text = String::from_utf8_lossy(&canned.body).into_owned();
        let mut chunks: Vec<Result<Bytes, Infallible>> = text
            .split_inclusive("\n\n")
            .map(|chunk| Ok(Bytes::from(chunk.to_owned())))
            .collect();
        if status.is_success() {
            chunks.push(Ok(Bytes::from(format!(": x-ever-cost-micros={cost}\n\n"))));
        }
        axum::body::Body::from_stream(futures_util::stream::iter(chunks))
    } else {
        axum::body::Body::from(canned.body)
    };
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn infer(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 8 << 20)
        .await
        .unwrap_or_default();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let (canned, cost) = {
        let mut st = inner.state();
        if let Some(denied) = refusal(&st, parts.extensions.get::<PeerInstance>(), &parts.headers) {
            return denied;
        }
        st.requests.push(GatewayRequest {
            path: parts.uri.path().to_owned(),
            query: parts.uri.query().map(str::to_owned),
            headers: parts
                .headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_ascii_lowercase(),
                        String::from_utf8_lossy(v.as_bytes()).into_owned(),
                    )
                })
                .collect(),
            body: json.clone(),
        });
        if st.budget_exhausted {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                axum::Json(serde_json::json!({ "error": "budget_exhausted" })),
            )
                .into_response();
        }
        let path = parts.uri.path();
        let scripted = st
            .scenario
            .as_ref()
            .and_then(|s| s.answer(path, &json))
            .map(|answer| {
                let (content_type, body) = crate::scenario::render(path, &json, &answer);
                Canned {
                    status: 200,
                    content_type,
                    body,
                    cost_micros: None,
                }
            });
        let canned = st
            .queue
            .pop_front()
            .or(scripted)
            .unwrap_or_else(|| recorded(path, &json));
        (canned, st.cost_micros)
    };
    respond(canned, cost)
}

async fn count_tokens(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    if let Some(denied) = refusal(
        &inner.state(),
        request.extensions().get::<PeerInstance>(),
        request.headers(),
    ) {
        return denied;
    }
    axum::Json(serde_json::json!({ "input_tokens": 1000 })).into_response()
}

async fn models(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    if let Some(denied) = refusal(
        &inner.state(),
        request.extensions().get::<PeerInstance>(),
        request.headers(),
    ) {
        return denied;
    }
    axum::Json(serde_json::json!({
        "data": [
            { "id": "anthropic/claude-opus-5-5" },
            { "id": "anthropic/claude-sonnet-5-5" },
            { "id": "anthropic/claude-haiku-5-5" },
            { "id": "openai/gpt-5" },
            { "id": "openai/gpt-5-codex" },
            { "id": "openai/gpt-5-mini" }
        ]
    }))
    .into_response()
}

async fn budget(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    let st = inner.state();
    if let Some(denied) = refusal(
        &st,
        request.extensions().get::<PeerInstance>(),
        request.headers(),
    ) {
        return denied;
    }
    axum::Json(serde_json::json!({
        "exhausted": st.budget_exhausted,
        "hour_cost_usd_micros": 0,
    }))
    .into_response()
}
