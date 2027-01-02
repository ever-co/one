//! The fake controller: the Runtime API a controller (Ever Ops first) serves to agent machines
//! (`instance-proto`, IA §0A.1) — enrollment signed with an Ed25519 key and identities from the dev
//! Instance CA, the link, meter events, uploads, GitHub tokens, certificate renewal and the secrets
//! lease, plus a release-bundle store. Everything it receives is kept for the tests to inspect.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Extension, Json};
use base64::Engine as _;
use ever_one_instance_proto::enroll::{
    EnrollRequest, EnrollResponse, EnrollmentRefused, GateSettings, RefusalReason, ReleasePin,
    TailnetEndpoints, VolumeEncryption,
};
use ever_one_instance_proto::link::{
    Body, CommandResult, ConfigUpdate, FRAME_VERSION, Frame, Hello, MAX_FRAME_BYTES, Pong,
    RuntimeFlags, SUBPROTOCOL, Uack, Welcome,
};
use ever_one_instance_proto::routes::{
    CertRenewRequest, CertRenewResponse, GithubToken, GithubTokenRequest, ItemNotAllowed, MeterAck,
    MeterBatch, MeterEvent, MeterRejection, SecretsLease, SecretsLeaseRequest, UploadGrant,
    UploadRequest,
};
use ever_one_instance_proto::{SIGNATURE_HEADER, canonical_json, paths};
use futures_util::StreamExt as _;
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use time::OffsetDateTime;
use tokio::sync::mpsc;

use crate::bundle::{pack_bundle, sha256_hex};
use crate::ca::DevCa;
use crate::tls::{PeerInstance, ServerGuard, bind_loopback, serve_tls};

/// What the fake controller answers with.
#[derive(Debug, Clone)]
pub struct ControllerOptions {
    /// `welcome.instance_proto_version` (default: the contract's; `1.0.0` plays an old controller).
    pub proto_version: String,
    /// The release enrollment pins (default: a placeholder with an empty `bundle_url`).
    pub release: Option<ReleasePin>,
    /// `production`, `trial` or `eval`.
    pub mode: String,
    /// Operated (`true`) or automated (`false`).
    pub managed: bool,
    /// `buyer_approves`, `provider_decides`, `no_gate`.
    pub gate_mode: String,
    /// `[gate]`.
    pub gate: GateSettings,
    /// 1.1.0 runtime flags.
    pub runtime_flags: RuntimeFlags,
    /// Informational.
    pub retention_days: u16,
    /// The lifetime of the certificates it issues.
    pub cert_ttl: Duration,
    /// How much of that lifetime is over when it issues one.
    pub cert_age: Duration,
    /// The lease items (`mcp/<server>` → values) it hands out.
    pub lease_items: BTreeMap<String, BTreeMap<String, String>>,
    /// A lease's lifetime.
    pub lease_ttl: Duration,
}

impl Default for ControllerOptions {
    fn default() -> Self {
        Self {
            proto_version: ever_one_instance_proto::PROTO_VERSION.to_owned(),
            release: None,
            mode: "production".to_owned(),
            managed: true,
            gate_mode: "buyer_approves".to_owned(),
            gate: GateSettings::default(),
            runtime_flags: RuntimeFlags::default(),
            retention_days: 30,
            cert_ttl: Duration::from_hours(7 * 24),
            cert_age: Duration::ZERO,
            lease_items: BTreeMap::new(),
            lease_ttl: Duration::from_secs(3600),
        }
    }
}

/// What an enrollment token is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSpec {
    /// The instance.
    pub instance_id: String,
    /// When set, the request's `machine_id` must match (`binding_mismatch`).
    pub machine_id: Option<String>,
    /// When set, the request's `image_version` must match (`image_mismatch`).
    pub image_version: Option<String>,
}

/// How the enrollment response is signed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SignatureMode {
    /// A valid `Ever-Signature`.
    #[default]
    Good,
    /// A signature over other bytes.
    Bad,
    /// No header.
    Missing,
}

type MeterFilter = Arc<dyn Fn(&MeterEvent) -> bool + Send + Sync>;

/// Frames waiting for one link connection's socket.
const LINK_BUFFER: usize = 4096;

enum Outgoing {
    Text(String),
    Close,
}

struct Live {
    conn: u64,
    tx: mpsc::Sender<Outgoing>,
}

#[derive(Default)]
struct Store {
    opts: ControllerOptions,
    signature_mode: SignatureMode,
    tokens: HashMap<String, TokenSpec>,
    revoked: HashSet<String>,
    enroll_requests: Vec<EnrollRequest>,
    hellos: Vec<Hello>,
    up_frames: Vec<Frame>,
    durable_seq: HashMap<String, u64>,
    duplicates: u64,
    down_queue: Vec<Frame>,
    acked_down: Vec<String>,
    connections: u64,
    live: Option<Live>,
    link_refused: bool,
    meter: Vec<MeterEvent>,
    meter_ids: HashSet<String>,
    meter_keys: HashSet<(String, u64)>,
    meter_max: HashMap<String, u64>,
    reject_ids: HashSet<String>,
    reject_filter: Option<MeterFilter>,
    meter_429: u32,
    meter_posts: u64,
    uploads: BTreeMap<String, (UploadRequest, Option<Vec<u8>>)>,
    upload_order: Vec<String>,
    github: Vec<GithubTokenRequest>,
    renewals: u64,
    rotate_nonces: HashSet<String>,
    leases: Vec<String>,
    bundles: HashMap<String, Vec<u8>>,
}

struct Inner {
    ca: Arc<DevCa>,
    url: String,
    llm_url: String,
    bao_url: String,
    enroll_key: Ed25519KeyPair,
    release_key: Ed25519KeyPair,
    rng: SystemRandom,
    state: Mutex<Store>,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, Store> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn random_b64url(&self, bytes: usize) -> String {
        let mut buf = vec![0_u8; bytes];
        let _ = self.rng.fill(&mut buf);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
    }

    fn sign_value(&self, value: &serde_json::Value) -> String {
        base64::engine::general_purpose::STANDARD.encode(
            self.enroll_key
                .sign(canonical_json(value).as_bytes())
                .as_ref(),
        )
    }
}

/// The fake controller. Cheap to clone; the server stops when the last clone drops.
#[derive(Clone)]
pub struct FakeController {
    inner: Arc<Inner>,
    _guard: Arc<ServerGuard>,
}

impl std::fmt::Debug for FakeController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeController")
            .field("url", &self.inner.url)
            .finish_non_exhaustive()
    }
}

fn ed25519(rng: &SystemRandom) -> anyhow::Result<Ed25519KeyPair> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(rng).map_err(|_| anyhow::anyhow!("Ed25519 key"))?;
    Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| anyhow::anyhow!("Ed25519 key"))
}

fn public_key_text(key: &Ed25519KeyPair) -> String {
    format!(
        "{}\n",
        base64::engine::general_purpose::STANDARD.encode(key.public_key().as_ref())
    )
}

fn down_frame(body: Body) -> Frame {
    Frame {
        v: FRAME_VERSION,
        id: ulid::Ulid::new().to_string(),
        seq: None,
        ts: OffsetDateTime::now_utc(),
        body,
    }
}

fn to_text(frame: &Frame) -> String {
    serde_json::to_string(frame).unwrap_or_default()
}

impl FakeController {
    /// Starts the controller on `127.0.0.1:<ephemeral>`, pointing enrolled instances at `llm_url`
    /// and `bao_url`.
    ///
    /// # Errors
    /// Binding, TLS or key generation.
    pub async fn start(
        ca: Arc<DevCa>,
        opts: ControllerOptions,
        llm_url: &str,
        bao_url: &str,
    ) -> anyhow::Result<Self> {
        let rng = SystemRandom::new();
        let enroll_key = ed25519(&rng)?;
        let release_key = ed25519(&rng)?;
        let (listener, addr) = bind_loopback().await?;
        let url = format!("https://127.0.0.1:{}", addr.port());
        let inner = Arc::new(Inner {
            ca: ca.clone(),
            url,
            llm_url: llm_url.to_owned(),
            bao_url: bao_url.to_owned(),
            enroll_key,
            release_key,
            rng,
            state: Mutex::new(Store {
                opts,
                ..Store::default()
            }),
        });
        let authenticated = Router::new()
            .route(paths::LINK, get(link))
            .route(paths::METER_EVENTS, post(meter))
            .route(paths::UPLOADS, post(upload_grant))
            .route(paths::GITHUB_TOKEN, post(github_token))
            .route(paths::CERT_RENEW, post(cert_renew))
            .route(paths::SECRETS_LEASE, post(lease))
            .route_layer(middleware::from_fn_with_state(
                inner.clone(),
                require_instance,
            ));
        let router = Router::new()
            .route(paths::ENROLL, post(enroll))
            .route("/_bundles/{name}", get(bundle))
            .route("/_uploads/{id}", put(upload_put))
            .merge(authenticated)
            .with_state(inner.clone());
        let config = ca.server_config(crate::ca::ClientAuth::Optional)?;
        let guard = serve_tls(listener, config, router);
        Ok(Self {
            inner,
            _guard: Arc::new(guard),
        })
    }

    /// `https://127.0.0.1:<port>` (the public enrollment base and the Runtime API base).
    #[must_use]
    pub fn url(&self) -> String {
        self.inner.url.clone()
    }

    /// `wss://127.0.0.1:<port>/v1/instance/link`.
    #[must_use]
    pub fn link_url(&self) -> String {
        format!(
            "{}{}",
            self.inner.url.replacen("https://", "wss://", 1),
            paths::LINK
        )
    }

    /// The enrollment-response key: base64 of the 32 raw Ed25519 bytes (the image's
    /// `trust/enrollment-response.pub` format).
    #[must_use]
    pub fn enroll_public_key_pem(&self) -> String {
        public_key_text(&self.inner.enroll_key)
    }

    /// The release-signing key, same format (the image's `trust/release-signing.pub`).
    #[must_use]
    pub fn release_public_key_pem(&self) -> String {
        public_key_text(&self.inner.release_key)
    }

    /// The v0 bundle signature: base64 Ed25519 (release key) over the ASCII lowercase hex sha256.
    #[must_use]
    pub fn sign_release(&self, sha256_hex: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(
            self.inner
                .release_key
                .sign(sha256_hex.to_ascii_lowercase().as_bytes())
                .as_ref(),
        )
    }

    /// base64 Ed25519 (enrollment key) over [`canonical_json`] of `value`.
    #[must_use]
    pub fn sign_value(&self, value: &serde_json::Value) -> String {
        self.inner.sign_value(value)
    }

    /// `update` with its `signature`: over the canonical JSON of the payload without `signature`.
    #[must_use]
    pub fn signed_config_update(&self, mut update: ConfigUpdate) -> ConfigUpdate {
        update.signature = None;
        let mut value = serde_json::to_value(&update).unwrap_or_default();
        if let Some(map) = value.as_object_mut() {
            map.remove("signature");
        }
        update.signature = Some(self.inner.sign_value(&value));
        update
    }

    /// A single-use enrollment token (`etie_` + 43 base64url characters) bound to `spec`.
    #[must_use]
    pub fn issue_token(&self, spec: TokenSpec) -> String {
        let token = format!("etie_{}", self.inner.random_b64url(32));
        self.inner.state().tokens.insert(token.clone(), spec);
        token
    }

    /// How the next enrollment responses are signed.
    pub fn set_signature_mode(&self, mode: SignatureMode) {
        self.inner.state().signature_mode = mode;
    }

    /// The enrollment requests received.
    #[must_use]
    pub fn enroll_requests(&self) -> Vec<EnrollRequest> {
        self.inner.state().enroll_requests.clone()
    }

    /// The release later enrollments pin.
    pub fn set_release(&self, pin: ReleasePin) {
        self.inner.state().opts.release = Some(pin);
    }

    /// Changes the options for later requests (gate, flags, lease items …).
    pub fn update_options(&self, f: impl FnOnce(&mut ControllerOptions)) {
        f(&mut self.inner.state().opts);
    }

    /// Refuses `instance_id`'s certificate on every authenticated route (`401`): the identity-level
    /// kill switch (IA §3.5).
    pub fn revoke_instance(&self, instance_id: &str) {
        self.inner.state().revoked.insert(instance_id.to_owned());
    }

    /// Packs `files`, serves the bundle at `/_bundles/<slug>@<version>.tar.zst` and returns its pin
    /// (sha256 and the release signature).
    ///
    /// # Errors
    /// An invalid bundle path.
    pub fn publish_bundle(
        &self,
        files: &[(&str, &[u8])],
        slug: &str,
        version: &str,
    ) -> anyhow::Result<ReleasePin> {
        let bytes = pack_bundle(files)?;
        let sha256 = sha256_hex(&bytes);
        let name = format!("{slug}@{version}.tar.zst");
        let pin = ReleasePin {
            agent_slug: slug.to_owned(),
            version: version.to_owned(),
            bundle_url: format!("{}/_bundles/{name}", self.inner.url),
            signature: self.sign_release(&sha256),
            sha256,
        };
        self.inner.state().bundles.insert(name, bytes);
        Ok(pin)
    }

    // ── the link ────────────────────────────────────────────────────────────────────────────────

    #[must_use = "the frame id is how a test matches the runtime's ack"]
    /// Queues a down frame (a fresh id) and sends it on the live link; unacked frames are
    /// redelivered after every reconnect. Returns the frame id.
    pub fn send_down(&self, body: Body) -> String {
        self.send_down_frame(down_frame(body))
    }

    #[must_use = "the frame id is how a test matches the runtime's ack"]
    /// Sends `frame` as is (a duplicate id is how a redelivery looks).
    pub fn send_down_frame(&self, frame: Frame) -> String {
        let id = frame.id.clone();
        let text = to_text(&frame);
        let mut st = self.inner.state();
        if !st.down_queue.iter().any(|f| f.id == id) {
            st.down_queue.push(frame);
        }
        if let Some(live) = &st.live {
            let _ = live.tx.try_send(Outgoing::Text(text));
        }
        id
    }

    /// Closes the live link (the runtime reconnects).
    pub fn disconnect(&self) {
        if let Some(live) = self.inner.state().live.take() {
            let _ = live.tx.try_send(Outgoing::Close);
        }
    }

    /// Makes new link upgrades fail with `503` (and closes the live one when `true`).
    pub fn set_link_refused(&self, refused: bool) {
        self.inner.state().link_refused = refused;
        if refused {
            self.disconnect();
        }
    }

    /// Up frames received: every durable frame once (by `seq`) and every non-durable one, in
    /// arrival order.
    #[must_use]
    pub fn up_frames(&self) -> Vec<Frame> {
        self.inner.state().up_frames.clone()
    }

    /// The bodies of the durable up frames persisted, in `seq` order of arrival.
    #[must_use]
    pub fn durable_bodies(&self) -> Vec<Body> {
        self.inner
            .state()
            .up_frames
            .iter()
            .filter(|f| f.seq.is_some())
            .map(|f| f.body.clone())
            .collect()
    }

    /// The `command.result` frames received (spec 019 decision 19), in order.
    #[must_use]
    pub fn command_results(&self) -> Vec<CommandResult> {
        self.durable_bodies()
            .into_iter()
            .filter_map(|b| match b {
                Body::CommandResult(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    /// Durable frames received again (a `seq` already persisted).
    #[must_use]
    pub fn duplicates(&self) -> u64 {
        self.inner.state().duplicates
    }

    /// Down frame ids the runtime acked.
    #[must_use]
    pub fn acked_down(&self) -> Vec<String> {
        self.inner.state().acked_down.clone()
    }

    /// Link connections that completed the handshake.
    #[must_use]
    pub fn connections(&self) -> u64 {
        self.inner.state().connections
    }

    /// Whether a link is up.
    #[must_use]
    pub fn connected(&self) -> bool {
        self.inner.state().live.is_some()
    }

    /// The `hello`s received.
    #[must_use]
    pub fn hellos(&self) -> Vec<Hello> {
        self.inner.state().hellos.clone()
    }

    // ── meter ───────────────────────────────────────────────────────────────────────────────────

    /// Rejects the events with these ids (`MeterRejection { reason: "invalid" }`).
    pub fn reject_event_ids(&self, ids: impl IntoIterator<Item = String>) {
        self.inner.state().reject_ids.extend(ids);
    }

    /// Rejects every event `pred` matches.
    pub fn reject_events(&self, pred: impl Fn(&MeterEvent) -> bool + Send + Sync + 'static) {
        self.inner.state().reject_filter = Some(Arc::new(pred));
    }

    /// Answers the next `n` meter posts `429`.
    pub fn meter_429(&self, n: u32) {
        self.inner.state().meter_429 = n;
    }

    /// Meter events stored (deduplicated), in arrival order.
    #[must_use]
    pub fn meter_events(&self) -> Vec<MeterEvent> {
        self.inner.state().meter.clone()
    }

    /// Meter requests received (429s included).
    #[must_use]
    pub fn meter_posts(&self) -> u64 {
        self.inner.state().meter_posts
    }

    // ── the other routes ────────────────────────────────────────────────────────────────────────

    /// Completed uploads: the request and the bytes.
    #[must_use]
    pub fn uploads(&self) -> Vec<(UploadRequest, Vec<u8>)> {
        let st = self.inner.state();
        st.upload_order
            .iter()
            .filter_map(|id| match st.uploads.get(id) {
                Some((req, Some(bytes))) => Some((req.clone(), bytes.clone())),
                _ => None,
            })
            .collect()
    }

    /// GitHub token requests received.
    #[must_use]
    pub fn github_token_requests(&self) -> Vec<GithubTokenRequest> {
        self.inner.state().github.clone()
    }

    /// A single-use nonce for a forced rotation (`instance.command rotate`).
    #[must_use]
    pub fn issue_rotate_nonce(&self) -> String {
        let nonce = self.inner.random_b64url(16);
        self.inner.state().rotate_nonces.insert(nonce.clone());
        nonce
    }

    /// Certificates renewed.
    #[must_use]
    pub fn renewals(&self) -> u64 {
        self.inner.state().renewals
    }

    /// Lease items asked for, in order (refused ones included).
    #[must_use]
    pub fn leases(&self) -> Vec<String> {
        self.inner.state().leases.clone()
    }
}

// ── handlers ─────────────────────────────────────────────────────────────────────────────────

/// The authenticated instance of a request.
#[derive(Debug, Clone)]
struct Instance(String);

async fn require_instance(
    State(inner): State<Arc<Inner>>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<PeerInstance>()
        .and_then(|p| p.0.clone());
    match peer {
        Some(id) if !inner.state().revoked.contains(&id) => {
            request.extensions_mut().insert(Instance(id));
            next.run(request).await
        }
        Some(_) => (StatusCode::UNAUTHORIZED, "instance revoked").into_response(),
        None => (
            StatusCode::UNAUTHORIZED,
            "an instance client certificate is required",
        )
            .into_response(),
    }
}

fn refuse(reason: RefusalReason) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(EnrollmentRefused::new(reason)),
    )
        .into_response()
}

fn placeholder_release() -> ReleasePin {
    ReleasePin {
        agent_slug: "fake-agent".to_owned(),
        version: "0.0.0".to_owned(),
        bundle_url: String::new(),
        sha256: String::new(),
        signature: String::new(),
    }
}

async fn enroll(State(inner): State<Arc<Inner>>, Json(req): Json<EnrollRequest>) -> Response {
    let mut st = inner.state();
    st.enroll_requests.push(req.clone());
    let Some(spec) = st.tokens.get(&req.token).cloned() else {
        return refuse(RefusalReason::TokenInvalid);
    };
    if spec.instance_id != req.instance_id {
        return refuse(RefusalReason::TokenInvalid);
    }
    if spec
        .machine_id
        .as_ref()
        .is_some_and(|m| *m != req.machine_id)
    {
        return refuse(RefusalReason::BindingMismatch);
    }
    if spec
        .image_version
        .as_ref()
        .is_some_and(|v| *v != req.image_version)
    {
        return refuse(RefusalReason::ImageMismatch);
    }
    let signed = match inner
        .ca
        .sign_csr_aged(&req.csr, st.opts.cert_ttl, st.opts.cert_age)
    {
        Ok(signed) if signed.instance_id == spec.instance_id => signed,
        Ok(_) | Err(_) => return refuse(RefusalReason::IdentityUnavailable),
    };
    st.tokens.remove(&req.token);
    let opts = &st.opts;
    let response = EnrollResponse {
        client_cert: signed.pem,
        ca_chain: inner.ca.ca_pem(),
        bao_role: format!("instance-{}", spec.instance_id),
        tailscale_auth_key: String::new(),
        tailnet_endpoints: TailnetEndpoints {
            link_url: format!(
                "{}{}",
                inner.url.replacen("https://", "wss://", 1),
                paths::LINK
            ),
            api_url: inner.url.clone(),
            llm_url: inner.llm_url.clone(),
            bao_url: inner.bao_url.clone(),
        },
        volume: VolumeEncryption {
            encryption: "none".to_owned(),
            device_hint: None,
        },
        egress_policy: serde_json::json!({}),
        fleet: None,
        release: opts.release.clone().unwrap_or_else(placeholder_release),
        mode: opts.mode.clone(),
        managed: opts.managed,
        gate_mode: opts.gate_mode.clone(),
        gate: opts.gate.clone(),
        retention_days: opts.retention_days,
        telemetry: serde_json::json!({}),
        agent_pin: None,
        runtime_flags: opts.runtime_flags,
    };
    let mode = st.signature_mode;
    drop(st);
    let value = serde_json::to_value(&response).unwrap_or_default();
    let body = serde_json::to_vec(&value).unwrap_or_default();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json");
    match mode {
        SignatureMode::Good => builder = builder.header(SIGNATURE_HEADER, inner.sign_value(&value)),
        SignatureMode::Bad => {
            builder = builder.header(
                SIGNATURE_HEADER,
                inner.sign_value(&serde_json::json!({"not": "the body"})),
            );
        }
        SignatureMode::Missing => {}
    }
    builder
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn link(
    State(inner): State<Arc<Inner>>,
    Extension(Instance(id)): Extension<Instance>,
    ws: WebSocketUpgrade,
) -> Response {
    if inner.state().link_refused {
        return (StatusCode::SERVICE_UNAVAILABLE, "link refused (fake knob)").into_response();
    }
    ws.protocols([SUBPROTOCOL])
        .max_message_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| connection(inner, id, socket))
}

async fn send_frame(socket: &mut WebSocket, body: Body) -> bool {
    socket
        .send(Message::Text(to_text(&down_frame(body)).into()))
        .await
        .is_ok()
}

#[allow(
    clippy::too_many_lines,
    reason = "the handshake and the frame loop of one connection"
)]
async fn connection(inner: Arc<Inner>, instance_id: String, mut socket: WebSocket) {
    let hello = loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                if let Ok(Frame {
                    body: Body::Hello(hello),
                    ..
                }) = serde_json::from_str::<Frame>(text.as_str())
                {
                    break hello;
                }
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => return,
            Some(Ok(_)) => {}
        }
    };
    let (ack_up_to_seq, proto_version) = {
        let mut st = inner.state();
        st.hellos.push(hello.clone());
        (
            st.durable_seq.get(&instance_id).copied().unwrap_or(0),
            st.opts.proto_version.clone(),
        )
    };
    let now = OffsetDateTime::now_utc();
    let welcome = Welcome {
        server_ts: now,
        t1: now,
        resume_down_from: None,
        ack_up_to_seq,
        config_version: 0,
        pending_commands: 0,
        instance_proto_version: proto_version,
    };
    if !send_frame(&mut socket, Body::Welcome(welcome)).await {
        return;
    }
    // Bounded: a frame that does not fit stays queued and is redelivered on the next connection.
    let (tx, mut rx) = mpsc::channel(LINK_BUFFER);
    let conn = {
        let mut st = inner.state();
        st.connections += 1;
        let conn = st.connections;
        if let Some(old) = st.live.take() {
            let _ = old.tx.try_send(Outgoing::Close);
        }
        // Queued (unacked) down frames go first, in order, before anything sent later.
        for frame in &st.down_queue {
            let _ = tx.try_send(Outgoing::Text(to_text(frame)));
        }
        st.live = Some(Live {
            conn,
            tx: tx.clone(),
        });
        conn
    };
    loop {
        tokio::select! {
            incoming = socket.next() => {
                let text = match incoming {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                    Some(Ok(_)) => continue,
                };
                let frame = match serde_json::from_str::<Frame>(text.as_str()) {
                    Ok(frame) => frame,
                    Err(error) => {
                        tracing::warn!(%error, "fake controller: an unreadable up frame");
                        continue;
                    }
                };
                let reply = {
                    let mut st = inner.state();
                    match &frame.body {
                        Body::Hello(_) => None,
                        Body::Ack(ack) => {
                            st.down_queue.retain(|f| !ack.ids.contains(&f.id));
                            st.acked_down.extend(ack.ids.iter().cloned());
                            st.up_frames.push(frame.clone());
                            None
                        }
                        Body::Ping(ping) => {
                            st.up_frames.push(frame.clone());
                            Some(Body::Pong(Pong { t0: ping.t0, server_ts: OffsetDateTime::now_utc() }))
                        }
                        _ => {
                            if let Some(seq) = frame.seq {
                                let last = st.durable_seq.get(&instance_id).copied().unwrap_or(0);
                                if seq > last {
                                    st.durable_seq.insert(instance_id.clone(), seq);
                                    st.up_frames.push(frame.clone());
                                } else {
                                    st.duplicates += 1;
                                }
                                Some(Body::Uack(Uack { up_to_seq: seq.max(last) }))
                            } else {
                                st.up_frames.push(frame.clone());
                                None
                            }
                        }
                    }
                };
                if let Some(body) = reply
                    && !send_frame(&mut socket, body).await
                {
                    break;
                }
            }
            out = rx.recv() => match out {
                Some(Outgoing::Text(text)) => {
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Some(Outgoing::Close) | None => {
                    let _ = socket.send(Message::Close(None)).await;
                    break;
                }
            },
        }
    }
    let mut st = inner.state();
    if st.live.as_ref().is_some_and(|l| l.conn == conn) {
        st.live = None;
    }
}

async fn meter(
    State(inner): State<Arc<Inner>>,
    Extension(Instance(id)): Extension<Instance>,
    Json(batch): Json<MeterBatch>,
) -> Response {
    let mut st = inner.state();
    st.meter_posts += 1;
    if st.meter_429 > 0 {
        st.meter_429 -= 1;
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "1")],
            "slow down (fake knob)",
        )
            .into_response();
    }
    let mut ack = MeterAck::default();
    let mut boots = Vec::new();
    for event in batch.events {
        let filtered = st.reject_filter.as_ref().is_some_and(|f| f(&event));
        let reason = if st.reject_ids.contains(&event.event_id) || filtered {
            Some("invalid".to_owned())
        } else if event.instance_id != id {
            Some("instance_mismatch".to_owned())
        } else {
            event.check().err().map(str::to_owned)
        };
        if let Some(reason) = reason {
            ack.rejected.push(MeterRejection {
                event_id: event.event_id,
                reason,
            });
            continue;
        }
        boots.push(event.boot_id.clone());
        let key = (event.boot_id.clone(), event.seq);
        if st.meter_ids.contains(&event.event_id) || st.meter_keys.contains(&key) {
            continue;
        }
        st.meter_ids.insert(event.event_id.clone());
        st.meter_keys.insert(key);
        let max = st.meter_max.entry(event.boot_id.clone()).or_insert(0);
        *max = (*max).max(event.seq);
        st.meter.push(event);
    }
    for boot in boots {
        if let Some(max) = st.meter_max.get(&boot) {
            ack.acked.insert(boot, *max);
        }
    }
    Json(ack).into_response()
}

async fn upload_grant(State(inner): State<Arc<Inner>>, Json(req): Json<UploadRequest>) -> Response {
    let upload_id = format!("upl_{}", ulid::Ulid::new());
    let grant = UploadGrant {
        upload_id: upload_id.clone(),
        url: format!("{}/_uploads/{upload_id}", inner.url),
        method: "PUT".to_owned(),
        headers: BTreeMap::new(),
        expires_at: OffsetDateTime::now_utc() + time::Duration::minutes(15),
    };
    let mut st = inner.state();
    st.uploads.insert(upload_id.clone(), (req, None));
    st.upload_order.push(upload_id);
    Json(grant).into_response()
}

async fn upload_put(
    State(inner): State<Arc<Inner>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let mut st = inner.state();
    match st.uploads.get_mut(&id) {
        Some((_, slot @ None)) => {
            *slot = Some(body.to_vec());
            StatusCode::OK.into_response()
        }
        Some((_, Some(_))) => (StatusCode::CONFLICT, "single-use URL already used").into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn github_token(
    State(inner): State<Arc<Inner>>,
    Json(req): Json<GithubTokenRequest>,
) -> Response {
    inner.state().github.push(req);
    Json(GithubToken {
        token: format!("ghs_fake{}", inner.random_b64url(18)),
        expires_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
    })
    .into_response()
}

async fn cert_renew(
    State(inner): State<Arc<Inner>>,
    Extension(Instance(id)): Extension<Instance>,
    Json(req): Json<CertRenewRequest>,
) -> Response {
    let (ttl, age) = {
        let mut st = inner.state();
        if let Some(nonce) = &req.rotate_nonce
            && !st.rotate_nonces.remove(nonce)
        {
            return (StatusCode::FORBIDDEN, "unknown rotate nonce").into_response();
        }
        (st.opts.cert_ttl, st.opts.cert_age)
    };
    match inner.ca.sign_csr_aged(&req.csr, ttl, age) {
        Ok(signed) if signed.instance_id == id => {
            inner.state().renewals += 1;
            Json(CertRenewResponse {
                client_cert: signed.pem,
                ca_chain: inner.ca.ca_pem(),
            })
            .into_response()
        }
        Ok(_) => (StatusCode::FORBIDDEN, "the CSR names another instance").into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
    }
}

async fn lease(State(inner): State<Arc<Inner>>, Json(req): Json<SecretsLeaseRequest>) -> Response {
    let mut st = inner.state();
    st.leases.push(req.item.clone());
    match st.opts.lease_items.get(&req.item) {
        Some(values) => {
            let ttl =
                time::Duration::seconds(i64::try_from(st.opts.lease_ttl.as_secs()).unwrap_or(3600));
            Json(SecretsLease {
                item: req.item,
                values: values.clone(),
                expires_at: OffsetDateTime::now_utc() + ttl,
            })
            .into_response()
        }
        None => (
            StatusCode::FORBIDDEN,
            Json(ItemNotAllowed {
                error: "item_not_allowed".to_owned(),
            }),
        )
            .into_response(),
    }
}

async fn bundle(State(inner): State<Arc<Inner>>, Path(name): Path<String>) -> Response {
    match inner.state().bundles.get(&name) {
        Some(bytes) => {
            ([(header::CONTENT_TYPE, "application/zstd")], bytes.clone()).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
