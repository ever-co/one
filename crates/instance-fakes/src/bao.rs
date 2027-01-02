//! The fake bao-edge (IA §4.3): certificate login for `instance-<id>` (the client certificate must
//! name the same instance), KV v2 reads under `kv-instances/data/<id>/<item>`, `renew-self` and
//! `revoke-self`. A revoked, expired or unknown token, or a path for another instance, is `403`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use ring::rand::SecureRandom as _;
use time::OffsetDateTime;

use crate::ca::{ClientAuth, DevCa};
use crate::tls::{PeerInstance, ServerGuard, bind_loopback, serve_tls};

/// The token header.
pub const TOKEN_HEADER: &str = "x-vault-token";

/// What the fake bao-edge holds.
#[derive(Debug, Clone)]
pub struct BaoOptions {
    /// A login's lease.
    pub token_ttl: Duration,
    /// The KV items of every instance (`llm`, `relay`, `volume`, `archive`). The default `archive`
    /// recipient is a placeholder that does not parse; a test that exports sets a real one.
    pub items: BTreeMap<String, serde_json::Value>,
}

fn random_b64url(bytes: usize) -> String {
    let mut buf = vec![0_u8; bytes];
    let _ = ring::rand::SystemRandom::new().fill(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

impl Default for BaoOptions {
    fn default() -> Self {
        let now = OffsetDateTime::now_utc();
        let mut items = BTreeMap::new();
        items.insert(
            "llm".to_owned(),
            serde_json::json!({
                "token": format!("etlp_{}", random_b64url(32)),
                "issued_at": rfc3339(now),
                "expires_at": rfc3339(now + time::Duration::hours(24)),
            }),
        );
        items.insert("relay".to_owned(), serde_json::json!({}));
        items.insert(
            "volume".to_owned(),
            serde_json::json!({ "key": "fake-volume-key-never-read-by-the-supervisor" }),
        );
        items.insert(
            "archive".to_owned(),
            serde_json::json!({ "recipient": "age1fakerecipientneverreadbythesupervisor" }),
        );
        Self {
            token_ttl: Duration::from_secs(3600),
            items,
        }
    }
}

#[derive(Debug, Clone)]
struct Token {
    instance_id: String,
    expires_at: OffsetDateTime,
    revoked: bool,
}

#[derive(Debug, Default)]
struct Store {
    ttl: Duration,
    items: BTreeMap<String, serde_json::Value>,
    tokens: HashMap<String, Token>,
    logins: u64,
    renewals: u64,
    revocations: u64,
    reads: Vec<String>,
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

/// The fake bao-edge. Cheap to clone; the server stops when the last clone drops.
#[derive(Debug, Clone)]
pub struct FakeBao {
    inner: Arc<Inner>,
    url: String,
    _guard: Arc<ServerGuard>,
}

fn denied() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "errors": ["permission denied"] })),
    )
        .into_response()
}

fn ttl_secs(ttl: Duration) -> u64 {
    ttl.as_secs().max(1)
}

impl FakeBao {
    /// Starts bao-edge on `127.0.0.1:<ephemeral>` (client certificates from `ca` required).
    ///
    /// # Errors
    /// Binding or TLS.
    pub async fn start(ca: Arc<DevCa>, opts: BaoOptions) -> anyhow::Result<Self> {
        let inner = Arc::new(Inner {
            state: Mutex::new(Store {
                ttl: opts.token_ttl,
                items: opts.items,
                ..Store::default()
            }),
        });
        let router = Router::new()
            .route("/v1/auth/cert/login", post(login))
            .route("/v1/kv-instances/data/{id}/{item}", get(read))
            .route("/v1/auth/token/renew-self", post(renew))
            .route("/v1/auth/token/revoke-self", post(revoke))
            .with_state(inner.clone());
        let (listener, addr) = bind_loopback().await?;
        let guard = serve_tls(listener, ca.server_config(ClientAuth::Required)?, router);
        Ok(Self {
            inner,
            url: format!("https://127.0.0.1:{}", addr.port()),
            _guard: Arc::new(guard),
        })
    }

    /// `https://127.0.0.1:<port>` (the `bao_url` of enrollment).
    #[must_use]
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// The `llm` item's token (what the gateway accepts).
    #[must_use]
    pub fn llm_token(&self) -> String {
        self.inner
            .state()
            .items
            .get("llm")
            .and_then(|v| v.get("token"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Replaces an item's value.
    pub fn set_item(&self, item: &str, value: serde_json::Value) {
        self.inner.state().items.insert(item.to_owned(), value);
    }

    /// Revokes every token issued (the next read is `403`, the runtime logs in again).
    pub fn revoke_all(&self) {
        for token in self.inner.state().tokens.values_mut() {
            token.revoked = true;
        }
    }

    /// Logins.
    #[must_use]
    pub fn logins(&self) -> u64 {
        self.inner.state().logins
    }

    /// `renew-self` calls that succeeded.
    #[must_use]
    pub fn renewals(&self) -> u64 {
        self.inner.state().renewals
    }

    /// `revoke-self` calls.
    #[must_use]
    pub fn revocations(&self) -> u64 {
        self.inner.state().revocations
    }

    /// Items read, in order.
    #[must_use]
    pub fn reads(&self) -> Vec<String> {
        self.inner.state().reads.clone()
    }
}

fn peer_of(request: &Request) -> Option<String> {
    request
        .extensions()
        .get::<PeerInstance>()
        .and_then(|p| p.0.clone())
}

fn token_of(request: &Request) -> Option<String> {
    request
        .headers()
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn auth_body(token: &str, instance_id: &str, ttl: Duration) -> serde_json::Value {
    serde_json::json!({
        "auth": {
            "client_token": token,
            "lease_duration": ttl_secs(ttl),
            "renewable": true,
            "policies": [format!("instance-{instance_id}")],
        }
    })
}

/// The live token of `request`, for the instance the connection presents.
fn valid(store: &Store, request: &Request) -> Option<(String, String)> {
    let peer = peer_of(request)?;
    let token = token_of(request)?;
    let entry = store.tokens.get(&token)?;
    (!entry.revoked && entry.expires_at > OffsetDateTime::now_utc() && entry.instance_id == peer)
        .then_some((token, peer))
}

async fn login(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    let Some(peer) = peer_of(&request) else {
        return denied();
    };
    let bytes = axum::body::to_bytes(request.into_body(), 64 << 10)
        .await
        .unwrap_or_default();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if body.get("name").and_then(serde_json::Value::as_str) != Some(&format!("instance-{peer}")) {
        return denied();
    }
    let mut st = inner.state();
    let token = format!("hvs.fake{}", ulid::Ulid::new());
    let ttl = st.ttl;
    st.tokens.insert(
        token.clone(),
        Token {
            instance_id: peer.clone(),
            expires_at: OffsetDateTime::now_utc()
                + time::Duration::seconds(i64::try_from(ttl_secs(ttl)).unwrap_or(3600)),
            revoked: false,
        },
    );
    st.logins += 1;
    Json(auth_body(&token, &peer, ttl)).into_response()
}

async fn read(
    State(inner): State<Arc<Inner>>,
    Path((id, item)): Path<(String, String)>,
    request: Request,
) -> Response {
    let mut st = inner.state();
    let Some((_, peer)) = valid(&st, &request) else {
        return denied();
    };
    if peer != id {
        return denied();
    }
    st.reads.push(item.clone());
    match st.items.get(&item) {
        Some(value) => Json(serde_json::json!({
            "data": { "data": value, "metadata": { "version": 1 } }
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "errors": [] })),
        )
            .into_response(),
    }
}

async fn renew(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    let mut st = inner.state();
    let Some((token, peer)) = valid(&st, &request) else {
        return denied();
    };
    let ttl = st.ttl;
    if let Some(entry) = st.tokens.get_mut(&token) {
        entry.expires_at = OffsetDateTime::now_utc()
            + time::Duration::seconds(i64::try_from(ttl_secs(ttl)).unwrap_or(3600));
    }
    st.renewals += 1;
    Json(auth_body(&token, &peer, ttl)).into_response()
}

async fn revoke(State(inner): State<Arc<Inner>>, request: Request) -> Response {
    let mut st = inner.state();
    st.revocations += 1;
    if let Some(token) = token_of(&request)
        && let Some(entry) = st.tokens.get_mut(&token)
    {
        entry.revoked = true;
    }
    StatusCode::NO_CONTENT.into_response()
}
