//! The local model relay (IA §4.4; spec 016 decision 18). Runtimes never hold a credential: they
//! call `http://127.0.0.1:8787/anthropic/r/<run>/…` or `…/openai/r/<run>/v1/…` with the constant key
//! `ever-local`; the relay maps the run to its task, class and allowed models, forwards to Ever One's
//! inference gateway over mTLS with the `etlp_` token and the IG §3.1 headers, streams the answer
//! through, reads the usage and the gateway's `X-Ever-Cost-Micros`, and keeps the hourly budget
//! counter. Peer-uid filtering is the image's nftables rule (IA §4.4 item 1).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use ever_one_instance_proto::link::UsageSample;
use ever_one_instance_proto::routes::RuntimeKind;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;

/// The run name `OpenClaw`'s single Gateway uses (its config cannot name each run).
pub const OPENCLAW_ALIAS: &str = "openclaw";

/// The constant key runtimes are given (not a secret).
pub const LOCAL_KEY: &str = "ever-local";

/// What a run may call.
#[derive(Debug, Clone)]
pub struct RunRoute {
    /// The task.
    pub task_id: String,
    /// `plan`, `code`, `review`, `chat`, `cheap`.
    pub class: String,
    /// The runtime (`X-Ever-Runtime`).
    pub runtime: RuntimeKind,
    /// The run's class models plus every `cheap` model (`provider/model`).
    pub allowed: Vec<String>,
    /// The `cheap` models (for `downgrade_class`).
    pub cheap: Vec<String>,
}

/// What the relay tells the supervisor.
#[derive(Debug, Clone, PartialEq)]
pub enum RelayEvent {
    /// One model call's usage.
    Usage(UsageSample),
    /// The hourly counter crossed `warn_ratio` (`budget.80`).
    Budget80 {
        /// Spent this hour.
        used_micros: u64,
    },
    /// The hourly counter reached the budget, or the gateway said `budget_exhausted` (`budget.100`).
    Budget100 {
        /// `local` or `gateway`.
        source: &'static str,
    },
    /// A model outside the run's set was asked for (a diary note).
    ModelRefused {
        /// The run.
        run_id: String,
        /// The model.
        model: String,
    },
}

#[derive(Debug, Default)]
struct Budget {
    hour: i64,
    used_micros: u64,
    warned: bool,
    exhausted: bool,
}

/// The relay's shared state.
#[derive(Debug)]
pub struct Relay {
    routes: RwLock<HashMap<String, RunRoute>>,
    token: RwLock<Option<String>>,
    config_models: RwLock<Option<Vec<String>>>,
    bao_models: RwLock<Option<Vec<String>>>,
    downgrade: AtomicBool,
    budget: Mutex<Budget>,
    budget_micros: std::sync::atomic::AtomicU64,
    warn_ratio_ppm: std::sync::atomic::AtomicU64,
    llm_url: String,
    instance_id: String,
    client: Arc<crate::identity::MtlsClient>,
    events: mpsc::Sender<RelayEvent>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hour_of(t: OffsetDateTime) -> i64 {
    t.unix_timestamp().div_euclid(3600)
}

/// `provider/model` matches `model` and `provider/model`.
fn model_matches(allowed: &str, asked: &str) -> bool {
    allowed == asked || allowed.split_once('/').is_some_and(|(_, m)| m == asked)
}

impl Relay {
    /// A relay forwarding to `llm_url` with `client` (mTLS with the instance certificate).
    #[must_use]
    pub fn new(
        llm_url: &str,
        instance_id: &str,
        client: Arc<crate::identity::MtlsClient>,
        events: mpsc::Sender<RelayEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            routes: RwLock::new(HashMap::new()),
            token: RwLock::new(None),
            config_models: RwLock::new(None),
            bao_models: RwLock::new(None),
            downgrade: AtomicBool::new(false),
            budget: Mutex::new(Budget::default()),
            budget_micros: std::sync::atomic::AtomicU64::new(0),
            warn_ratio_ppm: std::sync::atomic::AtomicU64::new(800_000),
            llm_url: llm_url.trim_end_matches('/').to_owned(),
            instance_id: instance_id.to_owned(),
            client,
            events,
        })
    }

    /// Registers a run (before its harness starts).
    pub fn open_run(&self, run_id: &str, route: RunRoute) {
        self.routes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run_id.to_owned(), route);
    }

    /// Forgets a run: its calls get `403 run_unknown` from now on.
    pub fn close_run(&self, run_id: &str) {
        self.routes
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(run_id);
    }

    /// The inference token from bao-edge (`kv-instances/…/llm`), kept in memory only.
    pub fn set_token(&self, token: Option<String>) {
        *self.token.write().unwrap_or_else(PoisonError::into_inner) = token;
    }

    /// Whether a token is held.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// `config.update.allowed_models`: applies to the next call (decision 11a).
    pub fn set_config_models(&self, models: Option<Vec<String>>) {
        *self
            .config_models
            .write()
            .unwrap_or_else(PoisonError::into_inner) = models;
    }

    /// The bao-edge `relay` item's `allowed_models`. Both lists narrow; a model must pass each.
    pub fn set_bao_models(&self, models: Option<Vec<String>>) {
        *self
            .bao_models
            .write()
            .unwrap_or_else(PoisonError::into_inner) = models;
    }

    /// The hourly budget (micros; 0 = none) and the warning ratio.
    pub fn set_budget(&self, micros: u64, warn_ratio: f64) {
        self.budget_micros.store(micros, Ordering::Relaxed);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a ratio in 0..1"
        )]
        self.warn_ratio_ppm.store(
            (warn_ratio.clamp(0.0, 1.0) * 1_000_000.0) as u64,
            Ordering::Relaxed,
        );
    }

    /// `on_exhausted = downgrade_class`: `code`, `plan` and `review` go to the `cheap` model until
    /// the hour ends (IA §7.3).
    pub fn set_downgrade(&self, on: bool) {
        self.downgrade.store(on, Ordering::Relaxed);
    }

    /// Whether `downgrade_class` is in force.
    #[must_use]
    pub fn downgraded(&self) -> bool {
        self.downgrade.load(Ordering::Relaxed)
    }

    /// This hour's spend and the budget, `(used, budget)` in micros.
    #[must_use]
    pub fn budget_state(&self) -> (u64, u64) {
        let mut b = lock(&self.budget);
        let now = hour_of(OffsetDateTime::now_utc());
        if b.hour != now {
            *b = Budget {
                hour: now,
                ..Budget::default()
            };
            self.downgrade.store(false, Ordering::Relaxed);
        }
        (b.used_micros, self.budget_micros.load(Ordering::Relaxed))
    }

    /// `resume_task {budget_override}`: the hour's budget counts as not spent (the gateway stays
    /// authoritative).
    pub fn clear_exhausted(&self) {
        let _ = self.budget_state();
        lock(&self.budget).exhausted = false;
    }

    /// Whether the hour's budget is spent (new tasks stay queued, IA §7.3).
    #[must_use]
    pub fn exhausted(&self) -> bool {
        let _ = self.budget_state();
        lock(&self.budget).exhausted
    }

    /// Adds a call's cost; emits `budget.80` / `budget.100` once per hour each.
    async fn charge(&self, micros: u64) {
        let (used, budget) = {
            let _ = self.budget_state();
            let mut b = lock(&self.budget);
            b.used_micros = b.used_micros.saturating_add(micros);
            (b.used_micros, self.budget_micros.load(Ordering::Relaxed))
        };
        if budget == 0 {
            return;
        }
        let warn = u128::from(budget) * u128::from(self.warn_ratio_ppm.load(Ordering::Relaxed))
            / 1_000_000;
        let (fire80, fire100) = {
            let mut b = lock(&self.budget);
            let fire80 = !b.warned && u128::from(used) >= warn;
            let fire100 = !b.exhausted && used >= budget;
            b.warned |= fire80;
            b.exhausted |= fire100;
            (fire80, fire100)
        };
        if fire80 {
            let _ = self
                .events
                .send(RelayEvent::Budget80 { used_micros: used })
                .await;
        }
        if fire100 {
            let _ = self
                .events
                .send(RelayEvent::Budget100 { source: "local" })
                .await;
        }
    }

    async fn gateway_exhausted(&self) {
        let fire = {
            let _ = self.budget_state();
            let mut b = lock(&self.budget);
            let fire = !b.exhausted;
            b.exhausted = true;
            fire
        };
        if fire {
            let _ = self
                .events
                .send(RelayEvent::Budget100 { source: "gateway" })
                .await;
        }
    }

    /// The relay's routes.
    pub fn router(self: &Arc<Self>) -> axum::Router {
        axum::Router::new()
            .route(
                "/{provider}/r/{run}/{*rest}",
                axum::routing::any(relay_handler),
            )
            .with_state(self.clone())
    }
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, axum::Json(json!({ "error": code }))).into_response()
}

/// The usage a response reports (Anthropic `message_start` / `message_delta`, the `OpenAI` chat API's final
/// chunk, the Responses API's `response.completed`, or a non-streamed body's `usage`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Usage {
    /// The model the provider named.
    pub model: Option<String>,
    /// Input tokens (not cached).
    pub input: u64,
    /// Output tokens.
    pub output: u64,
    /// Cache reads.
    pub cache_read: u64,
    /// Cache writes.
    pub cache_write: u64,
}

impl Usage {
    /// Folds one JSON event (or a whole non-streamed body) in.
    pub fn absorb(&mut self, v: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        if let Some(model) = v["model"]
            .as_str()
            .or_else(|| v["message"]["model"].as_str())
            .or_else(|| v["response"]["model"].as_str())
        {
            self.model = Some(model.to_owned());
        }
        match v["type"].as_str() {
            Some("message_start") => self.anthropic(&v["message"]["usage"]),
            Some("message_delta") => {
                if let Some(out) = v["usage"]["output_tokens"].as_u64() {
                    self.output = out;
                }
            }
            Some("response.completed") => self.responses(&v["response"]["usage"]),
            _ => {
                let u = &v["usage"];
                if u.is_object() {
                    if u.get("prompt_tokens").is_some() {
                        let cached = n(&u["prompt_tokens_details"]["cached_tokens"]);
                        self.input = n(&u["prompt_tokens"]).saturating_sub(cached);
                        self.cache_read = cached;
                        self.output = n(&u["completion_tokens"]);
                    } else if u.get("input_tokens_details").is_some() {
                        self.responses(u);
                    } else {
                        self.anthropic(u);
                    }
                }
            }
        }
    }

    fn anthropic(&mut self, u: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        self.input = n(&u["input_tokens"]);
        self.cache_read = n(&u["cache_read_input_tokens"]);
        self.cache_write = n(&u["cache_creation_input_tokens"]);
        self.output = self.output.max(n(&u["output_tokens"]));
    }

    fn responses(&mut self, u: &Value) {
        let n = |x: &Value| x.as_u64().unwrap_or(0);
        let cached = n(&u["input_tokens_details"]["cached_tokens"]);
        self.input = n(&u["input_tokens"]).saturating_sub(cached);
        self.cache_read = cached;
        self.output = n(&u["output_tokens"]);
    }

    /// Whether anything was read.
    #[must_use]
    pub const fn seen(&self) -> bool {
        self.input + self.output + self.cache_read + self.cache_write > 0
    }
}

/// The SSE comment the gateway closes a stream with: the call's cost, known only at its end (spec
/// 017 decision 25).
pub const COST_COMMENT: &str = ": x-ever-cost-micros=";

/// Reads SSE `data:` lines (and the gateway's cost comment) out of a byte stream as they pass.
#[derive(Debug, Default)]
struct SseTap {
    buf: Vec<u8>,
    usage: Usage,
    cost_micros: Option<u64>,
}

impl SseTap {
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
            {
                self.usage.absorb(&v);
            } else if let Some(micros) = line.strip_prefix(COST_COMMENT) {
                self.cost_micros = micros.trim().parse().ok();
            }
        }
    }
}

/// Whether a gateway `429` body is a budget or spend-cap stop (both park the task, IA §7.3).
fn budget_stop(body: &str) -> bool {
    body.contains("budget_exhausted") || body.contains("spend_cap_reached")
}

#[allow(
    clippy::too_many_lines,
    reason = "one request's whole path through the relay"
)]
async fn relay_handler(
    State(relay): State<Arc<Relay>>,
    Path((provider, run, rest)): Path<(String, String, String)>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !matches!(provider.as_str(), "anthropic" | "openai") {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    // `openclaw`: the one Gateway's provider URL names no run; it is the live OpenClaw run.
    let found = {
        let routes = relay.routes.read().unwrap_or_else(PoisonError::into_inner);
        if run == OPENCLAW_ALIAS {
            let mut live = routes
                .iter()
                .filter(|(_, r)| r.runtime == RuntimeKind::Openclaw);
            match (live.next(), live.next()) {
                (Some((id, r)), None) => Some((id.clone(), r.clone())),
                _ => None,
            }
        } else {
            routes.get(&run).map(|r| (run.clone(), r.clone()))
        }
    };
    let Some((run, route)) = found else {
        return error(StatusCode::FORBIDDEN, "run_unknown");
    };
    let Some(token) = relay
        .token
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no_inference_token");
    };
    let mut payload: Option<Value> = if body.is_empty() {
        None
    } else {
        serde_json::from_slice(&body).ok()
    };
    let mut asked_model = None;
    if let Some(p) = payload.as_mut() {
        if let Some(model) = p["model"].as_str().map(str::to_owned) {
            let narrowings = [
                relay
                    .config_models
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
                relay
                    .bao_models
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            ];
            let allowed = |m: &str| {
                route.allowed.iter().any(|a| model_matches(a, m))
                    && narrowings
                        .iter()
                        .flatten()
                        .all(|set| set.iter().any(|a| model_matches(a, m)))
            };
            if !allowed(&model) {
                let _ = relay
                    .events
                    .send(RelayEvent::ModelRefused {
                        run_id: run.clone(),
                        model: model.clone(),
                    })
                    .await;
                return error(StatusCode::FORBIDDEN, "model_not_allowed");
            }
            let mut model = model;
            if relay.downgrade.load(Ordering::Relaxed)
                && matches!(route.class.as_str(), "code" | "plan" | "review")
            {
                let prefix = model.split_once('/').map(|(p, _)| p.to_owned());
                if let Some(cheap) = route
                    .cheap
                    .iter()
                    .find(|c| c.starts_with(&format!("{provider}/")))
                {
                    model = if prefix.is_some() {
                        cheap.clone()
                    } else {
                        cheap
                            .split_once('/')
                            .map_or(cheap.clone(), |(_, m)| m.to_owned())
                    };
                    p["model"] = Value::String(model.clone());
                }
            }
            asked_model = Some(model);
        }
        // OpenAI chat streams report usage only when asked (IA §4.4 item 4).
        if rest.ends_with("chat/completions") && p["stream"].as_bool() == Some(true) {
            p["stream_options"]["include_usage"] = Value::Bool(true);
        }
    }
    // The query travels too (Claude Code calls `/v1/messages?beta=true`).
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let url = format!("{}/{}{query}", relay.llm_url, rest.trim_start_matches('/'));
    let runtime = serde_json::to_value(route.runtime)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let mut request = relay
        .client
        .get()
        .request(method, &url)
        .bearer_auth(&token)
        .header("X-Ever-Instance", &relay.instance_id)
        .header("X-Ever-Task-Id", &route.task_id)
        .header("X-Ever-Task-Class", &route.class)
        .header("X-Ever-Run", &run)
        .header("X-Ever-Runtime", runtime);
    for name in [
        "anthropic-version",
        "anthropic-beta",
        "openai-beta",
        "content-type",
        "accept",
    ] {
        if let Some(v) = headers.get(name) {
            request = request.header(name, v);
        }
    }
    request = match &payload {
        Some(p) => request.body(serde_json::to_vec(p).unwrap_or_default()),
        None => request.body(body.to_vec()),
    };
    let upstream = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e.without_url(), "relay: the inference gateway is unreachable");
            return error(StatusCode::BAD_GATEWAY, "gateway_unreachable");
        }
    };
    let status = upstream.status();
    let cost: u64 = upstream
        .headers()
        .get("x-ever-cost-micros")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    let content_type = upstream.headers().get("content-type").cloned();
    // The gateway's budget state, substitution and back-off travel to the runtime (IG §3.1).
    let passed: Vec<(&'static str, HeaderValue)> =
        ["x-ever-budget", "x-ever-routed-from", "retry-after"]
            .into_iter()
            .filter_map(|name| upstream.headers().get(name).map(|v| (name, v.clone())))
            .collect();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let text = upstream.bytes().await.unwrap_or_default();
        if budget_stop(&String::from_utf8_lossy(&text)) {
            relay.gateway_exhausted().await;
        }
        let mut refusal = Response::new(Body::from(text));
        *refusal.status_mut() = status;
        if let Some(ct) = content_type {
            refusal.headers_mut().insert("content-type", ct);
        }
        for (name, value) in passed {
            refusal.headers_mut().insert(name, value);
        }
        return refusal;
    }
    let streaming = content_type
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let finish = {
        let relay = relay.clone();
        let task_id = route.task_id.clone();
        let run = run.clone();
        move |usage: Usage, streamed: Option<u64>| async move {
            // A stream's cost arrives in the gateway's closing comment (spec 017 decision 25).
            let cost = streamed.unwrap_or(cost);
            relay.charge(cost).await;
            if usage.seen() || cost > 0 {
                let sample = UsageSample {
                    at: OffsetDateTime::now_utc(),
                    task_id: Some(task_id),
                    run_id: Some(run),
                    model: usage.model.or(asked_model).unwrap_or_default(),
                    input: usage.input,
                    output: usage.output,
                    cache_read: usage.cache_read,
                    cache_write: usage.cache_write,
                    cost_usd_micros: cost,
                };
                let _ = relay.events.send(RelayEvent::Usage(sample)).await;
            }
        }
    };
    let mut response = if streaming {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let mut stream = upstream.bytes_stream();
        tokio::spawn(async move {
            let mut tap = SseTap::default();
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        tap.feed(&bytes);
                        if tx.send(Ok(bytes)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx
                            .send(Err(std::io::Error::other(e.without_url().to_string())))
                            .await;
                        break;
                    }
                }
            }
            finish(tap.usage, tap.cost_micros).await;
        });
        Response::new(Body::from_stream(tokio_stream_from(rx)))
    } else {
        let bytes = upstream.bytes().await.unwrap_or_default();
        let mut usage = Usage::default();
        if status.is_success()
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        {
            usage.absorb(&v);
        }
        finish(usage, None).await;
        Response::new(Body::from(bytes))
    };
    *response.status_mut() = status;
    if let Some(ct) = content_type {
        response.headers_mut().insert("content-type", ct);
    }
    for (name, value) in passed {
        response.headers_mut().insert(name, value);
    }
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response
}

fn tokio_stream_from(
    mut rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

/// Serves the relay on `listen` until the process ends.
///
/// # Errors
/// The address cannot be bound.
pub async fn serve(relay: Arc<Relay>, listen: &str) -> anyhow::Result<std::net::SocketAddr> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let router = relay.router();
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            tracing::error!(%error, "relay: the server stopped");
        }
    });
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::{SseTap, Usage, budget_stop, model_matches};

    /// Spec 017 decision 25: a stream's cost is the gateway's closing comment; the runtime ignores it.
    #[test]
    fn the_streamed_cost_comment_is_read_and_budget_stops_are_recognised() {
        let mut tap = SseTap::default();
        tap.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n: x-ever-cost-micros=6795\n\n");
        assert_eq!(tap.cost_micros, Some(6795));
        assert_eq!(tap.usage.output, 42);
        assert!(budget_stop("{\"error\":\"budget_exhausted\"}"));
        assert!(budget_stop(
            "{\"error\":\"spend_cap_reached\",\"scope\":\"tenant\"}"
        ));
        assert!(!budget_stop("{\"error\":\"rate_limit_error\"}"));
    }

    #[test]
    fn usage_is_read_from_every_stream_shape() {
        let mut tap = SseTap::default();
        tap.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":3000,\"cache_creation_input_tokens\":50,\"output_tokens\":1}}}\n\n");
        tap.feed(b"data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n");
        assert_eq!(
            tap.usage,
            Usage {
                model: Some("claude-sonnet-5-5".into()),
                input: 120,
                output: 42,
                cache_read: 3000,
                cache_write: 50
            }
        );
        let mut chat = SseTap::default();
        chat.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"model\":\"gpt-5\"}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\ndata: [DONE]\n\n");
        assert_eq!(
            (chat.usage.input, chat.usage.cache_read, chat.usage.output),
            (60, 40, 7)
        );
        let mut responses = Usage::default();
        responses.absorb(&serde_json::json!({"type":"response.completed","response":{"model":"gpt-5-codex","usage":{"input_tokens":500,"output_tokens":20,"input_tokens_details":{"cached_tokens":100}}}}));
        assert_eq!(
            (responses.input, responses.cache_read, responses.output),
            (400, 100, 20)
        );
        assert!(model_matches(
            "anthropic/claude-haiku-5-5",
            "claude-haiku-5-5"
        ));
        assert!(model_matches(
            "anthropic/claude-haiku-5-5",
            "anthropic/claude-haiku-5-5"
        ));
        assert!(!model_matches(
            "anthropic/claude-haiku-5-5",
            "claude-opus-5-5"
        ));
    }
}
