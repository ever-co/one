//! A fake **model provider** (spec 017 decision 26): the Anthropic Messages and `OpenAI` Chat
//! Completions / Responses wire on loopback (plain HTTP), answering from the instance agent's
//! recordings with the requested model echoed, checking the provider key, and following a script
//! per call (`429`, `500`, `529`, a slow stream) so the gateway's fallbacks, budgets and kill
//! switches can be proven without a live key. A test double, never a service.

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;

const ANTHROPIC_STREAM: &str = include_str!("../recordings/anthropic-messages-stream.sse");
const ANTHROPIC_JSON: &str = include_str!("../recordings/anthropic-messages.json");
const OPENAI_CHAT_STREAM: &str = include_str!("../recordings/openai-chat-stream.sse");
const OPENAI_CHAT_JSON: &str = include_str!("../recordings/openai-chat.json");
const OPENAI_RESPONSES_STREAM: &str = include_str!("../recordings/openai-responses-stream.sse");

/// What the provider does with the next call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStep {
    /// Answer from the recordings.
    Recorded,
    /// Answer with this status and a provider-shaped error body.
    Status(u16),
    /// Stream the recording with this pause between events (milliseconds).
    Slow(u64),
}

/// One request the provider received.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    /// The path.
    pub path: String,
    /// Headers, names lowercased.
    pub headers: BTreeMap<String, String>,
    /// The JSON body.
    pub body: serde_json::Value,
}

#[derive(Debug, Default)]
struct Store {
    key: String,
    script: VecDeque<ProviderStep>,
    requests: Vec<ProviderRequest>,
}

/// The fake provider. Cheap to clone; the server stops when the runtime does.
#[derive(Debug, Clone)]
pub struct FakeProvider {
    inner: Arc<Mutex<Store>>,
    url: String,
}

impl FakeProvider {
    /// Starts on `127.0.0.1:<ephemeral>`, accepting `key` (Anthropic `x-api-key` or a bearer).
    ///
    /// # Errors
    /// Binding.
    pub async fn start(key: &str) -> anyhow::Result<Self> {
        let inner = Arc::new(Mutex::new(Store {
            key: key.to_owned(),
            ..Store::default()
        }));
        let router = Router::new()
            .route("/v1/messages", post(answer))
            .route("/v1/messages/count_tokens", post(count))
            .route("/v1/chat/completions", post(answer))
            .route("/v1/responses", post(answer))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok(Self {
            inner,
            url: format!("http://127.0.0.1:{}", addr.port()),
        })
    }

    /// `http://127.0.0.1:<port>` (a provider's `base_url`).
    #[must_use]
    pub fn url(&self) -> String {
        self.url.clone()
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues what the next calls get (after the queue: [`ProviderStep::Recorded`]).
    pub fn script(&self, steps: impl IntoIterator<Item = ProviderStep>) {
        self.store().script.extend(steps);
    }

    /// The requests received, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<ProviderRequest> {
        self.store().requests.clone()
    }
}

fn locked(inner: &Mutex<Store>) -> MutexGuard<'_, Store> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn authorised(store: &Store, headers: &HeaderMap) -> bool {
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        });
    key == Some(store.key.as_str())
}

fn error_body(path: &str, status: u16) -> serde_json::Value {
    if path == "/v1/messages" {
        let kind = match status {
            429 => "rate_limit_error",
            529 => "overloaded_error",
            401 => "authentication_error",
            _ => "api_error",
        };
        serde_json::json!({ "type": "error", "error": { "type": kind, "message": format!("fake provider: {status}") } })
    } else {
        serde_json::json!({ "error": { "type": "server_error", "message": format!("fake provider: {status}") } })
    }
}

async fn answer(State(inner): State<Arc<Mutex<Store>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 64 << 20)
        .await
        .unwrap_or_default();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let path = parts.uri.path().to_owned();
    let step = {
        let mut st = locked(&inner);
        if !authorised(&st, &parts.headers) {
            return (StatusCode::UNAUTHORIZED, axum::Json(error_body(&path, 401))).into_response();
        }
        st.requests.push(ProviderRequest {
            path: path.clone(),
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
        st.script.pop_front().unwrap_or(ProviderStep::Recorded)
    };
    let pause = match step {
        ProviderStep::Status(status) => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            return (code, axum::Json(error_body(&path, status))).into_response();
        }
        ProviderStep::Slow(ms) => ms,
        ProviderStep::Recorded => 0,
    };
    let stream = json.get("stream").and_then(serde_json::Value::as_bool) == Some(true);
    let model = json
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("model")
        .replace('"', "");
    let text = match (path.as_str(), stream) {
        ("/v1/messages", true) => ANTHROPIC_STREAM,
        ("/v1/messages", false) => ANTHROPIC_JSON,
        ("/v1/chat/completions", true) => OPENAI_CHAT_STREAM,
        ("/v1/chat/completions", false) => OPENAI_CHAT_JSON,
        _ => OPENAI_RESPONSES_STREAM,
    }
    .replace("__MODEL__", &model);
    if text.starts_with('{') {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(text))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let chunks: Vec<String> = text.split_inclusive("\n\n").map(str::to_owned).collect();
    let body = futures_util::stream::unfold(chunks.into_iter(), move |mut it| async move {
        let chunk = it.next()?;
        if pause > 0 {
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
        Some((Ok::<_, Infallible>(Bytes::from(chunk)), it))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(axum::body::Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn count(State(inner): State<Arc<Mutex<Store>>>, headers: HeaderMap) -> Response {
    if !authorised(&locked(&inner), &headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(error_body("/v1/messages", 401)),
        )
            .into_response();
    }
    axum::Json(serde_json::json!({ "input_tokens": 1000 })).into_response()
}
