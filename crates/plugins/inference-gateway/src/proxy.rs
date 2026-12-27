//! The instance-facing data plane (IG §3.1; spec 017 decisions 1–25): authenticate (certificate
//! **and** token), check kill switches, resolve the model, check the budget and caps, forward to
//! the provider with fallbacks, tap the answer's usage, charge it, report the cost.
//!
//! The body must be a JSON object with a sane `model`; calls are limited per instance and per
//! tenant while in flight (in this process: the bound on budget overshoot until counters are
//! shared); a call that could not be charged blocks the instance's next calls until the charge is
//! written (fail closed); a stream the client leaves is drained for its usage; a provider's `401` /
//! `403` body never reaches the instance.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use ever_one_platform_api::InstanceIdentity;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::mpsc;

use crate::budget::{self, Gate, Level};
use crate::config::Wire;
use crate::resolve::{self, CLASSES, Catalog, Instance, Layers};
use crate::store::{self, Context};
use crate::usage::{self, COST_COMMENT, SseTap, Tokens};
use crate::{Service, tokens};

type Svc = Arc<Service>;

/// How long a stream the client left is still read for its usage.
const DRAIN: Duration = Duration::from_secs(300);
/// Calls waiting for their charge before the instance is refused outright.
const MAX_UNSETTLED: usize = 100;

/// The data plane's routes.
pub(crate) fn router(svc: Svc) -> Router {
    Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/responses", post(responses))
        .route("/v1/models", get(models))
        .route("/v1/budget", get(budget_view))
        .with_state(svc)
}

fn refuse(status: StatusCode, code: &str, detail: &str, extra: Value) -> Response {
    let mut body = json!({ "error": code, "detail": detail });
    if let (Some(b), Value::Object(e)) = (body.as_object_mut(), extra) {
        b.extend(e);
    }
    (status, axum::Json(body)).into_response()
}

fn unauthorized() -> Response {
    refuse(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "an instance certificate and a live gateway token of the same instance are required",
        json!({}),
    )
}

fn internal() -> Response {
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "the gateway failed",
        json!({}),
    )
}

fn invalid(detail: &str) -> Response {
    refuse(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        detail,
        json!({}),
    )
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// A printable, bounded copy of a client-supplied string for the usage row.
fn clip(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(128).collect()
}

/// The certificate's instance must hold the bearer token, and `X-Ever-Instance`, when sent, must
/// name it (decision 12).
async fn authenticate(
    svc: &Service,
    identity: Option<&InstanceIdentity>,
    headers: &HeaderMap,
) -> Result<Context, Response> {
    let Some(identity) = identity else {
        return Err(unauthorized());
    };
    let token = header_str(headers, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| t.starts_with(tokens::PREFIX))
        .ok_or_else(unauthorized)?;
    if header_str(headers, "x-ever-instance").is_some_and(|i| i != identity.instance_id) {
        return Err(unauthorized());
    }
    let mut conn = svc.pool.acquire().await.map_err(|e| {
        tracing::error!(error = %e, "inference-gateway: database");
        internal()
    })?;
    let owner = store::token_instance(&mut conn, &tokens::hash(token))
        .await
        .map_err(|_| internal())?;
    if owner.as_deref() != Some(identity.instance_id.as_str()) {
        return Err(unauthorized());
    }
    store::context(&mut conn, &identity.instance_id)
        .await
        .map_err(|_| internal())?
        .ok_or_else(unauthorized)
}

/// The installation's global stop (decision 23, staff through configuration), then the caller's
/// switches for this instance.
async fn killed(svc: &Service, ctx: &Context) -> Result<(), Response> {
    if let Some(reason) = &svc.settings.global_kill {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "killed",
            reason,
            json!({ "scope": "global" }),
        ));
    }
    let mut conn = svc.pool.acquire().await.map_err(|_| internal())?;
    match store::active_kill(&mut conn, &ctx.inst).await {
        Ok(Some((scope, reason))) => Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "killed",
            &reason,
            json!({ "scope": scope }),
        )),
        Ok(None) => Ok(()),
        Err(_) => Err(internal()),
    }
}

struct Resolved {
    effective: std::collections::BTreeMap<String, Vec<String>>,
    killed: BTreeSet<String>,
}

async fn resolve_for(svc: &Service, ctx: &Context) -> Result<Resolved, Response> {
    let mut conn = svc.pool.acquire().await.map_err(|_| internal())?;
    let killed = store::killed_providers(&mut conn, &ctx.inst.caller)
        .await
        .map_err(|_| internal())?;
    drop(conn);
    let effective = effective(svc, ctx, &killed);
    Ok(Resolved { effective, killed })
}

fn effective(
    svc: &Service,
    ctx: &Context,
    killed: &BTreeSet<String>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let catalog = Catalog {
        providers: &svc.settings.model_providers,
        prices: &svc.prices,
        platform: &svc.settings.platform,
        killed_providers: killed,
        now: OffsetDateTime::now_utc(),
    };
    let layers = Layers {
        tenant: ctx.tenant.as_ref(),
        client: ctx.client.as_ref(),
    };
    let inst = Instance {
        classes: &ctx.inst.models,
        runtime_providers_callable: &ctx.inst.runtime_providers_callable,
    };
    resolve::effective(&catalog, &layers, &inst)
}

/// A call in flight: counted per instance and per tenant while it lives.
pub(crate) struct Inflight {
    svc: Svc,
    instance: String,
    tenant: String,
}

impl Drop for Inflight {
    fn drop(&mut self) {
        let mut map = self
            .svc
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in [self.instance.clone(), self.tenant.clone()] {
            if let Some(n) = map.get_mut(&key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    map.remove(&key);
                }
            }
        }
    }
}

/// Admits a call under the per-instance and per-tenant limits (IG §4.4 defaults 4 and 200).
fn admit(svc: &Svc, ctx: &Context) -> Option<Inflight> {
    let instance = format!("i\n{}", ctx.inst.instance_id);
    let tenant = format!("t\n{}\n{}", ctx.inst.caller, ctx.inst.tenant_id);
    let tenant_max = ctx
        .tenant
        .as_ref()
        .and_then(|t| t.max_concurrent_requests)
        .map_or(200, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let mut map: std::sync::MutexGuard<'_, HashMap<String, usize>> =
        svc.inflight.lock().unwrap_or_else(PoisonError::into_inner);
    let (i, t) = (
        map.get(&instance).copied().unwrap_or(0),
        map.get(&tenant).copied().unwrap_or(0),
    );
    if i >= svc.settings.max_concurrent_per_instance || t >= tenant_max {
        return None;
    }
    *map.entry(instance.clone()).or_default() += 1;
    *map.entry(tenant.clone()).or_default() += 1;
    drop(map);
    Some(Inflight {
        svc: svc.clone(),
        instance,
        tenant,
    })
}

/// Writes the charges a database failure held back; the instance is refused while any remains.
async fn settle_pending(svc: &Service, ctx: &Context) -> Result<(), Response> {
    let pending: Vec<budget::Call> = svc
        .unsettled
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&ctx.inst.instance_id)
        .unwrap_or_default();
    if pending.is_empty() {
        return Ok(());
    }
    let mut left = Vec::new();
    for call in pending {
        if let Err(error) = charge(svc, ctx, &call).await {
            tracing::error!(%error, instance = %ctx.inst.instance_id, "inference-gateway: a held-back charge still fails");
            left.push(call);
        }
    }
    if left.is_empty() {
        return Ok(());
    }
    svc.unsettled
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(ctx.inst.instance_id.clone())
        .or_default()
        .extend(left);
    Err(refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "accounting_unavailable",
        "an earlier call of this instance is not charged yet; retry shortly",
        json!({}),
    ))
}

async fn messages(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    request: Request,
) -> Response {
    infer(svc, identity.map(|e| e.0), Wire::Anthropic, request).await
}

async fn chat(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    request: Request,
) -> Response {
    infer(svc, identity.map(|e| e.0), Wire::Openai, request).await
}

async fn responses(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    request: Request,
) -> Response {
    infer(svc, identity.map(|e| e.0), Wire::Openai, request).await
}

/// One upstream attempt's result.
enum Attempt {
    /// The provider answered (any status that is not retried).
    Answer(reqwest::Response, usize),
    /// Every hop failed to connect.
    Unreachable,
}

/// The JSON object body and its `model` (≤ 128 printable characters), or a `400`.
fn body_and_model(raw: &[u8]) -> Result<(serde_json::Map<String, Value>, String), Response> {
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(raw) else {
        return Err(invalid("the body is not a JSON object"));
    };
    let Some(model) = payload.get("model").and_then(Value::as_str) else {
        return Err(invalid("the body names no model"));
    };
    if model.is_empty() || model.len() > 128 || model.chars().any(char::is_control) {
        return Err(invalid("model is 1–128 printable characters"));
    }
    let model = model.to_owned();
    Ok((payload, model))
}

#[allow(
    clippy::too_many_lines,
    reason = "one request's whole path through the gateway"
)]
async fn infer(
    svc: Svc,
    identity: Option<InstanceIdentity>,
    wire: Wire,
    request: Request,
) -> Response {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    let headers = parts.headers;
    let ctx = match authenticate(&svc, identity.as_ref(), &headers).await {
        Ok(ctx) => ctx,
        Err(refusal) => return refusal,
    };
    if let Err(refusal) = killed(&svc, &ctx).await {
        return refusal;
    }
    if let Err(refusal) = settle_pending(&svc, &ctx).await {
        return refusal;
    }
    let Some(inflight) = admit(&svc, &ctx) else {
        let mut r = refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "concurrency_limit",
            "too many calls of this instance or tenant are in flight",
            json!({}),
        );
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
        return r;
    };
    let now = OffsetDateTime::now_utc();
    // The budget and caps (one connection, released before the upstream).
    let (gate, bucket) = {
        let Ok(mut conn) = svc.pool.acquire().await else {
            return internal();
        };
        let Ok(activity) = store::activity(&mut conn, &ctx.inst.instance_id).await else {
            return internal();
        };
        let bucket = budget::bucket(now, activity.as_ref());
        match budget::check(
            &mut conn,
            &ctx,
            &bucket,
            svc.settings.global_daily_cap_usd,
            now,
        )
        .await
        {
            Ok(gate) => (gate, bucket),
            Err(error) => {
                tracing::error!(%error, "inference-gateway: budget check");
                return internal();
            }
        }
    };
    let exhausted = |bucket: &str| {
        let retry = budget::to_next_hour(now);
        let mut r = refuse(
            StatusCode::TOO_MANY_REQUESTS,
            "budget_exhausted",
            "this working hour's inference budget is spent (IG §4.3)",
            json!({ "hour_bucket": bucket, "retry_after_s": retry }),
        );
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(retry));
        r.headers_mut()
            .insert("x-ever-budget", HeaderValue::from_static("exhausted"));
        r
    };
    let (level, cheap_only) = match gate {
        Gate::Go { level, cheap_only } => (level, cheap_only),
        Gate::Budget => return exhausted(&bucket),
        Gate::Cap(scope) => {
            let mut r = refuse(
                StatusCode::TOO_MANY_REQUESTS,
                "spend_cap_reached",
                "a spend cap above this instance is reached (IG §4.4)",
                json!({ "scope": scope }),
            );
            r.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(budget::to_next_hour(now)),
            );
            r.headers_mut()
                .insert("x-ever-budget", HeaderValue::from_static("exhausted"));
            return r;
        }
    };
    let Ok(raw) = axum::body::to_bytes(body, 32 << 20).await else {
        return refuse(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "the body is too large",
            json!({}),
        );
    };
    let (mut payload, asked) = match body_and_model(&raw) {
        Ok(p) => p,
        Err(refusal) => return refusal,
    };
    let class = header_str(&headers, "x-ever-task-class")
        .filter(|c| CLASSES.contains(c))
        .unwrap_or("code")
        .to_owned();
    let resolved = match resolve_for(&svc, &ctx).await {
        Ok(r) => r,
        Err(refusal) => return refusal,
    };
    let Some(route) = resolve::route(
        &asked,
        &class,
        &resolved.effective,
        &svc.settings.model_providers,
        wire,
        cheap_only,
    ) else {
        // Past the budget with no cheap model on this route: the budget answers, not the policy.
        if cheap_only {
            return exhausted(&bucket);
        }
        // Killed providers explain an empty route better than the policy does.
        if !resolved.killed.is_empty() {
            let unkilled = effective(&svc, &ctx, &BTreeSet::new());
            if resolve::route(
                &asked,
                &class,
                &unkilled,
                &svc.settings.model_providers,
                wire,
                cheap_only,
            )
            .is_some()
            {
                return refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "killed",
                    "the model provider is stopped by a kill switch",
                    json!({ "scope": "model_provider" }),
                );
            }
        }
        return refuse(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "no model of this task class is allowed on this route for this instance",
            json!({ "model": clip(&asked), "class": class }),
        );
    };
    let path = parts.uri.path().to_owned();
    let query = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    if wire == Wire::Openai
        && path.ends_with("chat/completions")
        && payload.get("stream").and_then(Value::as_bool) == Some(true)
    {
        let mut options = match payload.remove("stream_options") {
            Some(Value::Object(o)) => o,
            _ => serde_json::Map::new(),
        };
        options.insert("include_usage".into(), Value::Bool(true));
        payload.insert("stream_options".into(), Value::Object(options));
    }
    let attempt = forward(
        &svc,
        &route.chain,
        wire,
        &path,
        &query,
        &headers,
        &mut payload,
    )
    .await;
    let (upstream, hop) = match attempt {
        Attempt::Answer(r, hop) => (r, hop),
        Attempt::Unreachable => {
            return refuse(
                StatusCode::BAD_GATEWAY,
                "upstream_unavailable",
                "no model provider of this route answered",
                json!({}),
            );
        }
    };
    let model = route.chain[hop].clone();
    let provider = resolve::provider_of(&model).unwrap_or_default().to_owned();
    let routed_from = route
        .substituted_from
        .as_deref()
        .map(clip)
        .or_else(|| (hop > 0).then(|| route.chain[0].clone()));
    let price = svc.prices.at(&model, now).cloned();
    let request_bytes = raw.len();
    let mut call = budget::Call {
        task_id: header_str(&headers, "x-ever-task-id").map(clip),
        run_id: header_str(&headers, "x-ever-run").map(clip),
        class,
        model: model.clone(),
        provider: provider.clone(),
        requested_model: Some(clip(&asked)),
        tokens: Tokens::default(),
        cost: rust_decimal::Decimal::ZERO,
        price_version: price.as_ref().map(|p| p.version.clone()),
        price_source: price
            .as_ref()
            .map_or_else(|| "list".to_owned(), |p| p.source.clone()),
        status: upstream.status().as_u16(),
        latency_ms: 0,
        routed_from: routed_from.clone(),
        fallback_hop: u8::try_from(hop).unwrap_or(u8::MAX),
        bucket,
        now,
    };
    let status = upstream.status();
    // A provider's refusal of the gateway's own key is the gateway's business: its body may echo a
    // fragment of the key, so the instance gets a gateway error instead.
    if matches!(status.as_u16(), 401 | 403) {
        tracing::error!(
            provider,
            status = status.as_u16(),
            "inference-gateway: the model provider refused the gateway's key"
        );
        let _ = upstream.bytes().await;
        call.latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        settle(&svc, &ctx, call).await;
        drop(inflight);
        return refuse(
            StatusCode::BAD_GATEWAY,
            "upstream_refused",
            "the model provider refused the gateway (Ever One staff are alerted)",
            json!({ "status": status.as_u16() }),
        );
    }
    let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let mut passed = HeaderMap::new();
    for name in ["retry-after", "request-id", "x-request-id"] {
        if let Some(v) = upstream.headers().get(name) {
            passed.insert(name, v.clone());
        }
    }
    let streaming = content_type
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let mut response = if streaming {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let svc2 = svc.clone();
        let ctx2 = ctx.clone();
        tokio::spawn(async move {
            let _inflight = inflight;
            let mut tap = SseTap::default();
            let mut stream = upstream.bytes_stream();
            let mut ticker =
                tokio::time::interval(Duration::from_millis(svc2.settings.kill_check_ms));
            ticker.tick().await;
            let mut killed = None;
            // Set when the client left: the stream is still read (not forwarded) for its usage.
            let mut drain_until: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    chunk = stream.next() => match chunk {
                        Some(Ok(bytes)) => {
                            tap.feed(&bytes);
                            if drain_until.is_none() && tx.send(Ok(bytes)).await.is_err() {
                                drain_until = Some(tokio::time::Instant::now() + DRAIN);
                            }
                            if tap.finished && drain_until.is_some() {
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            if drain_until.is_none() {
                                let _ = tx.send(Err(std::io::Error::other(e.without_url().to_string()))).await;
                            }
                            break;
                        }
                        None => break,
                    },
                    _ = ticker.tick() => {
                        if drain_until.is_some_and(|d| tokio::time::Instant::now() >= d) {
                            break;
                        }
                        if let Some(scope) = kill_now(&svc2, &ctx2, &provider).await {
                            killed = Some(scope);
                            break;
                        }
                    }
                }
            }
            call.tokens = tap.charged(request_bytes);
            call.cost = price.as_ref().map_or(rust_decimal::Decimal::ZERO, |p| {
                usage::cost(p, &call.tokens)
            });
            call.latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let cost = call.cost;
            settle(&svc2, &ctx2, call).await;
            if drain_until.is_none() {
                let tail = match killed {
                    Some(scope) => kill_event(wire, &scope),
                    None => format!("{COST_COMMENT}{}\n\n", usage::micros(cost)),
                };
                let _ = tx.send(Ok(Bytes::from(tail))).await;
            }
        });
        Response::new(Body::from_stream(receiver_stream(rx)))
    } else {
        let bytes = match upstream.bytes().await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = %e.without_url(), "inference-gateway: the provider's answer broke off");
                Bytes::new()
            }
        };
        if status.is_success()
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        {
            call.tokens.absorb(&v);
        }
        call.cost = price.as_ref().map_or(rust_decimal::Decimal::ZERO, |p| {
            usage::cost(p, &call.tokens)
        });
        call.latency_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
        let cost = call.cost;
        settle(&svc, &ctx, call).await;
        drop(inflight);
        let mut r = Response::new(Body::from(bytes));
        r.headers_mut()
            .insert("x-ever-cost-micros", HeaderValue::from(usage::micros(cost)));
        r
    };
    *response.status_mut() = status;
    let h = response.headers_mut();
    h.extend(passed);
    if let Some(ct) = content_type {
        h.insert(header::CONTENT_TYPE, ct);
    }
    h.insert("x-ever-budget", HeaderValue::from_static(level.as_str()));
    if let Some(from) = routed_from.and_then(|f| HeaderValue::from_str(&f).ok()) {
        h.insert("x-ever-routed-from", from);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn charge(svc: &Service, ctx: &Context, call: &budget::Call) -> sqlx::Result<()> {
    let mut conn = svc.pool.acquire().await?;
    budget::charge(&mut conn, ctx, call, svc.settings.global_daily_cap_usd).await
}

/// Charges a finished call; a failure is held back and blocks the instance's next calls until it
/// is written (fail closed).
async fn settle(svc: &Service, ctx: &Context, call: budget::Call) {
    if let Err(error) = charge(svc, ctx, &call).await {
        tracing::error!(%error, instance = %ctx.inst.instance_id, "inference-gateway: charging a call failed; the instance waits for it");
        let mut map = svc.unsettled.lock().unwrap_or_else(PoisonError::into_inner);
        let held = map.entry(ctx.inst.instance_id.clone()).or_default();
        if held.len() < MAX_UNSETTLED {
            held.push(call);
        }
    }
}

/// Whether a kill switch now stops this instance or its provider (decision 23).
async fn kill_now(svc: &Service, ctx: &Context, provider: &str) -> Option<String> {
    if svc.settings.global_kill.is_some() {
        return Some("global".to_owned());
    }
    let mut conn = svc.pool.acquire().await.ok()?;
    if let Ok(Some((scope, _))) = store::active_kill(&mut conn, &ctx.inst).await {
        return Some(scope);
    }
    match store::killed_providers(&mut conn, &ctx.inst.caller).await {
        Ok(killed) if killed.contains(provider) => Some("model_provider".to_owned()),
        _ => None,
    }
}

/// The wire-shaped error event that ends a killed stream.
fn kill_event(wire: Wire, scope: &str) -> String {
    let message = format!("killed: a kill switch ({scope}) stopped this call");
    match wire {
        Wire::Anthropic => format!(
            "event: error\ndata: {}\n\n",
            json!({ "type": "error", "error": { "type": "overloaded_error", "message": message } })
        ),
        Wire::Openai => format!(
            "data: {}\n\n",
            json!({ "error": { "type": "killed", "code": "killed", "message": message } })
        ),
    }
}

fn receiver_stream(
    mut rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

/// Sends the request to the chain's models in turn (decision 9): the next hop on a connection
/// error, a `429` or a `5xx`; the last hop's answer is returned whatever it is.
async fn forward(
    svc: &Service,
    chain: &[String],
    wire: Wire,
    path: &str,
    query: &str,
    headers: &HeaderMap,
    payload: &mut serde_json::Map<String, Value>,
) -> Attempt {
    let mut last: Option<(reqwest::Response, usize)> = None;
    for (hop, model) in chain.iter().enumerate() {
        let Some(provider_id) = resolve::provider_of(model) else {
            continue;
        };
        let Some(provider) = svc.settings.model_providers.get(provider_id) else {
            continue;
        };
        let Some(key) = svc.provider_key(provider_id) else {
            tracing::warn!(
                provider = provider_id,
                "inference-gateway: no key for the model provider"
            );
            continue;
        };
        let upstream_model = if provider.strip_prefix {
            model.split_once('/').map_or(model.as_str(), |(_, m)| m)
        } else {
            model.as_str()
        };
        payload.insert("model".into(), Value::String(upstream_model.to_owned()));
        let url = format!("{}{path}{query}", provider.base_url.trim_end_matches('/'));
        let mut request = svc
            .http
            .post(&url)
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(&*payload).unwrap_or_default());
        for name in ["accept", "anthropic-beta", "openai-beta"] {
            if let Some(v) = headers.get(name) {
                request = request.header(name, v);
            }
        }
        request = match wire {
            Wire::Anthropic => request.header("x-api-key", key).header(
                "anthropic-version",
                header_str(headers, "anthropic-version").unwrap_or("2023-06-01"),
            ),
            Wire::Openai => request.bearer_auth(key),
        };
        match request.send().await {
            Ok(r) => {
                let s = r.status().as_u16();
                let retry = s == 429 || s >= 500;
                if retry && hop + 1 < chain.len() {
                    tracing::info!(model, status = s, "inference-gateway: falling back");
                    last = Some((r, hop));
                    continue;
                }
                return Attempt::Answer(r, hop);
            }
            Err(e) => {
                tracing::warn!(model, error = %e.without_url(), "inference-gateway: the model provider is unreachable");
            }
        }
    }
    match last {
        Some((r, hop)) => Attempt::Answer(r, hop),
        None => Attempt::Unreachable,
    }
}

/// `POST /v1/messages/count_tokens`: forwarded to the class's Anthropic provider, never charged
/// (kill switches still apply).
async fn count_tokens(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let ctx = match authenticate(&svc, identity.as_ref().map(|e| &e.0), &parts.headers).await {
        Ok(ctx) => ctx,
        Err(refusal) => return refusal,
    };
    if let Err(refusal) = killed(&svc, &ctx).await {
        return refusal;
    }
    let Ok(raw) = axum::body::to_bytes(body, 32 << 20).await else {
        return refuse(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "the body is too large",
            json!({}),
        );
    };
    let (mut payload, asked) = match body_and_model(&raw) {
        Ok(p) => p,
        Err(refusal) => return refusal,
    };
    let resolved = match resolve_for(&svc, &ctx).await {
        Ok(r) => r,
        Err(refusal) => return refusal,
    };
    let class = header_str(&parts.headers, "x-ever-task-class")
        .filter(|c| CLASSES.contains(c))
        .unwrap_or("code");
    let Some(route) = resolve::route(
        &asked,
        class,
        &resolved.effective,
        &svc.settings.model_providers,
        Wire::Anthropic,
        false,
    ) else {
        return refuse(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "no Anthropic model for this class",
            json!({}),
        );
    };
    match forward(
        &svc,
        &route.chain[..1],
        Wire::Anthropic,
        parts.uri.path(),
        "",
        &parts.headers,
        &mut payload,
    )
    .await
    {
        Attempt::Answer(r, _) if matches!(r.status().as_u16(), 401 | 403) => refuse(
            StatusCode::BAD_GATEWAY,
            "upstream_refused",
            "the model provider refused the gateway",
            json!({}),
        ),
        Attempt::Answer(r, _) => {
            let status = r.status();
            let bytes = r.bytes().await.unwrap_or_default();
            let mut out = Response::new(Body::from(bytes));
            *out.status_mut() = status;
            out.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            out
        }
        Attempt::Unreachable => refuse(
            StatusCode::BAD_GATEWAY,
            "upstream_unavailable",
            "no model provider of this route answered",
            json!({}),
        ),
    }
}

/// `GET /v1/models`: the models this instance may use (IG §3.1).
async fn models(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    headers: HeaderMap,
) -> Response {
    let ctx = match authenticate(&svc, identity.as_ref().map(|e| &e.0), &headers).await {
        Ok(ctx) => ctx,
        Err(refusal) => return refusal,
    };
    let resolved = match resolve_for(&svc, &ctx).await {
        Ok(r) => r,
        Err(refusal) => return refusal,
    };
    let data: Vec<Value> = resolve::all_models(&resolved.effective)
        .into_iter()
        .map(|id| json!({ "id": id, "object": "model", "type": "model" }))
        .collect();
    axum::Json(json!({ "object": "list", "data": data })).into_response()
}

/// `GET /v1/budget`: this working hour's spend, limit and state (IG §3.1; decision 20).
async fn budget_view(
    State(svc): State<Svc>,
    identity: Option<Extension<InstanceIdentity>>,
    headers: HeaderMap,
) -> Response {
    let ctx = match authenticate(&svc, identity.as_ref().map(|e| &e.0), &headers).await {
        Ok(ctx) => ctx,
        Err(refusal) => return refusal,
    };
    let now = OffsetDateTime::now_utc();
    let Ok(mut conn) = svc.pool.acquire().await else {
        return internal();
    };
    let Ok(activity) = store::activity(&mut conn, &ctx.inst.instance_id).await else {
        return internal();
    };
    let bucket = budget::bucket(now, activity.as_ref());
    let Ok((used, override_limit, _)) =
        store::budget_row(&mut conn, &ctx.inst.instance_id, &bucket).await
    else {
        return internal();
    };
    let limit = budget::limit_of(&ctx, override_limit);
    let state = match budget::assess(
        used,
        limit,
        ctx.inst.budget.warn_ratio,
        &ctx.inst.budget.on_exhausted,
    ) {
        budget::Allowance::Open(level) => level,
        budget::Allowance::CheapOnly | budget::Allowance::Stop => Level::Exhausted,
    };
    axum::Json(json!({
        "hour_bucket": bucket,
        "limit_usd": limit.to_string(),
        "used_usd": used.round_dp(6).to_string(),
        "remaining_usd": (limit - used).max(rust_decimal::Decimal::ZERO).round_dp(6).to_string(),
        "warn_ratio": ctx.inst.budget.warn_ratio.to_string(),
        "on_exhausted": ctx.inst.budget.on_exhausted,
        "state": state.as_str(),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::{body_and_model, clip};

    /// A model name with a NUL, an oversized one, a non-object body are refused
    /// before anything is called or charged.
    #[test]
    fn the_body_must_be_an_object_with_a_sane_model() {
        assert!(body_and_model(br#"{"model":"claude-sonnet-5-5","messages":[]}"#).is_ok());
        for bad in [
            &br#"{"model":"x\u0000"}"#[..],
            b"[1,2]",
            br#""a string""#,
            br#"{"messages":[]}"#,
            br#"{"model":""}"#,
        ] {
            assert!(
                body_and_model(bad).is_err(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let long = format!(r#"{{"model":"{}"}}"#, "m".repeat(200));
        assert!(body_and_model(long.as_bytes()).is_err());
        assert_eq!(clip("a\u{0}b"), "ab");
        assert_eq!(clip(&"x".repeat(300)).len(), 128);
    }
}
