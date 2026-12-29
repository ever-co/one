//! One's side of the link to its app gateways (spec 088, plan section 3, decisions L1 to L6).
//!
//! A gateway asks One over `/v1/app-gateway/link/*`: `GET policy?after=`, `GET parts/{digest}` and
//! `POST report`. [`LinkApi::router`] proves every request before anything else reads it, then hands it
//! to the contract's slot [`GatewayControls`], which the `app-gateway` plugin fills, nesting this router
//! under its own routes:
//!
//! - the field `ever-link` is read strictly, the `Host` is the audience's, and the time lies within the
//!   window, 60 seconds back and 10 ahead: the head alone, before anything else;
//! - the installation gave One this control key for this gateway;
//! - the text the gateway signed is made again from the request as it came (the method, the target with
//!   its query) and the body's hash that the field carries (form 2), and checked with that key;
//! - a nonce is taken once per gateway within 70 seconds, at most [`NONCES_PER_GATEWAY`] in that time;
//! - a gateway has at most [`IN_FLIGHT_PER_GATEWAY`] proven requests in flight, and one more gets 503;
//! - only then is the body read, within [`BODY_WAIT`]: none for a question, at most [`BODY_MOST`] for a
//!   report, and it must have the hash that was signed;
//! - a report's number counts once ([`Reported::Seen`]).
//!
//! Every check that fails answers the same plain 401. Only One's log says which one failed (L4), and it
//! never writes a value of the request; once the key is found, it names the gateway. It writes at most
//! [`LOG_LINES_PER_SECOND`] lines a second for each reason, so requests nobody proved cannot flood it.
//!
//! The question for a newer policy is held at most [`LINK_HOLD_S`], the number the gateways wait for
//! with a margin (L5).

pub mod probe;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ever_one_app_gateway_api::changes::{Batch, Delivery};
use ever_one_app_gateway_api::{GatewayControl, GatewayControls, Reported};
use ever_one_app_gateway_core::{
    LINK_FIELD, LINK_HOLD_S, LINK_NONCES_KEPT_S, LINK_PATH, LinkField, LinkRequest, link_body,
    link_fresh,
};
use ever_one_core::OneError;
use ever_one_crypto::es256::Es256PublicKey;
use serde_json::Value;

/// The most bytes of a report's body. A question for a policy or a part has none: a body there is
/// refused ([`Refused::Body`]).
pub const BODY_MOST: usize = 1024 * 1024;
/// How long the body of a proven request may take to come: a report is small, and a sender that stalls
/// keeps neither a task nor a buffer of One's longer than this.
pub const BODY_WAIT: Duration = Duration::from_secs(20);
/// The most nonces of one gateway within [`LINK_NONCES_KEPT_S`]. A gateway asks for its policy at most
/// once a second, fetches at most 64 parts of a document and reports once a minute: some 200 requests in
/// that time. Past this bound it is refused until its oldest nonces end, so that no key makes One's
/// memory grow.
pub const NONCES_PER_GATEWAY: usize = 1024;
/// The most proven requests of one gateway that One serves at once (RN5). A gateway holds one question
/// for its policy, asks for its parts one by one and reports once a minute, two of its generations ask
/// during a switch, and a node's relay carries at most 16 at once too. One more is answered 503, so a
/// control key that leaked cannot tie up One's tasks or buffers.
pub const IN_FLIGHT_PER_GATEWAY: usize = 16;
/// The most lines a second that One's log writes for one reason a request is refused, or for the link
/// being away or a gateway busy (N6). The next line written says how many were not (`unsaid`).
pub const LOG_LINES_PER_SECOND: u64 = 10;

/// Why a request of a gateway is refused. Only One's log names it (L4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No field `ever-link`, or one not in its form.
    Field,
    /// The `Host` is not the audience's.
    Host,
    /// The time lies outside the window.
    Time,
    /// A value would make the signed text ambiguous.
    Text,
    /// The installation gave One no such key for this gateway.
    Key,
    /// The signature is not the key's over the request as it came.
    Signature,
    /// The nonce was taken within the window.
    Nonce,
    /// The gateway has [`NONCES_PER_GATEWAY`] nonces within the window already.
    Nonces,
    /// A question with a body, a report longer than [`BODY_MOST`], a body that did not come within
    /// [`BODY_WAIT`] or has another hash than the signed one, or a report that cannot be read or names
    /// another gateway.
    Body,
    /// The report's number was taken before.
    Number,
}

impl Refused {
    /// The word that One's log writes.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Field => "field",
            Self::Host => "host",
            Self::Time => "time",
            Self::Text => "text",
            Self::Key => "key",
            Self::Signature => "signature",
            Self::Nonce => "nonce",
            Self::Nonces => "nonces",
            Self::Body => "body",
            Self::Number => "number",
        }
    }
}

/// The nonces each gateway used within [`LINK_NONCES_KEPT_S`] (L2). Only a proven request adds one, so
/// only a gateway whose key One knows has an entry, of at most [`NONCES_PER_GATEWAY`].
#[derive(Debug, Default)]
pub struct Nonces {
    by_gateway: Mutex<HashMap<String, VecDeque<(u64, String)>>>,
}

impl Nonces {
    /// Takes `nonce` of `gateway` at `now`, in seconds.
    ///
    /// # Errors
    /// [`Refused::Nonce`] for one taken within the window; [`Refused::Nonces`] when the gateway has
    /// [`NONCES_PER_GATEWAY`] within it.
    pub fn take(&self, gateway: &str, nonce: &str, now: u64) -> Result<(), Refused> {
        let mut by_gateway = self
            .by_gateway
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let taken = by_gateway.entry(gateway.to_owned()).or_default();
        while taken
            .front()
            .is_some_and(|(at, _)| at.saturating_add(LINK_NONCES_KEPT_S) < now)
        {
            taken.pop_front();
        }
        if taken.iter().any(|(_, seen)| seen == nonce) {
            return Err(Refused::Nonce);
        }
        if taken.len() >= NONCES_PER_GATEWAY {
            return Err(Refused::Nonces);
        }
        taken.push_back((now, nonce.to_owned()));
        Ok(())
    }
}

/// The proven requests each gateway has in flight (RN5). Only a proven request counts, so only a gateway
/// whose key One knows has an entry, and the entry goes with its last request.
#[derive(Debug, Default)]
pub struct InFlight {
    by_gateway: Mutex<HashMap<String, usize>>,
}

impl InFlight {
    /// A place for one more request of `gateway`, kept until it is dropped; none when the gateway has
    /// [`IN_FLIGHT_PER_GATEWAY`] in flight.
    #[must_use]
    pub fn enter(self: &Arc<Self>, gateway: &str) -> Option<Place> {
        let mut by_gateway = self
            .by_gateway
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let count = by_gateway.entry(gateway.to_owned()).or_default();
        if *count >= IN_FLIGHT_PER_GATEWAY {
            return None;
        }
        *count += 1;
        Some(Place {
            flights: Arc::clone(self),
            gateway: gateway.to_owned(),
        })
    }

    /// How many gateways have a request in flight.
    #[must_use]
    pub fn gateways(&self) -> usize {
        self.by_gateway
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// A request's place among those of its gateway in flight, given back when it is dropped.
#[derive(Debug)]
pub struct Place {
    flights: Arc<InFlight>,
    gateway: String,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut by_gateway = self
            .flights
            .by_gateway
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = by_gateway.get_mut(&self.gateway) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                by_gateway.remove(&self.gateway);
            }
        }
    }
}

/// The lines One's log wrote in the current second for each reason, and those it did not write since its
/// last line (N6).
#[derive(Debug, Default)]
struct Said(Mutex<HashMap<&'static str, Lines>>);

#[derive(Debug, Default)]
struct Lines {
    second: u64,
    written: u64,
    unsaid: u64,
}

impl Said {
    /// Whether a line for `reason` at `now`, in seconds, is written, and if so how many were not since
    /// the last one.
    fn say(&self, reason: &'static str, now: u64) -> Option<u64> {
        let mut said = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let lines = said.entry(reason).or_default();
        if lines.second != now {
            lines.second = now;
            lines.written = 0;
        }
        if lines.written >= LOG_LINES_PER_SECOND {
            lines.unsaid = lines.unsaid.saturating_add(1);
            return None;
        }
        lines.written += 1;
        Some(std::mem::take(&mut lines.unsaid))
    }
}

/// A clock: seconds since 1970.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// One's side of the link.
#[derive(Clone)]
pub struct LinkApi {
    probes: Option<probe::ProbeHub>,
    controls: GatewayControls,
    body_wait: Duration,
    audience: String,
    /// The `Host` fields of the audience, in small letters: its host, and with the default port written.
    hosts: Vec<String>,
    hold: Duration,
    clock: Clock,
    nonces: Arc<Nonces>,
    flights: Arc<InFlight>,
    said: Arc<Said>,
}

impl fmt::Debug for LinkApi {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("LinkApi")
            .field("audience", &self.audience)
            .field("hold", &self.hold)
            .finish_non_exhaustive()
    }
}

impl LinkApi {
    /// The link of One at `audience`, its origin as the gateways were installed with it (such as
    /// `https://one.example.com`), answered by `controls`. `None` when `audience` is no origin. It is
    /// written the way a node's agent writes it for its gateway (the host in small letters, a default
    /// port left out), so `https://One.example.com:443` signs as `https://one.example.com`.
    #[must_use]
    pub fn new(controls: GatewayControls, audience: &str) -> Option<Self> {
        let (audience, hosts) = origin_of(audience)?;
        Some(Self {
            controls,
            probes: None,
            body_wait: BODY_WAIT,
            audience,
            hosts,
            hold: Duration::from_secs(LINK_HOLD_S),
            clock: Arc::new(system_seconds),
            nonces: Arc::default(),
            flights: Arc::default(),
            said: Arc::default(),
        })
    }

    /// How long a question for a newer policy is held: [`LINK_HOLD_S`], the gateways' own number (L5).
    #[must_use]
    pub const fn hold(&self) -> Duration {
        self.hold
    }

    /// Also carry signed test orders for approved stages. No extra HTTP route
    /// is exposed and only an authenticated gateway can receive its own order.
    #[must_use]
    pub fn with_probes(mut self, probes: probe::ProbeHub) -> Self {
        self.probes = Some(probes);
        self
    }

    /// The same with another hold, for a test that cannot wait [`LINK_HOLD_S`].
    #[must_use]
    pub fn with_hold(mut self, hold: Duration) -> Self {
        self.hold = hold;
        self
    }

    /// The same with another wait for a body, for a test that cannot wait [`BODY_WAIT`].
    #[must_use]
    pub const fn with_body_wait(mut self, wait: Duration) -> Self {
        self.body_wait = wait;
        self
    }

    /// The same with another clock.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The routes, to nest at `/v1/app-gateway/link`: the gateway signs the whole target, so a request
    /// is proven by the path it came on, not the one left after nesting.
    pub fn router(self) -> Router {
        Router::new()
            .route("/policy", get(policy))
            .route("/parts/{digest}", get(part))
            .route("/report", post(report))
            .route("/probe", post(probe_result))
            .route("/changes", post(changes))
            .with_state(Arc::new(self))
    }

    /// The checks of L1 and L2, in this order: the field, the host and the time, which need the head
    /// only; the key, which needs the store; the text with the body's hash that the field carries, the
    /// signature and the nonce; last the body, at most `most` bytes (0 for a question) within
    /// [`BODY_WAIT`], with the hash that was signed. So One reads no byte of a body before the gateway's
    /// key has signed the request, and a request taken once is not read again. Nothing of the request
    /// counts before all of them hold. A proven request takes a place among its gateway's in flight
    /// before its body is read, and keeps it until it is answered.
    async fn prove(&self, request: Request, most: usize) -> Result<Proven, StatusCode> {
        let control = self.controls.get().map_err(|error| self.away(&error))?;
        let uri = request
            .extensions()
            .get::<OriginalUri>()
            .map_or_else(|| request.uri().clone(), |original| original.0.clone());
        let target = uri.path_and_query().map_or_else(
            || uri.path().to_owned(),
            |target| target.as_str().to_owned(),
        );
        let (head, body) = request.into_parts();
        let now = (self.clock)();
        let field = field_of(&head.headers).ok_or_else(|| self.refuse(Refused::Field, None))?;
        let host = host_of(&head);
        if !host.is_some_and(|host| self.hosts.iter().any(|one| one.eq_ignore_ascii_case(host))) {
            return Err(self.refuse(Refused::Host, None));
        }
        if !link_fresh(field.time, now) {
            return Err(self.refuse(Refused::Time, None));
        }
        let jwk = control.key(&field.gateway, &field.key).await;
        let jwk = jwk.map_err(|error| self.away(&error))?;
        let key = jwk
            .and_then(|jwk| Es256PublicKey::from_jwk(&Value::Object(jwk)))
            .filter(|key| key.thumbprint() == field.key)
            .ok_or_else(|| self.refuse(Refused::Key, None))?;
        // From here the gateway is one that One gave this key: the log may name it.
        let gateway = Some(field.gateway.as_str());
        let signed = LinkRequest {
            gateway: &field.gateway,
            key: &field.key,
            audience: &self.audience,
            method: head.method.as_str(),
            target: &target,
            time: field.time,
            nonce: &field.nonce,
            body: &field.body,
        };
        let text = signed
            .text()
            .ok_or_else(|| self.refuse(Refused::Text, gateway))?;
        if !key.verifies(text.as_bytes(), &field.signature) {
            return Err(self.refuse(Refused::Signature, gateway));
        }
        self.nonces
            .take(&field.gateway, &field.nonce, now)
            .map_err(|reason| self.refuse(reason, gateway))?;
        let place = self
            .flights
            .enter(&field.gateway)
            .ok_or_else(|| self.busy(&field.gateway))?;
        // The gateway signed this request: now its body is read, and it must be the one it signed.
        let read = tokio::time::timeout(self.body_wait, axum::body::to_bytes(body, most)).await;
        let body = read
            .ok()
            .and_then(Result::ok)
            .filter(|body| link_body(body) == field.body)
            .ok_or_else(|| self.refuse(Refused::Body, gateway))?;
        Ok(Proven {
            gateway: field.gateway,
            key: field.key,
            target,
            body,
            control,
            _place: place,
        })
    }

    /// The plain 401 of every failed check (L4). The log names the check and no value of the request;
    /// once the key is found, it also names the gateway, whose id One gave it, so that an operator sees
    /// which gateway has a wrong clock or key.
    fn refuse(&self, reason: Refused, gateway: Option<&str>) -> StatusCode {
        if let Some(unsaid) = self.said.say(reason.word(), (self.clock)()) {
            tracing::info!(
                reason = reason.word(),
                gateway,
                unsaid,
                "a request of a gateway is refused"
            );
        }
        StatusCode::UNAUTHORIZED
    }

    /// What answers is away, or there is no `app-gateway` plugin: the gateway asks again later.
    fn away(&self, error: &OneError) -> StatusCode {
        if let Some(unsaid) = self.said.say("away", (self.clock)()) {
            tracing::warn!(%error, unsaid, "the link cannot answer a gateway now");
        }
        StatusCode::SERVICE_UNAVAILABLE
    }

    /// A proven gateway with [`IN_FLIGHT_PER_GATEWAY`] requests in flight: it asks again later, as
    /// it does after the relay's 503.
    fn busy(&self, gateway: &str) -> StatusCode {
        if let Some(unsaid) = self.said.say("busy", (self.clock)()) {
            tracing::warn!(
                gateway,
                unsaid,
                "a gateway has too many requests in flight; one more is answered 503"
            );
        }
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// A request that holds: its gateway, its target as it came, its body, what answers it, and its place
/// among its gateway's in flight until it is answered.
struct Proven {
    gateway: String,
    key: String,
    target: String,
    body: Bytes,
    control: Arc<dyn GatewayControl>,
    _place: Place,
}

async fn policy(State(api): State<Arc<LinkApi>>, request: Request) -> Response {
    let proven = match api.prove(request, 0).await {
        Ok(proven) => proven,
        Err(status) => return status.into_response(),
    };
    let Some(after) = after_of(&proven.target) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let newer = proven.control.newer(&proven.gateway, after, api.hold);
    let order = async {
        match &api.probes {
            Some(hub) => (hub, hub.next(&proven.gateway, &proven.key, after).await),
            None => std::future::pending().await,
        }
    };
    let answer = tokio::select! {
        biased;
        (hub, (token, program)) = order => {
            let valid = proven.control.probe(&proven.gateway, &proven.key, &program, after).await;
            if !matches!(valid, Ok(true)) {
                hub.cancel_delivery(&token);
                return match valid {
                    Err(error) => api.away(&error),
                    Ok(_) => StatusCode::CONFLICT,
                }.into_response();
            }
            return (
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-store")],
                axum::Json(serde_json::json!({"probe": token}))
            ).into_response();
        },
        newer = tokio::time::timeout(api.hold, newer) => newer,
    };
    match answer {
        Ok(Ok(Some(offer))) => (StatusCode::OK, axum::Json(offer)).into_response(),
        // Nothing newer while the question was held; the gateway asks again.
        Ok(Ok(None)) | Err(_) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(error)) => api.away(&error).into_response(),
    }
}

async fn part(
    State(api): State<Arc<LinkApi>>,
    Path(digest): Path<String>,
    request: Request,
) -> Response {
    let proven = match api.prove(request, 0).await {
        Ok(proven) => proven,
        Err(status) => return status.into_response(),
    };
    if !is_digest(&digest) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match proven.control.part(&proven.gateway, &digest).await {
        Ok(Some(bytes)) => {
            let kind = [(header::CONTENT_TYPE, "application/octet-stream")];
            (StatusCode::OK, kind, bytes).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => api.away(&error).into_response(),
    }
}

/// This channel is independent of reports. Even a proven report can never
/// append entries, advance the acknowledged number or change a policy.
async fn changes(State(api): State<Arc<LinkApi>>, request: Request) -> StatusCode {
    let proven = match api.prove(request, 64 * 1024).await {
        Ok(proven) => proven,
        Err(status) => return status,
    };
    if proven.target != format!("{LINK_PATH}changes") {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(batch) = serde_json::from_slice::<Batch>(&proven.body) else {
        return api.refuse(Refused::Body, Some(&proven.gateway));
    };
    if !batch.valid_for(&proven.gateway) {
        return api.refuse(Refused::Body, Some(&proven.gateway));
    }
    match proven.control.changes(&proven.key, &batch).await {
        Ok(Delivery::Stored) => StatusCode::NO_CONTENT,
        Ok(Delivery::Conflict) => StatusCode::CONFLICT,
        Ok(Delivery::Unavailable) => StatusCode::SERVICE_UNAVAILABLE,
        Err(error) => api.away(&error),
    }
}

/// A report cannot deliver a proof. This route verifies its own method,
/// target, payload and fresh link nonce, before looking up an order.
async fn probe_result(State(api): State<Arc<LinkApi>>, request: Request) -> StatusCode {
    use ever_one_app_gateway_core::probe::Proof;
    let proven = match api.prove(request, 4096).await {
        Ok(proven) => proven,
        Err(status) => return status,
    };
    if proven.target != format!("{LINK_PATH}probe") {
        return StatusCode::BAD_REQUEST;
    }
    let Ok(result) = serde_json::from_slice::<Proof>(&proven.body) else {
        return api.refuse(Refused::Body, Some(&proven.gateway));
    };
    if !result.valid_for(&proven.gateway) {
        return api.refuse(Refused::Body, Some(&proven.gateway));
    }
    let Some(hub) = &api.probes else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    match proven
        .control
        .probe(&proven.gateway, &proven.key, &result.program, result.policy)
        .await
    {
        Err(error) => return api.away(&error),
        Ok(false) => return StatusCode::CONFLICT,
        Ok(true) => {}
    }
    if hub.accept(
        &proven.gateway,
        &proven.key,
        result.policy,
        &result.program,
        result.receipt,
    ) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CONFLICT
    }
}

async fn report(State(api): State<Arc<LinkApi>>, request: Request) -> Response {
    let proven = match api.prove(request, BODY_MOST).await {
        Ok(proven) => proven,
        Err(status) => return status.into_response(),
    };
    let gateway = Some(proven.gateway.as_str());
    let Ok(mut report) = serde_json::from_slice::<Value>(&proven.body) else {
        return api.refuse(Refused::Body, gateway).into_response();
    };
    let number = report.get("number").and_then(Value::as_u64);
    let named = report.get("gateway").and_then(Value::as_str);
    let Some(number) = number.filter(|_| named == gateway) else {
        return api.refuse(Refused::Body, gateway).into_response();
    };
    // Older gateways can continue to report status during upgrade. A
    // legacy receipt is neither retained nor allowed to consume an order.
    if let Some(fields) = report.as_object_mut() {
        fields.remove("probe");
    }
    match proven
        .control
        .report(&proven.gateway, number, &report)
        .await
    {
        Ok(Reported::Taken) => StatusCode::NO_CONTENT.into_response(),
        Ok(Reported::Seen) => api.refuse(Refused::Number, gateway).into_response(),
        Err(error) => api.away(&error).into_response(),
    }
}

fn field_of(headers: &HeaderMap) -> Option<LinkField> {
    let mut fields = headers.get_all(LINK_FIELD).iter();
    let field = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    LinkField::read(field.to_str().ok()?)
}

fn host_of(head: &Parts) -> Option<&str> {
    let host = head.headers.get(header::HOST);
    match host {
        Some(host) => host.to_str().ok(),
        None => head.uri.authority().map(axum::http::uri::Authority::as_str),
    }
}

/// The version after which a newer document is asked for: the query is `after=` and digits, nothing else.
fn after_of(target: &str) -> Option<u64> {
    let (_, query) = target.split_once('?')?;
    let after = query.strip_prefix("after=")?;
    if after.is_empty() || !after.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    after.parse().ok()
}

/// The form of a part's digest in the documents: `sha256:` and 64 small hexadecimal digits.
fn is_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    let digit = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    hex.len() == 64 && hex.bytes().all(digit)
}

/// An origin as the gateways sign it, and the `Host` fields that name it: `https://` or `http://` and a
/// host with no path, query, fragment or user. The origin is `url`'s ASCII serialization, the one a node's
/// agent writes: the host in small letters and a default port left out. A `Host` may name that port.
fn origin_of(audience: &str) -> Option<(String, Vec<String>)> {
    let url = url::Url::parse(audience).ok()?;
    let plain = matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    let host = origin.split_once("://")?.1.to_owned();
    let with_port = match url.port() {
        Some(_) => None,
        None => Some(format!("{host}:{}", url.port_or_known_default()?)),
    };
    let hosts = std::iter::once(host).chain(with_port).collect();
    Some((origin, hosts))
}

fn system_seconds() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_is_after_and_digits_only() {
        assert_eq!(after_of("/v1/app-gateway/link/policy?after=412"), Some(412));
        assert_eq!(after_of("/v1/app-gateway/link/policy?after=0"), Some(0));
        for not_one in [
            "/v1/app-gateway/link/policy",
            "/v1/app-gateway/link/policy?after=",
            "/v1/app-gateway/link/policy?after=-1",
            "/v1/app-gateway/link/policy?after=1&after=2",
            "/v1/app-gateway/link/policy?before=1",
            "/v1/app-gateway/link/policy?after=99999999999999999999",
        ] {
            assert_eq!(after_of(not_one), None, "{not_one}");
        }
    }

    #[test]
    fn a_digest_has_the_documents_form() {
        assert!(is_digest(&format!("sha256:{}", "0a".repeat(32))));
        for not_one in [
            format!("sha256:{}", "0A".repeat(32)),
            format!("sha256:{}", "0a".repeat(31)),
            format!("sha512:{}", "0a".repeat(32)),
            "sha256:..".to_owned(),
        ] {
            assert!(!is_digest(&not_one), "{not_one}");
        }
    }

    #[test]
    fn the_audience_is_an_origin_written_as_the_agent_writes_it() {
        let one = |origin: &str, hosts: &[&str]| {
            Some((
                origin.to_owned(),
                hosts.iter().map(|host| (*host).to_owned()).collect(),
            ))
        };
        let same = one(
            "https://one.example.com",
            &["one.example.com", "one.example.com:443"],
        );
        for written in [
            "https://one.example.com",
            "https://one.example.com/",
            "https://One.Example.COM",
            "https://one.example.com:443",
        ] {
            assert_eq!(origin_of(written), same, "{written}");
        }
        assert_eq!(
            origin_of("http://127.0.0.1:8080"),
            one("http://127.0.0.1:8080", &["127.0.0.1:8080"])
        );
        for not_one in [
            "one.example.com",
            "https://",
            "https://one.example.com/v1",
            "https://one.example.com/?a=1",
            "https://one.example.com/#a",
            "https://ada@one.example.com",
            "ftp://one.example.com",
        ] {
            assert_eq!(origin_of(not_one), None, "{not_one}");
        }
    }

    #[test]
    fn every_reason_has_its_own_word() {
        let words = [
            Refused::Field,
            Refused::Host,
            Refused::Time,
            Refused::Text,
            Refused::Key,
            Refused::Signature,
            Refused::Nonce,
            Refused::Nonces,
            Refused::Body,
            Refused::Number,
        ]
        .map(Refused::word);
        let mut unique = words.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), words.len(), "{words:?}");
    }
}
