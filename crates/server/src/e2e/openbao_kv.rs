//! A stand-in OpenBao for the tests of values hosted there (spec 082 / H61): a KV engine of version
//! 2 that keeps a value's versions, or of version 1 behind a proxy that refuses `sys/`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};

/// The engine a stand-in's mount `secret` is.
#[derive(Clone, Copy, Debug)]
pub(super) enum Engine {
    /// KV version 2, keeping each value's newest `kept` versions (its `max_versions`; `0` keeps
    /// them all). Its mount says so (`sys/internal/ui/mounts/secret`), a write makes a version and
    /// answers it, a read answers a version (`?version=N`, else the latest) with its metadata, and
    /// a version never made, deleted or no longer kept answers 404.
    KvV2 { kept: usize },
    /// KV version 1 behind a proxy that refuses `sys/`: a write lands at its literal path and is
    /// answered `204`, with no version; a read answers the one value, with no metadata, whatever
    /// version is asked.
    KvV1,
}

/// A stand-in OpenBao on a loopback port. Only the token it was given is let in.
#[derive(Clone)]
pub(super) struct KvStandIn {
    token: String,
    engine: Engine,
    /// The path under the mount → its values, oldest first (`None`: deleted, or no longer kept).
    held: Arc<Mutex<BTreeMap<String, Vec<Option<String>>>>>,
}

impl KvStandIn {
    /// Starts one; it and its address.
    pub(super) async fn start(token: &str, engine: Engine) -> (Self, String) {
        let kv = Self {
            token: token.to_owned(),
            engine,
            held: Arc::default(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = axum::Router::new()
            .route("/v1/{*rest}", axum::routing::any(Self::answer))
            .with_state(kv.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (kv, addr)
    }

    /// The latest value written to the path that ends in `/<name>`.
    pub(super) fn latest(&self, name: &str) -> Option<String> {
        let end = format!("/{name}");
        self.held
            .lock()
            .unwrap()
            .iter()
            .find(|(path, _)| path.ends_with(&end))
            .and_then(|(_, values)| values.last().cloned().flatten())
    }

    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "an axum handler is an async fn"
    )]
    async fn answer(
        axum::extract::State(kv): axum::extract::State<Self>,
        method: Method,
        axum::extract::Path(rest): axum::extract::Path<String>,
        axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
        headers: HeaderMap,
        body: axum::body::Bytes,
    ) -> (StatusCode, axum::Json<Value>) {
        let missing = (StatusCode::NOT_FOUND, axum::Json(json!({ "errors": [] })));
        let denied = (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "errors": ["permission denied"] })),
        );
        if rest.starts_with("sys/internal/ui/mounts/") {
            return match kv.engine {
                Engine::KvV2 { .. } => (
                    StatusCode::OK,
                    axum::Json(json!({ "data": { "type": "kv", "options": { "version": "2" } } })),
                ),
                Engine::KvV1 => denied,
            };
        }
        if headers.get("X-Vault-Token").and_then(|v| v.to_str().ok()) != Some(kv.token.as_str()) {
            return denied;
        }
        let mut held = kv.held.lock().unwrap();
        if let Some(path) = rest.strip_prefix("secret/metadata/") {
            held.remove(path);
            return (StatusCode::NO_CONTENT, axum::Json(Value::Null));
        }
        let Some(path) = rest.strip_prefix("secret/data/") else {
            return missing;
        };
        match (method, kv.engine) {
            (Method::POST | Method::PUT, engine) => {
                let values = held.entry(path.to_owned()).or_default();
                let value = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|b| b["data"]["value"].as_str().map(str::to_owned));
                let Engine::KvV2 { kept } = engine else {
                    *values = vec![value];
                    return (StatusCode::NO_CONTENT, axum::Json(Value::Null));
                };
                values.push(value);
                let made = values.len();
                if kept > 0 {
                    for old in values.iter_mut().take(made.saturating_sub(kept)) {
                        *old = None;
                    }
                }
                (
                    StatusCode::OK,
                    axum::Json(json!({ "data": { "version": made } })),
                )
            }
            (Method::DELETE, _) => {
                if let Some(latest) = held.get_mut(path).and_then(|v| v.last_mut()) {
                    *latest = None;
                }
                (StatusCode::NO_CONTENT, axum::Json(Value::Null))
            }
            (_, Engine::KvV1) => match held.get(path).and_then(|v| v.last().cloned().flatten()) {
                Some(value) => (
                    StatusCode::OK,
                    axum::Json(json!({ "data": { "data": { "value": value } } })),
                ),
                None => missing,
            },
            (_, Engine::KvV2 { .. }) => {
                let values = held.get(path).map(Vec::as_slice).unwrap_or_default();
                let at = query
                    .get("version")
                    .map_or(values.len(), |v| v.parse().unwrap_or(0));
                match at.checked_sub(1).and_then(|i| values.get(i)) {
                    Some(Some(value)) => (
                        StatusCode::OK,
                        axum::Json(json!({ "data": { "data": { "value": value },
                                                     "metadata": { "version": at } } })),
                    ),
                    _ => missing,
                }
            }
        }
    }
}
