//! The link to the control plane (spec 088, A-H67-29, the gateway's part), against a small One in the
//! test: it proves every request as One does (plan section 3, L1 and L2), holds the question for a policy,
//! gives the parts and takes the reports. A policy comes over the link and is reported; the control key and
//! the numbers of the reports outlive a restart; an answer that cannot be read keeps the policy in force and
//! is counted; a refused policy is reported with its reason. Each test runs on SQLite and on PostgreSQL.
//!
//! One test asks One's own side instead: the router of
//! `ever-one-app-gateway-link` behind a port, so that the two sides' texts, fields and checks meet.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "this is a test; the notice of a skip has to reach whoever runs it"
)]

use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_app_gateway_core::{
    Bytes, Decision, Entry, Event, LINK_FIELD, LinkField, LinkRequest, Millis, Offer, Part, Pin,
    Profile, Reach, Settings, link_body, link_fresh,
};
use ever_one_app_gateway_server::link::{ControlKey, Link, LinkSettings, LinkTo};
use ever_one_app_gateway_server::serve::Clock;
use ever_one_app_gateway_server::shell::{Nothing, Shell};
use ever_one_app_gateway_server::store::Store;
use ever_one_app_gateway_server::vault::Vault;
use ever_one_crypto::es256::{Es256PublicKey, Es256Signer};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::http::request::Parts;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

#[macro_use]
mod common;

use common::Db;

const NOW: Millis = 1_797_667_200_000;
const AUDIENCE: &str = "https://one.example.com";
const POLICY: &str = "/v1/app-gateway/link/policy?after=";
const PARTS: &str = "/v1/app-gateway/link/parts/";
const REPORT: &str = "/v1/app-gateway/link/report";
/// How long the One of the test holds a question for a policy when it has nothing newer.
const HOLD: Duration = Duration::from_millis(300);

// ---- the control plane's key and its documents, as in `tests/shell.rs` ---------------------------------

struct ControlPlane(Es256Signer);

impl ControlPlane {
    fn new() -> Self {
        Self(Es256Signer::generate().expect("a key").1)
    }

    fn pin(&self) -> Pin {
        let jwk = self.0.public().jwk("");
        let mut key = Map::new();
        for name in ["kty", "crv", "x", "y"] {
            key.insert(name.to_owned(), jwk[name].clone());
        }
        Pin {
            key,
            owner: "cp_one".to_owned(),
        }
    }

    /// The document in two parts, and its head with the signature of this key.
    fn offer(&self, document: &Value) -> (Offer, Vec<Part>) {
        let bytes = serde_json::to_vec(document).expect("JSON");
        let (first, second) = bytes.split_at(bytes.len() / 2);
        let parts = [first, second].map(part_of);
        let head = json!({
            "gateway": document["gateway"],
            "kind": "policy",
            "parts": [parts[0].digest, parts[1].digest],
            "protocol": document["protocol"],
            "size": bytes.len(),
            "version": document["version"],
        });
        let head = serde_json::to_vec(&head).expect("JSON");
        let signature = self.0.sign(&head).expect("a signature").to_vec();
        let offer = Offer {
            head: Bytes(head),
            signature: Bytes(signature),
            next_signature: None,
        };
        (offer, parts.to_vec())
    }
}

fn part_of(bytes: &[u8]) -> Part {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut text = String::from("sha256:");
    for byte in digest.as_ref() {
        write!(text, "{byte:02x}").expect("a string takes it");
    }
    Part {
        digest: text,
        bytes: Bytes(bytes.to_vec()),
    }
}

fn document(version: u64) -> Value {
    json!({
        "protocol": 1,
        "gateway": "gtw_1",
        "version": version,
        "issuedAt": "2026-12-19T08:00:00Z",
        "staleAfter": "P7D",
        "refuseAfter": "P30D",
        "workspace": "wks_1",
        "owner": "cp_one",
        "apps": [{
            "id": "app_notes",
            "environment": "production",
            "host": "notes.example.com",
            "route": { "inner": "notes.inner.test" },
            "access": { "default": "invited", "publicRoutes": [], "roles": ["admin", "editor", "user"] },
            "grants": [],
        }],
        "people": [{ "id": "per_ada", "status": "active", "groups": ["admins"] }],
        "groups": [],
    })
}

fn settings(control: &ControlPlane) -> Settings {
    Settings {
        gateway: "gtw_1".to_owned(),
        workspace: "wks_1".to_owned(),
        pin: control.pin(),
        home: "apps.example.com".to_owned(),
        profile: Profile::Web,
        entry: Entry::default(),
        reach: Reach::Edge,
    }
}

fn vault() -> Vault {
    let line = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    Vault::read("gtw_1", &line).expect("a file of keys")
}

fn clock() -> Clock {
    Arc::new(|| NOW)
}

// ---- One, as far as the link sees it -------------------------------------------------------------------

/// What One saw and has to give.
#[derive(Default)]
struct Seen {
    /// The gateway's control key, as the installation gave it to One.
    key: Option<Es256PublicKey>,
    /// The newest document, by its version.
    offer: Option<(u64, Offer)>,
    parts: Vec<Part>,
    /// The policy is answered with what cannot be read.
    unreadable: bool,
    nonces: HashSet<String>,
    /// The method and target of each request that was proven.
    targets: Vec<String>,
    /// Why a request was not proven.
    refused: Vec<String>,
    reports: Vec<Value>,
}

struct One {
    address: SocketAddr,
    seen: Arc<Mutex<Seen>>,
}

impl One {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let address = listener.local_addr().expect("its address");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let shared = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let shared = Arc::clone(&shared);
                        async move { Ok::<_, Infallible>(answer(request, &shared).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self { address, seen }
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().expect("not poisoned")
    }

    fn knows(&self, key: &ControlKey) {
        self.seen().key = Some(Es256PublicKey::from_jwk(&key.jwk()).expect("a public key"));
    }

    fn offers(&self, control: &ControlPlane, version: u64) {
        let (offer, parts) = control.offer(&document(version));
        let mut seen = self.seen();
        seen.offer = Some((version, offer));
        seen.parts.extend(parts);
    }

    /// The first report that `check` takes.
    fn report(&self, check: impl Fn(&Value) -> bool) -> Option<Value> {
        self.seen()
            .reports
            .iter()
            .find(|report| check(report))
            .cloned()
    }

    fn asked(&self, target: &str) -> bool {
        self.seen().targets.iter().any(|seen| seen == target)
    }
}

fn reply(status: u16, body: Vec<u8>) -> Response<Full<bytes::Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(bytes::Bytes::from(body)))
        .expect("an answer")
}

async fn answer(request: Request<Incoming>, seen: &Mutex<Seen>) -> Response<Full<bytes::Bytes>> {
    let (head, body) = request.into_parts();
    let body = body.collect().await.expect("the body").to_bytes();
    let target = head
        .uri
        .path_and_query()
        .map(|target| target.as_str().to_owned())
        .unwrap_or_default();
    if let Err(why) = prove(&head, &target, &body, seen) {
        seen.lock().expect("not poisoned").refused.push(why);
        return reply(401, Vec::new());
    }
    if let Some(after) = target.strip_prefix(POLICY) {
        let after: u64 = after.parse().expect("a version");
        let newer = {
            let seen = seen.lock().expect("not poisoned");
            if seen.unreadable {
                return reply(200, b"{\"head\": 7".to_vec());
            }
            seen.offer.clone().filter(|(version, _)| *version > after)
        };
        let Some((_, offer)) = newer else {
            tokio::time::sleep(HOLD).await;
            return reply(204, Vec::new());
        };
        return reply(200, serde_json::to_vec(&offer).expect("JSON"));
    }
    if let Some(digest) = target.strip_prefix(PARTS) {
        let seen = seen.lock().expect("not poisoned");
        let part = seen.parts.iter().find(|part| part.digest == digest);
        return part.map_or_else(
            || reply(404, Vec::new()),
            |part| reply(200, part.bytes.0.clone()),
        );
    }
    if target == REPORT && head.method == hyper::Method::POST {
        let report = serde_json::from_slice(&body).expect("a report is JSON");
        seen.lock().expect("not poisoned").reports.push(report);
        return reply(204, Vec::new());
    }
    reply(404, Vec::new())
}

/// What One checks of every request (plan section 3, L1, L2).
fn prove(head: &Parts, target: &str, body: &[u8], seen: &Mutex<Seen>) -> Result<(), String> {
    let field = head
        .headers
        .get(LINK_FIELD)
        .and_then(|field| field.to_str().ok());
    let field = field.and_then(LinkField::read).ok_or("the field")?;
    let host = head
        .headers
        .get(hyper::header::HOST)
        .map(hyper::header::HeaderValue::as_bytes);
    if host != Some(b"one.example.com".as_slice()) {
        return Err(format!("the host {host:?}"));
    }
    if field.gateway != "gtw_1" {
        return Err("the gateway".to_owned());
    }
    if !link_fresh(field.time, NOW / 1000) {
        return Err("the time".to_owned());
    }
    let signed = LinkRequest {
        gateway: &field.gateway,
        key: &field.key,
        audience: AUDIENCE,
        method: head.method.as_str(),
        target,
        time: field.time,
        nonce: &field.nonce,
        body: &field.body,
    };
    let text = signed.text().ok_or("the text")?;
    let mut seen = seen.lock().expect("not poisoned");
    let key = seen.key.as_ref().ok_or("no key is known")?;
    if key.thumbprint() != field.key {
        return Err("the key".to_owned());
    }
    if !key.verifies(text.as_bytes(), &field.signature) {
        return Err("the signature".to_owned());
    }
    if !seen.nonces.insert(field.nonce) {
        return Err("a nonce seen before".to_owned());
    }
    // Form 2: the body last, against the hash that was signed.
    if link_body(body) != field.body {
        return Err("the body".to_owned());
    }
    seen.targets.push(format!("{} {target}", head.method));
    Ok(())
}

// ---- the gateway ---------------------------------------------------------------------------------------

/// A gateway after its first minute, with its link to `one`, which knows its control key.
async fn started(store: &Store, control: &ControlPlane, one: &One) -> (Arc<Shell>, Link) {
    let shell = Arc::new(Shell::new(settings(control), store.clone(), vault()));
    let rest = shell.event(Event::Timer, NOW, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    let link = LinkSettings {
        to: LinkTo::Port(one.address),
        audience: AUDIENCE.to_owned(),
        digest: Some("sha256:the-program".to_owned()),
        report_every: Duration::from_millis(200),
    };
    let link = Link::new(Arc::clone(&shell), "gtw_1".to_owned(), link, clock()).await;
    let link = link.expect("the link");
    one.knows(link.key());
    (shell, link)
}

/// Waits up to 15 seconds for `check`.
async fn until<T>(what: &str, check: impl Fn() -> Option<T>) -> T {
    for _ in 0..300 {
        if let Some(found) = check() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what}: not within 15 seconds");
}

fn number(report: &Value) -> u64 {
    report["number"].as_u64().expect("a number")
}

both!(
    a_policy_comes_over_the_link_and_is_reported,
    the_key_and_the_numbers_outlive_a_restart,
    an_answer_that_cannot_be_read_keeps_the_policy,
    a_refused_policy_is_reported_with_its_reason,
    the_gateway_and_ones_own_side_of_the_link_agree,
);

async fn a_policy_comes_over_the_link_and_is_reported(db: Db) {
    let control = ControlPlane::new();
    let one = One::start().await;
    one.offers(&control, 1);
    let (shell, link) = started(&db.store, &control, &one).await;
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    // A report the timer sends can fall between the store's write and the shell's note of the
    // decision; the one the decision wakes has both.
    let report = until("a report of version 1", || {
        one.report(|report| report["policy"]["stored"] == 1 && !report["policy"]["last"].is_null())
    })
    .await;
    assert_eq!(report["gateway"], "gtw_1", "{report}");
    assert_eq!(
        report["program"]["digest"], "sha256:the-program",
        "{report}"
    );
    assert_eq!(
        report["protocols"],
        json!({ "from": 1, "to": 1 }),
        "{report}"
    );
    assert_eq!(
        report["policy"]["last"]["policyTaken"]["version"], 1,
        "{report}"
    );
    // L1: the query is signed with the rest, and the next question asks for what is newer.
    let next = format!("GET {POLICY}1");
    until("a question after version 1", || {
        one.asked(&next).then_some(())
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    assert_eq!(shell.policy_version().await.expect("the store"), Some(1));
    {
        let seen = one.seen();
        assert!(seen.refused.is_empty(), "{:?}", seen.refused);
        assert!(
            seen.targets.contains(&format!("GET {POLICY}0")),
            "{:?}",
            seen.targets
        );
        let parts = seen
            .targets
            .iter()
            .filter(|target| target.starts_with(&format!("GET {PARTS}sha256:")));
        assert_eq!(parts.count(), 2, "{:?}", seen.targets);
        let numbers: Vec<u64> = seen.reports.iter().map(number).collect();
        assert!(
            numbers.windows(2).all(|pair| pair[0] < pair[1]),
            "{numbers:?}"
        );
    }
    db.done().await;
}

async fn the_key_and_the_numbers_outlive_a_restart(db: Db) {
    let control = ControlPlane::new();
    let one = One::start().await;
    let (_, link) = started(&db.store, &control, &one).await;
    let key = link.key().id.clone();
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    until("two reports", || {
        (one.seen().reports.len() >= 2).then_some(())
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    // A report the stop cut off may still reach One: it lands before the count.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = {
        let mut seen = one.seen();
        let before = seen.reports.iter().map(number).max().expect("reports");
        // From here One sees only what the new start sends.
        seen.reports.clear();
        before
    };

    let again = db.again().await;
    let (_, link) = started(&again, &control, &one).await;
    assert_eq!(link.key().id, key, "a new start signs with the key it made");
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    until("two reports after the new start", || {
        (one.seen().reports.len() >= 2).then_some(())
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    // Every number after the new start, the first one too, goes on from the old ones: numbers that
    // began again would start at 1.
    let first = one
        .seen()
        .reports
        .iter()
        .map(number)
        .min()
        .expect("reports");
    assert!(
        first > before,
        "the first number after the restart: {first}, before it: {before}"
    );
    {
        let seen = one.seen();
        assert!(seen.refused.is_empty(), "{:?}", seen.refused);
    }
    again.close().await;
    db.done().await;
}

async fn an_answer_that_cannot_be_read_keeps_the_policy(db: Db) {
    let control = ControlPlane::new();
    let one = One::start().await;
    one.offers(&control, 1);
    let (shell, link) = started(&db.store, &control, &one).await;
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    until("version 1 reported", || {
        one.report(|report| report["policy"]["stored"] == 1)
    })
    .await;
    one.seen().unreadable = true;
    let report = until("an unreadable answer counted", || {
        one.report(|report| report["link"]["unreadable"].as_u64() > Some(0))
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    assert_eq!(report["policy"]["stored"], 1, "{report}");
    assert_eq!(shell.policy_version().await.expect("the store"), Some(1));
    db.done().await;
}

async fn a_refused_policy_is_reported_with_its_reason(db: Db) {
    let control = ControlPlane::new();
    let one = One::start().await;
    // Signed by a key that is not the pinned one.
    one.offers(&ControlPlane::new(), 1);
    let (shell, link) = started(&db.store, &control, &one).await;
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    // As above: the report the refusal wakes has its count and the shell's note of it.
    let report = until("a refusal reported", || {
        one.report(|report| {
            report["policy"]["refused"]["count"].as_u64() > Some(0)
                && !report["policy"]["last"].is_null()
        })
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    assert_eq!(
        report["policy"]["refused"]["last"]["reason"], "signature",
        "{report}"
    );
    assert_eq!(
        report["policy"]["last"]["policyRefused"]["reason"], "signature",
        "{report}"
    );
    assert_eq!(report["policy"]["stored"], Value::Null, "{report}");
    assert_eq!(shell.policy_version().await.expect("the store"), None);
    db.done().await;
}

/// L3: the file of a store, which holds the sealed control key, is its owner's alone.
#[cfg(unix)]
#[tokio::test]
async fn a_store_file_is_its_owners_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = std::env::temp_dir().join(format!("ever-gateway-link-{}", common::fresh()));
    std::fs::create_dir_all(&folder).expect("a folder");
    let path = folder.join("gateway.db");
    let open = std::fs::Permissions::from_mode(0o644);
    std::fs::write(&path, b"").expect("an empty file");
    std::fs::set_permissions(&path, open.clone()).expect("a mode");
    // A journal left by an earlier run keeps its mode unless it is narrowed too.
    let journal = folder.join("gateway.db-wal");
    std::fs::write(&journal, b"").expect("an empty journal");
    std::fs::set_permissions(&journal, open).expect("a mode");
    ever_one_app_gateway_server::store::private_file(&path).expect("it narrows");
    let mode = |path: &std::path::Path| {
        let mode = std::fs::metadata(path)
            .expect("the file")
            .permissions()
            .mode();
        mode & 0o777
    };
    assert_eq!(mode(&journal), 0o600, "the journal");
    std::fs::remove_file(&journal).expect("the empty journal goes");
    let store = Store::file(&path).await.expect("the store opens");
    let shell = Shell::new(settings(&ControlPlane::new()), store.clone(), vault());
    let (key, _) = shell.control(NOW).await.expect("a control key");
    let (again, _) = shell.control(NOW + 1).await.expect("the control key");
    assert_eq!(again, key, "one key, made once");
    store.close().await;
    assert_eq!(mode(&path), 0o600, "the store");
    std::fs::remove_dir_all(&folder).expect("the folder goes");
}

// ---- One's own side of the link -------------------------------------------------------------------------

/// What answers behind One's router in [`the_gateway_and_ones_own_side_of_the_link_agree`]: the
/// gateway's key once it made one, the newest document and its parts, and the reports, as the
/// `app-gateway` plugin will.
#[derive(Default)]
struct Answering {
    key: Mutex<Option<(String, Map<String, Value>)>>,
    offer: Mutex<Option<(u64, Value)>>,
    parts: Mutex<Vec<Part>>,
    reports: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl ever_one_app_gateway_api::GatewayControl for Answering {
    async fn key(
        &self,
        gateway: &str,
        key: &str,
    ) -> Result<Option<Map<String, Value>>, ever_one_core::OneError> {
        let known = self.key.lock().expect("not poisoned").clone();
        Ok(known
            .filter(|(id, _)| gateway == "gtw_1" && id == key)
            .map(|(_, jwk)| jwk))
    }

    async fn newer(
        &self,
        _gateway: &str,
        after: u64,
        hold: Duration,
    ) -> Result<Option<Value>, ever_one_core::OneError> {
        let offer = self.offer.lock().expect("not poisoned").clone();
        if let Some((_, offer)) = offer.filter(|(version, _)| *version > after) {
            return Ok(Some(offer));
        }
        tokio::time::sleep(hold).await;
        Ok(None)
    }

    async fn part(
        &self,
        _gateway: &str,
        digest: &str,
    ) -> Result<Option<Vec<u8>>, ever_one_core::OneError> {
        let parts = self.parts.lock().expect("not poisoned");
        let part = parts.iter().find(|part| part.digest == digest);
        Ok(part.map(|part| part.bytes.0.clone()))
    }

    async fn report(
        &self,
        _gateway: &str,
        number: u64,
        report: &Value,
    ) -> Result<ever_one_app_gateway_api::Reported, ever_one_core::OneError> {
        let mut reports = self.reports.lock().expect("not poisoned");
        if reports.iter().any(|seen| seen["number"] == number) {
            return Ok(ever_one_app_gateway_api::Reported::Seen);
        }
        reports.push(report.clone());
        Ok(ever_one_app_gateway_api::Reported::Taken)
    }
}

/// The gateway's link against One's router, nested where the plugin nests it, on a port of this
/// computer. One was set up with its origin written otherwise (`https://One.Example.com:443`) than
/// the gateway was installed with it: both write it the same way. The gateway takes its policy
/// through it and reports it, and nothing it sends is refused.
async fn the_gateway_and_ones_own_side_of_the_link_agree(db: Db) {
    let control = ControlPlane::new();
    let answering = Arc::new(Answering::default());
    let (offer, parts) = control.offer(&document(1));
    *answering.offer.lock().expect("not poisoned") =
        Some((1, serde_json::to_value(&offer).expect("JSON")));
    assert!(!parts.is_empty(), "the document comes in parts");
    *answering.parts.lock().expect("not poisoned") = parts;
    let controls = ever_one_app_gateway_api::GatewayControls::new();
    let shared: Arc<dyn ever_one_app_gateway_api::GatewayControl> = answering.clone();
    controls.install(shared).expect("the slot takes it");
    let api = ever_one_app_gateway_link::LinkApi::new(controls, "https://One.Example.com:443")
        .expect("an origin")
        .with_clock(Arc::new(|| NOW / 1000))
        .with_hold(HOLD);
    // Every answer of One's router, by path: nothing may be refused on the way,
    // and the parts go through it too.
    let answered: Arc<Mutex<Vec<(String, u16)>>> = Arc::default();
    let noted = Arc::clone(&answered);
    let router = axum::Router::new()
        .nest("/v1/app-gateway/link", api.router())
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let noted = Arc::clone(&noted);
                async move {
                    let path = request.uri().path().to_owned();
                    let answer = next.run(request).await;
                    let status = answer.status().as_u16();
                    noted.lock().expect("not poisoned").push((path, status));
                    answer
                }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("its address");
    let one = tokio::spawn(async move { axum::serve(listener, router).await });

    let shell = Arc::new(Shell::new(settings(&control), db.store.clone(), vault()));
    let rest = shell.event(Event::Timer, NOW, &mut Nothing).await;
    assert!(matches!(rest, Ok(Decision::Rest)), "{rest:?}");
    let link = LinkSettings {
        to: LinkTo::Port(address),
        audience: AUDIENCE.to_owned(),
        digest: Some("sha256:the-program".to_owned()),
        report_every: Duration::from_millis(200),
    };
    let link = Link::new(Arc::clone(&shell), "gtw_1".to_owned(), link, clock()).await;
    let link = link.expect("the link");
    let Value::Object(jwk) = link.key().jwk() else {
        panic!("a JWK is an object")
    };
    *answering.key.lock().expect("not poisoned") = Some((link.key().id.clone(), jwk));
    let stop = CancellationToken::new();
    let running = tokio::spawn(link.run(stop.clone()));
    let report = until("a report of version 1 at One", || {
        let reports = answering.reports.lock().expect("not poisoned");
        let taken = reports
            .iter()
            .find(|report| report["policy"]["stored"] == 1 && !report["policy"]["last"].is_null());
        taken.cloned()
    })
    .await;
    stop.cancel();
    running.await.expect("the link ends");
    one.abort();
    assert_eq!(report["gateway"], "gtw_1", "{report}");
    assert_eq!(shell.policy_version().await.expect("the store"), Some(1));
    let answered = answered.lock().expect("not poisoned").clone();
    assert!(
        answered.iter().all(|(_, status)| *status < 400),
        "nothing is refused: {answered:?}"
    );
    for (path, status) in [("/policy", 200), ("/parts/", 200), ("/report", 204)] {
        assert!(
            answered
                .iter()
                .any(|(at, answer)| at.contains(path) && *answer == status),
            "{path} {status}: {answered:?}"
        );
    }
    db.done().await;
}
