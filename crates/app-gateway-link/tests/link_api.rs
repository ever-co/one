//! One's side of the link (spec 088, plan section 3, L1 to L6), with the contract's fake behind the
//! slot. A gateway with its key gets its policy, its parts and its reports in. Every request that fails a
//! check gets the same plain 401: a nonce used again, a time outside the window at either end, another
//! audience or `Host`, an unknown key or another gateway's, a query or a body changed after signing, a
//! report number seen before, a question with a body, a report too long, a body that does not come. The
//! body is read only once the signature over its hash and the nonce hold (form 2). One's log names the
//! check and no value of the request; once the key is found, it names the gateway.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "this is a test; a failed step ends it, and the list of failed checks is one case each"
)]

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Request, StatusCode, header};
use ever_one_app_gateway_api::fake::FakeGateway;
use ever_one_app_gateway_api::{GatewayControl, GatewayControls, Reported};
use ever_one_app_gateway_core::{
    LINK_AHEAD_S, LINK_FIELD, LINK_HOLD_S, LINK_VALID_S, LinkField, LinkRequest, link_body,
    link_nonce,
};
use ever_one_app_gateway_link::{BODY_MOST, Clock, LinkApi, NONCES_PER_GATEWAY, Nonces, Refused};
use ever_one_core::OneError;
use ever_one_crypto::es256::Es256Signer;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

const NOW: u64 = 1_797_667_200;
const AUDIENCE: &str = "https://one.example.com";
const HOST: &str = "one.example.com";
const BASE: &str = "/v1/app-gateway/link";

/// A gateway with its control key.
struct Gateway {
    id: &'static str,
    signer: Es256Signer,
    key: String,
}

impl Gateway {
    fn new(id: &'static str) -> Self {
        let signer = Es256Signer::generate().expect("a key").1;
        let key = signer.public().thumbprint();
        Self { id, signer, key }
    }

    fn jwk(&self) -> Map<String, Value> {
        let Value::Object(jwk) = self.signer.public().jwk(&self.key) else {
            panic!("a JWK is an object")
        };
        jwk
    }
}

/// What a gateway signs: by default what it sends. A test changes one value on one side.
#[derive(Clone)]
struct Ask {
    method: &'static str,
    target: String,
    body: Vec<u8>,
    time: u64,
    nonce: u8,
    audience: &'static str,
    host: &'static str,
}

impl Ask {
    fn get(target: &str, nonce: u8) -> Self {
        Self {
            method: "GET",
            target: format!("{BASE}/{target}"),
            body: Vec::new(),
            time: NOW,
            nonce,
            audience: AUDIENCE,
            host: HOST,
        }
    }

    fn report(report: &Value, nonce: u8) -> Self {
        Self {
            method: "POST",
            body: serde_json::to_vec(report).expect("JSON"),
            ..Self::get("report", nonce)
        }
    }

    /// The field `ever-link` of `gateway` over this request.
    fn field(&self, gateway: &Gateway) -> String {
        let nonce = link_nonce(&[self.nonce; 16]);
        let body = link_body(&self.body);
        let signed = LinkRequest {
            gateway: gateway.id,
            key: &gateway.key,
            audience: self.audience,
            method: self.method,
            target: &self.target,
            time: self.time,
            nonce: &nonce,
            body: &body,
        };
        let text = signed.text().expect("a text that can be signed");
        let signature = gateway.signer.sign(text.as_bytes()).expect("a signature");
        let field = LinkField {
            gateway: gateway.id.to_owned(),
            key: gateway.key.clone(),
            time: self.time,
            nonce,
            body,
            signature: signature.to_vec(),
        };
        field.value()
    }

    /// The request as it goes, with `field`.
    fn request(&self, field: &str) -> Request<Body> {
        Request::builder()
            .method(self.method)
            .uri(&self.target)
            .header(header::HOST, self.host)
            .header(LINK_FIELD, field)
            .body(Body::from(self.body.clone()))
            .expect("a request")
    }
}

/// An answer: its status, the names of its header fields, its body.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    status: StatusCode,
    fields: Vec<String>,
    body: Vec<u8>,
}

async fn send(one: &Router, request: Request<Body>) -> Answer {
    let answer = one.clone().oneshot(request).await.expect("an answer");
    let status = answer.status();
    let fields = answer
        .headers()
        .keys()
        .map(|name| name.as_str().to_owned())
        .collect();
    let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
    let body = body.expect("the body").to_vec();
    Answer {
        status,
        fields,
        body,
    }
}

/// One, its link nested where the plugin nests it, with `control` behind the slot.
fn one(control: Arc<dyn GatewayControl>, hold: Duration) -> Router {
    let controls = GatewayControls::new();
    controls.install(control).expect("the slot takes it");
    let clock: Clock = Arc::new(|| NOW);
    let api = LinkApi::new(controls, AUDIENCE).expect("an origin");
    let api = api.with_clock(clock).with_hold(hold);
    Router::new().nest(BASE, api.with_body_wait(BODY_WAIT).router())
}

/// How long these tests wait for a body that does not come.
const BODY_WAIT: Duration = Duration::from_millis(200);

/// A digest of the documents' form; the fake does not check it against the bytes.
fn digest(byte: u8) -> String {
    let hex = format!("{byte:02x}");
    format!("sha256:{}", hex.repeat(32))
}

/// What One's log wrote while a test ran.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn text(&self) -> String {
        let log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&log).into_owned()
    }
}

#[tokio::test]
async fn a_gateway_with_its_key_gets_its_policy_its_parts_and_its_reports_in() {
    let gateway = Gateway::new("gtw_1");
    let fake = FakeGateway::new();
    fake.give_control_key(gateway.id, &gateway.key, gateway.jwk());
    let offer = json!({ "head": "aGVhZA", "signature": "c2lnbmVk" });
    fake.offer(
        gateway.id,
        3,
        offer.clone(),
        &[(digest(1), b"first".to_vec())],
    );
    let one = one(Arc::new(fake.clone()), Duration::from_secs(LINK_HOLD_S));

    let ask = Ask::get("policy?after=2", 1);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::OK, "{answer:?}");
    let taken: Value = serde_json::from_slice(&answer.body).expect("JSON");
    assert_eq!(taken, offer);

    // Nothing newer: the fake answers at once, so One says so at once.
    let ask = Ask::get("policy?after=3", 2);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{answer:?}");

    let ask = Ask::get(&format!("parts/{}", digest(1)), 3);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::OK, "{answer:?}");
    assert_eq!(answer.body, b"first");
    for (missing, nonce) in [(digest(2), 4), ("sha256:..".to_owned(), 5)] {
        let ask = Ask::get(&format!("parts/{missing}"), nonce);
        let answer = send(&one, ask.request(&ask.field(&gateway))).await;
        assert_eq!(
            answer.status,
            StatusCode::NOT_FOUND,
            "{missing}: {answer:?}"
        );
    }

    // The edges of the window still count: 60 seconds back, 10 ahead.
    for (time, nonce) in [(NOW - LINK_VALID_S, 6), (NOW + LINK_AHEAD_S, 7)] {
        let ask = Ask {
            time,
            ..Ask::get("policy?after=3", nonce)
        };
        let answer = send(&one, ask.request(&ask.field(&gateway))).await;
        assert_eq!(answer.status, StatusCode::NO_CONTENT, "{time}: {answer:?}");
    }

    let report = json!({ "gateway": gateway.id, "number": 1, "policy": { "stored": 3 } });
    let ask = Ask::report(&report, 8);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{answer:?}");
    // Numbers count by their value: an earlier one that comes later is new.
    let earlier = json!({ "gateway": gateway.id, "number": 0 });
    let ask = Ask::report(&earlier, 9);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{answer:?}");
    let reports = fake.link_reports();
    let numbers: Vec<u64> = reports.iter().map(|(_, number, _)| *number).collect();
    assert_eq!(numbers, [0, 1]);
    assert_eq!(reports[1].2, report);
}

/// Each failed check is answered alike, and the log names only the check.
#[tokio::test]
async fn every_failed_check_is_the_same_plain_401() {
    let log = Log::default();
    let writer = log.clone();
    let logger = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let _logged = tracing::subscriber::set_default(logger);

    let gateway = Gateway::new("gtw_1");
    let other = Gateway::new("gtw_2");
    let stranger = Gateway::new("gtw_9");
    let fake = FakeGateway::new();
    fake.give_control_key(gateway.id, &gateway.key, gateway.jwk());
    fake.give_control_key(other.id, &other.key, other.jwk());
    let one = one(Arc::new(fake.clone()), Duration::from_secs(LINK_HOLD_S));
    let first = json!({ "gateway": gateway.id, "number": 1 });
    let ask = Ask::report(&first, 1);
    let field = ask.field(&gateway);
    let taken = send(&one, ask.request(&field)).await;
    assert_eq!(taken.status, StatusCode::NO_CONTENT, "{taken:?}");

    let mut fields_sent = vec![field.clone()];
    let mut cases: Vec<(&str, Refused, Request<Body>)> = Vec::new();
    // The same request again: its nonce was taken.
    cases.push(("a nonce used again", Refused::Nonce, ask.request(&field)));
    for (why, time) in [("61 seconds old", NOW - 61), ("11 seconds ahead", NOW + 11)] {
        let ask = Ask {
            time,
            ..Ask::get("policy?after=0", 2 + u8::from(time > NOW))
        };
        let field = ask.field(&gateway);
        fields_sent.push(field.clone());
        cases.push((why, Refused::Time, ask.request(&field)));
    }
    // Signed for another control plane: One makes the text with its own audience.
    let ask = Ask {
        audience: "https://other.example.com",
        ..Ask::get("policy?after=0", 4)
    };
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    cases.push(("another audience", Refused::Signature, ask.request(&field)));
    let ask = Ask {
        host: "other.example.com",
        ..Ask::get("policy?after=0", 5)
    };
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    cases.push(("another Host", Refused::Host, ask.request(&field)));
    // A key the installation never gave, and a key that is another gateway's.
    let ask = Ask::get("policy?after=0", 6);
    let field = ask.field(&stranger);
    fields_sent.push(field.clone());
    cases.push(("an unknown key", Refused::Key, ask.request(&field)));
    let ask = Ask::get("policy?after=0", 7);
    let field = ask.field(&other);
    let field = field.replacen("gateway=gtw_2", "gateway=gtw_1", 1);
    fields_sent.push(field.clone());
    cases.push(("another gateway's key", Refused::Key, ask.request(&field)));
    // Changed after signing: the query, and the body.
    let ask = Ask::get("policy?after=1", 8);
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    let changed = Ask {
        target: format!("{BASE}/policy?after=0"),
        ..ask
    };
    cases.push((
        "a query changed",
        Refused::Signature,
        changed.request(&field),
    ));
    let ask = Ask::report(&json!({ "gateway": gateway.id, "number": 2 }), 9);
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    let changed = Ask {
        body: serde_json::to_vec(&json!({ "gateway": gateway.id, "number": 3 })).expect("JSON"),
        ..ask
    };
    cases.push(("a body changed", Refused::Body, changed.request(&field)));
    // A field that claims another body than the one signed: the signature fails, the body stays unread.
    let ask = Ask::report(&json!({ "gateway": gateway.id, "number": 4 }), 16);
    let field = ask.field(&gateway);
    let claimed = format!("body={}", link_body(b"{}"));
    let field = field.replacen(&format!("body={}", link_body(&ask.body)), &claimed, 1);
    fields_sent.push(field.clone());
    let mut unread = ask.request(&field);
    *unread.body_mut() = never_read();
    cases.push(("another body's hash", Refused::Signature, unread));
    // The same request again behind a long body: the nonce was taken, the body stays unread.
    let ask = Ask::report(&first, 1);
    let mut unread = ask.request(&ask.field(&gateway));
    *unread.body_mut() = never_read();
    let length = HeaderValue::from(2 * BODY_MOST);
    unread.headers_mut().insert(header::CONTENT_LENGTH, length);
    cases.push((
        "a long body behind a nonce used again",
        Refused::Nonce,
        unread,
    ));
    // A signed report whose body does not come: refused after the wait, not held.
    let ask = Ask::report(&json!({ "gateway": gateway.id, "number": 5 }), 17);
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    let mut stalled = ask.request(&field);
    *stalled.body_mut() =
        Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
    cases.push(("a body that does not come", Refused::Body, stalled));
    // A new request with a number taken before.
    let ask = Ask::report(&first, 10);
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    cases.push((
        "a report number seen before",
        Refused::Number,
        ask.request(&field),
    ));
    // No field at all.
    let ask = Ask::get("policy?after=0", 11);
    let mut bare = ask.request("");
    bare.headers_mut().remove(LINK_FIELD);
    cases.push(("no field", Refused::Field, bare));
    // A question has no body, even a signed one.
    let ask = Ask {
        body: b"x".to_vec(),
        ..Ask::get("policy?after=0", 12)
    };
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    cases.push(("a question with a body", Refused::Body, ask.request(&field)));
    let ask = Ask {
        body: vec![b' '; BODY_MOST + 1],
        ..Ask::report(&first, 13)
    };
    let field = ask.field(&gateway);
    fields_sent.push(field.clone());
    cases.push(("a report too long", Refused::Body, ask.request(&field)));
    // Two megabytes behind a field that is no field: refused before a byte of the body is read.
    let ask = Ask::report(&first, 14);
    let mut unread = ask.request("gateway=gtw_1, key=, time=0");
    *unread.body_mut() = never_read();
    let length = HeaderValue::from(2 * BODY_MOST);
    unread.headers_mut().insert(header::CONTENT_LENGTH, length);
    cases.push(("a long report with no field", Refused::Field, unread));
    // And behind a good field of a key One never got: the body waits for the key too.
    let ask = Ask::report(&first, 15);
    let field = ask.field(&stranger);
    fields_sent.push(field.clone());
    let mut unread = ask.request(&field);
    *unread.body_mut() = never_read();
    let length = HeaderValue::from(2 * BODY_MOST);
    unread.headers_mut().insert(header::CONTENT_LENGTH, length);
    cases.push(("a long report of an unknown key", Refused::Key, unread));

    let mut answers = Vec::new();
    for (why, reason, request) in cases {
        let before = log.text().len();
        let answer = send(&one, request).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{why}: {answer:?}");
        assert!(answer.body.is_empty(), "{why}: {answer:?}");
        let said = log.text().split_off(before);
        assert!(
            said.contains("a request of a gateway is refused"),
            "{why}: {said}"
        );
        let word = format!("reason=\"{}\"", reason.word());
        assert!(said.contains(&word), "{why}: {said}");
        // Once the key is found the log names the gateway, whose id One gave it; before, nothing
        // of the request.
        let named = said.contains("gateway=\"gtw_1\"");
        let after_the_key = !matches!(
            reason,
            Refused::Field | Refused::Host | Refused::Time | Refused::Key
        );
        assert_eq!(named, after_the_key, "{why}: {said}");
        answers.push(answer);
    }
    // One answer for all of them, field for field.
    for answer in &answers {
        assert_eq!(answer, &answers[0]);
    }
    assert!(
        !answers[0]
            .fields
            .iter()
            .any(|name| name == "www-authenticate")
    );
    // The log has the checks' words, and nothing a request carried.
    let said = log.text();
    for value in [
        gateway.key.as_str(),
        other.key.as_str(),
        stranger.key.as_str(),
        "gtw_2",
        "gtw_9",
    ] {
        assert!(!said.contains(value), "{value} in the log: {said}");
    }
    for field in &fields_sent {
        let nonce = field
            .split(", ")
            .find_map(|part| part.strip_prefix("nonce="));
        let signature = field
            .split(", ")
            .find_map(|part| part.strip_prefix("signature="));
        for value in [nonce, signature].into_iter().flatten() {
            assert!(!said.contains(value), "{value} in the log: {said}");
        }
    }
    assert_eq!(fake.link_reports().len(), 1, "nothing refused was taken in");
}

/// A body that ends the test if anything reads it.
fn never_read() -> Body {
    let read = futures_util::stream::poll_fn(|_| -> Poll<Option<Result<Bytes, std::io::Error>>> {
        panic!("the body was read")
    });
    Body::from_stream(read)
}

/// What answers, and never comes back with a newer document.
struct Silent(Map<String, Value>);

#[async_trait]
impl GatewayControl for Silent {
    async fn key(
        &self,
        _gateway: &str,
        _key: &str,
    ) -> Result<Option<Map<String, Value>>, OneError> {
        Ok(Some(self.0.clone()))
    }

    async fn newer(
        &self,
        _gateway: &str,
        _after: u64,
        _hold: Duration,
    ) -> Result<Option<Value>, OneError> {
        std::future::pending().await
    }

    async fn part(&self, _gateway: &str, _digest: &str) -> Result<Option<Vec<u8>>, OneError> {
        Ok(None)
    }

    async fn report(
        &self,
        _gateway: &str,
        _number: u64,
        _report: &Value,
    ) -> Result<Reported, OneError> {
        Ok(Reported::Taken)
    }
}

/// L5: One holds the question for the gateways' own number, and ends it with 204 even when what answers
/// overstays.
#[tokio::test]
async fn the_hold_is_the_gateways_number_and_ends_in_204() {
    let api = LinkApi::new(GatewayControls::new(), AUDIENCE).expect("an origin");
    assert_eq!(api.hold(), Duration::from_secs(LINK_HOLD_S));
    let gateway = Gateway::new("gtw_1");
    let hold = Duration::from_millis(300);
    let one = one(Arc::new(Silent(gateway.jwk())), hold);
    let began = Instant::now();
    let ask = Ask::get("policy?after=0", 1);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT, "{answer:?}");
    assert!(began.elapsed() >= hold, "{:?}", began.elapsed());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
}

/// Without the `app-gateway` plugin nothing answers: 503, and the gateway asks again later.
#[tokio::test]
async fn without_the_plugin_the_link_is_away() {
    let gateway = Gateway::new("gtw_1");
    let clock: Clock = Arc::new(|| NOW);
    let api = LinkApi::new(GatewayControls::new(), AUDIENCE).expect("an origin");
    let one = Router::new().nest(BASE, api.with_clock(clock).router());
    let ask = Ask::get("policy?after=0", 1);
    let answer = send(&one, ask.request(&ask.field(&gateway))).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE, "{answer:?}");
    assert_eq!(answer.body, [] as [u8; 0]);
}

#[test]
fn an_audience_is_an_origin() {
    for not_one in [
        "one.example.com",
        "https://one.example.com/v1",
        "ftp://one.example.com",
    ] {
        assert!(
            LinkApi::new(GatewayControls::new(), not_one).is_none(),
            "{not_one}"
        );
    }
}

/// L2: a nonce counts once within 70 seconds, per gateway, and a gateway has at most so many at a time.
#[test]
fn nonces_are_kept_per_gateway_for_the_window_and_bounded() {
    let nonces = Nonces::default();
    nonces.take("gtw_1", "n0", NOW).expect("new");
    assert_eq!(nonces.take("gtw_1", "n0", NOW + 70), Err(Refused::Nonce));
    nonces
        .take("gtw_2", "n0", NOW)
        .expect("another gateway's own");
    for count in 1..NONCES_PER_GATEWAY {
        nonces
            .take("gtw_1", &format!("n{count}"), NOW)
            .expect("room");
    }
    assert_eq!(nonces.take("gtw_1", "full", NOW), Err(Refused::Nonces));
    nonces
        .take("gtw_2", "n1", NOW)
        .expect("the bound is per gateway");
    // Past the window the old ones end, and there is room again.
    nonces
        .take("gtw_1", "later", NOW + 71)
        .expect("the old ones ended");
    nonces
        .take("gtw_1", "n0", NOW + 72)
        .expect("an ended nonce is no repeat");
}
