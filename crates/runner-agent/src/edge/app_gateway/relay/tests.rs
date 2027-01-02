//! The relay against a small One that writes down what reached it: only the link goes on, with
//! nothing of the agent's or of the gateway's beyond the field, and only status, kind and body come
//! back.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::{Request, Response, StatusCode};

use super::{Relay, on_the_link, serve, serve_connection};

/// What reached One: the method, the target, the names and values of the fields, the body.
type Seen = Arc<Mutex<Vec<(String, String, Vec<(String, String)>, Vec<u8>)>>>;

/// A small One on a port of this computer, answering every request with JSON and two fields that
/// must not come back.
async fn one() -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen: Seen = Arc::default();
    let writes = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let writes = writes.clone();
            tokio::spawn(async move {
                let service =
                    hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                        let writes = writes.clone();
                        async move {
                            let method = request.method().to_string();
                            let target = request.uri().to_string();
                            let fields = request
                                .headers()
                                .iter()
                                .map(|(name, value)| {
                                    let value = value.to_str().unwrap_or_default().to_owned();
                                    (name.as_str().to_owned(), value)
                                })
                                .collect();
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            writes.lock().unwrap_or_else(PoisonError::into_inner).push((
                                method,
                                target,
                                fields,
                                body.to_vec(),
                            ));
                            let answer = Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("set-cookie", "one=1")
                                .header("x-one", "inside")
                                .body(Full::new(Bytes::from_static(b"{\"head\":\"aGVhZA\"}")))
                                .unwrap();
                            Ok::<_, Infallible>(answer)
                        }
                    });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (format!("http://{address}"), seen)
}

fn ask(method: &str, target: &str, body: &'static [u8]) -> Request<Full<Bytes>> {
    Request::builder()
        .method(method)
        .uri(target)
        .header("host", "evil.example.com")
        .header(
            "ever-link",
            "gateway=gtw_1, key=k, time=1, nonce=n, signature=s",
        )
        .header("content-type", "application/json")
        .header("authorization", "Bearer agent-token")
        .header("cookie", "ever_gate=1")
        .header("x-forwarded-for", "10.0.0.1")
        .header("x-ever-account", "acc_1")
        .body(Full::new(Bytes::from_static(body)))
        .unwrap()
}

#[tokio::test]
async fn only_the_link_goes_on_with_its_field_and_only_its_answer_comes_back() {
    let (address, seen) = one().await;
    let relay = Relay::new(&address).unwrap();
    assert_eq!(relay.audience(), address);
    let answer = relay
        .answer(ask(
            "POST",
            "/v1/app-gateway/link/report",
            b"{\"number\":1}",
        ))
        .await;
    assert_eq!(answer.status(), StatusCode::OK);
    let names: Vec<&str> = answer
        .headers()
        .keys()
        .map(hyper::header::HeaderName::as_str)
        .collect();
    assert_eq!(names, ["content-type"], "only the kind comes back");
    let body = answer.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"{\"head\":\"aGVhZA\"}");

    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let [(method, target, fields, body)] = seen.as_slice() else {
        panic!("one request reached One: {seen:?}")
    };
    assert_eq!(method, "POST");
    assert_eq!(target, "/v1/app-gateway/link/report");
    assert_eq!(body, b"{\"number\":1}");
    let field = |name: &str| {
        fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(
        field("ever-link"),
        Some("gateway=gtw_1, key=k, time=1, nonce=n, signature=s")
    );
    assert_eq!(field("content-type"), Some("application/json"));
    assert_eq!(field("content-length"), Some("12"));
    // `Host` is One's, the audience; nothing of the agent's or the gateway's goes with it.
    assert_eq!(field("host"), address.strip_prefix("http://"));
    for (name, _) in fields {
        assert!(
            [
                "ever-link",
                "content-type",
                "content-length",
                "host",
                "accept"
            ]
            .contains(&name.as_str()),
            "{name} went on to One"
        );
    }
}

#[tokio::test]
async fn anything_but_the_link_is_answered_here_and_never_sent() {
    let (address, seen) = one().await;
    let relay = Relay::new(&address).unwrap();
    for (method, target) in [
        ("GET", "/v1/workspaces"),
        ("GET", "/v1/app-gateway/linked/policy"),
        ("GET", "/v1/app-gateway/link/"),
        ("GET", "/v1/app-gateway/link/../../workspaces"),
        ("GET", "/v1/app-gateway/link/%2e%2e/workspaces"),
        ("GET", "/v1/app-gateway/link//policy"),
        ("GET", "/v1/app-gateway/link/policy?after=1&next=%2F"),
        ("PUT", "/v1/app-gateway/link/report"),
        ("DELETE", "/v1/app-gateway/link/report"),
    ] {
        let answer = relay.answer(ask(method, target, b"")).await;
        assert_eq!(answer.status(), StatusCode::NOT_FOUND, "{method} {target}");
        assert!(answer.headers().is_empty(), "{method} {target}");
    }
    assert!(
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "nothing reached One"
    );
}

#[tokio::test]
async fn a_body_over_the_limit_is_not_sent() {
    let (address, seen) = one().await;
    let relay = Relay::new(&address).unwrap();
    let big = Box::leak(vec![b' '; super::REQUEST_MOST + 1].into_boxed_slice());
    let answer = relay
        .answer(ask("POST", "/v1/app-gateway/link/report", big))
        .await;
    assert_eq!(answer.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        *seen.lock().unwrap_or_else(PoisonError::into_inner),
        [] as [(String, String, Vec<(String, String)>, Vec<u8>); 0]
    );
}

#[tokio::test]
async fn one_that_does_not_answer_is_a_bad_gateway() {
    // A port bound and never listened on, kept for the whole test: a connection is refused, and no
    // other program can take the port in between.
    let kept = tokio::net::TcpSocket::new_v4().unwrap();
    kept.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = kept.local_addr().unwrap().port();
    let relay = Relay::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let answer = relay
        .answer(ask("GET", "/v1/app-gateway/link/policy?after=0", b""))
        .await;
    assert_eq!(answer.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn the_gateway_asks_over_the_socket() {
    let (address, seen) = one().await;
    let relay = Arc::new(Relay::new(&address).unwrap());
    let (near, far) = tokio::io::duplex(64 * 1024);
    tokio::spawn(serve_connection(far, relay));
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(near))
            .await
            .unwrap();
    tokio::spawn(connection);
    let answer = sender
        .send_request(ask("GET", "/v1/app-gateway/link/policy?after=3", b""))
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, "/v1/app-gateway/link/policy?after=3");
}

/// At most [`super::RELAY_IN_FLIGHT`] requests are carried at once (each may wait 75 s for One);
/// one more is answered here at once.
#[tokio::test]
async fn more_requests_at_once_than_its_places_are_answered_here() {
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", silent.local_addr().unwrap());
    // A One that takes connections and never answers.
    let held = tokio::spawn(async move {
        let mut kept = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            kept.push(stream);
        }
    });
    let relay = Arc::new(Relay::new(&address).unwrap());
    let waiting: Vec<_> = (0..super::RELAY_IN_FLIGHT)
        .map(|_| {
            let relay = relay.clone();
            tokio::spawn(async move {
                relay
                    .answer(ask("GET", "/v1/app-gateway/link/policy?after=0", b""))
                    .await
            })
        })
        .collect();
    while relay.room.available_permits() > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let answer = relay
        .answer(ask("GET", "/v1/app-gateway/link/policy?after=0", b""))
        .await;
    assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE);
    for one in waiting {
        one.abort();
    }
    held.abort();
}

#[test]
fn one_is_an_origin_and_the_link_a_plain_path() {
    for not_one in [
        "one.example.com",
        "ftp://one.example.com",
        "https://one.example.com/v1",
        "https://ada@one.example.com",
        "https://one.example.com/?x=1",
        // Plain http only on this computer (L6).
        "http://one.example.com",
        "http://10.0.0.5:8080",
    ] {
        assert!(Relay::new(not_one).is_err(), "{not_one}");
    }
    for here in [
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
    ] {
        assert!(Relay::new(here).is_ok(), "{here}");
    }
    let relay = Relay::new("https://one.example.com").unwrap();
    assert_eq!(relay.audience(), "https://one.example.com");
    assert!(on_the_link("/v1/app-gateway/link/policy?after=12"));
    assert!(on_the_link(&format!(
        "/v1/app-gateway/link/parts/sha256:{}",
        "0a".repeat(32)
    )));
    assert!(!on_the_link("/v1/app-gateway/link/a/./b"));
}

/// A body that never comes.
struct Stalled;

impl hyper::body::Body for Stalled {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        std::task::Poll::Pending
    }
}

/// A body that does not come is answered 408 after its wait and holds no
/// place meanwhile: more of them than the places leave room for a request that comes whole.
#[tokio::test]
async fn a_body_that_does_not_come_takes_no_place_and_ends() {
    let (address, seen) = one().await;
    let wait = Duration::from_millis(300);
    let relay = Arc::new(
        Relay::new(&address)
            .unwrap()
            .with_waits(Duration::from_secs(5), wait),
    );
    let stalled: Vec<_> = (0..=super::RELAY_IN_FLIGHT)
        .map(|_| {
            let relay = relay.clone();
            tokio::spawn(async move {
                let request = Request::builder()
                    .method("POST")
                    .uri("/v1/app-gateway/link/report")
                    .header("content-length", "100")
                    .body(Stalled)
                    .unwrap();
                relay.answer(request).await.status()
            })
        })
        .collect();
    // Each of them waits for its body by now.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let answer = relay
        .answer(ask("GET", "/v1/app-gateway/link/policy?after=0", b""))
        .await;
    assert_eq!(answer.status(), StatusCode::OK, "a place was free");
    assert_eq!(relay.room.available_permits(), super::RELAY_IN_FLIGHT);
    for one in stalled {
        let status = tokio::time::timeout(Duration::from_secs(5), one)
            .await
            .expect("ended after the wait")
            .unwrap();
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    }
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(seen.len(), 1, "only the whole request reached One");
}

/// A head that does not come ends its connection after its wait.
#[tokio::test]
async fn a_head_that_does_not_come_ends_its_connection() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (address, _) = one().await;
    let relay = Arc::new(
        Relay::new(&address)
            .unwrap()
            .with_waits(Duration::from_millis(300), Duration::from_secs(5)),
    );
    let (mut near, far) = tokio::io::duplex(64 * 1024);
    let served = tokio::spawn(serve_connection(far, relay));
    near.write_all(b"GET /v1/app-gateway/link/policy?after=0 HTTP/1.1\r\n")
        .await
        .unwrap();
    let mut answer = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), near.read_to_end(&mut answer)).await;
    assert!(read.is_ok(), "the connection ended");
    assert!(
        answer.is_empty() || answer.starts_with(b"HTTP/1.1 408"),
        "{}",
        String::from_utf8_lossy(&answer)
    );
    let ended = tokio::time::timeout(Duration::from_secs(5), served).await;
    assert!(ended.is_ok(), "the connection's task ended");
}

/// A connection that sends not one byte ends after the head's wait too,
/// and so does one whose answer the gateway never reads, after the connection's.
#[tokio::test]
async fn a_connection_that_sends_nothing_or_reads_nothing_ends() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (address, _) = one().await;
    let relay = Arc::new(
        Relay::new(&address)
            .unwrap()
            .with_waits(Duration::from_millis(300), Duration::from_secs(5)),
    );
    // Not one byte: the head's wait runs from the connection's first moment.
    let (mut near, far) = tokio::io::duplex(64 * 1024);
    let served = tokio::spawn(serve_connection(far, Arc::clone(&relay)));
    let mut answer = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), near.read_to_end(&mut answer)).await;
    assert!(read.is_ok(), "the connection ended");
    let ended = tokio::time::timeout(Duration::from_secs(5), served).await;
    assert!(ended.is_ok(), "the connection's task ended");

    // A whole request whose answer is never read: the answer stalls in a pipe of 16 bytes, and
    // the connection ends after its whole wait.
    let relay = Arc::new(
        Relay::new(&address)
            .unwrap()
            .with_whole(Duration::from_millis(500)),
    );
    let (mut near, far) = tokio::io::duplex(16);
    let served = tokio::spawn(serve_connection(far, relay));
    near.write_all(b"GET /nowhere HTTP/1.1\r\nhost: one\r\n\r\n")
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), served).await;
    let ended = ended.expect("the connection's task ended").unwrap();
    let why = ended.expect_err("cut, not served");
    assert!(why.contains("longer than"), "{why}");
    drop(near);
}

/// At most [`super::RELAY_CONNECTIONS`] connections at once; one more is
/// closed as it comes, and a place is free again once one ends.
#[tokio::test]
async fn more_connections_at_once_than_allowed_are_closed() {
    use tokio::io::AsyncReadExt as _;
    let dir = std::env::temp_dir().join(format!("relay-{}-connections", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("link.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (address, _) = one().await;
    let relay = Arc::new(
        Relay::new(&address)
            .unwrap()
            .with_waits(Duration::from_secs(30), Duration::from_secs(5)),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let serving = tokio::spawn(serve(listener, relay, cancel.clone()));
    let mut kept = Vec::new();
    for _ in 0..super::RELAY_CONNECTIONS {
        kept.push(tokio::net::UnixStream::connect(&path).await.unwrap());
    }
    let mut extra = tokio::net::UnixStream::connect(&path).await.unwrap();
    let mut byte = [0_u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(5), extra.read(&mut byte)).await;
    assert!(
        matches!(read, Ok(Ok(0) | Err(_))),
        "the one too many is closed: {read:?}"
    );
    // The kept ones are still open: none of them has been answered or closed.
    let first = kept.first_mut().unwrap();
    let still = tokio::time::timeout(Duration::from_millis(200), first.read(&mut byte)).await;
    assert!(still.is_err(), "a kept connection stays open: {still:?}");
    // One ends, and a new one is served.
    drop(kept.pop());
    let mut again = None;
    for _ in 0..50 {
        let mut next = tokio::net::UnixStream::connect(&path).await.unwrap();
        let closed = tokio::time::timeout(Duration::from_millis(100), next.read(&mut byte)).await;
        if closed.is_err() {
            again = Some(next);
            break;
        }
    }
    assert!(again.is_some(), "a place came free");
    cancel.cancel();
    serving.await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The gateway's requests through the relay meet One's own side of the
/// link, the router of `ever-one-app-gateway-link`, and pass its checks: the `Host` the relay
/// gives, the target as it came, the field, the body and its hash.
#[tokio::test]
async fn through_the_relay_ones_own_link_takes_the_gateways_requests() {
    use ever_one_app_gateway_core::{LINK_FIELD, LinkField, LinkRequest, link_body, link_nonce};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let relay = Arc::new(Relay::new(&address).unwrap());
    let signer = ever_one_crypto::es256::Es256Signer::generate().unwrap().1;
    let key = signer.public().thumbprint();
    let serde_json::Value::Object(jwk) = signer.public().jwk(&key) else {
        panic!("a JWK is an object")
    };
    let fake = ever_one_app_gateway_api::fake::FakeGateway::new();
    fake.give_control_key("gtw_1", &key, jwk);
    let offer = serde_json::json!({ "head": "aGVhZA", "signature": "c2lnbmVk" });
    fake.offer("gtw_1", 3, offer.clone(), &[]);
    let controls = ever_one_app_gateway_api::GatewayControls::new();
    fake.install_control(&controls).unwrap();
    let api = ever_one_app_gateway_link::LinkApi::new(controls, relay.audience()).unwrap();
    let router = axum::Router::new().nest("/v1/app-gateway/link", api.router());
    let one = tokio::spawn(async move { axum::serve(listener, router).await });

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let signed_request = |method: &str, target: &str, body: &[u8], nonce: u8| {
        let nonce = link_nonce(&[nonce; 16]);
        let hash = link_body(body);
        let text = LinkRequest {
            gateway: "gtw_1",
            key: &key,
            audience: relay.audience(),
            method,
            target,
            time: now,
            nonce: &nonce,
            body: &hash,
        }
        .text()
        .unwrap();
        let field = LinkField {
            gateway: "gtw_1".to_owned(),
            key: key.clone(),
            time: now,
            nonce,
            body: hash,
            signature: signer.sign(text.as_bytes()).unwrap().to_vec(),
        };
        Request::builder()
            .method(method)
            .uri(target)
            .header("host", "gateway.ever.internal")
            .header(LINK_FIELD, field.value())
            .header("content-type", "application/json")
            .body(Full::new(Bytes::copy_from_slice(body)))
            .unwrap()
    };
    let report =
        serde_json::to_vec(&serde_json::json!({ "gateway": "gtw_1", "number": 1 })).unwrap();
    let asks = [
        (
            signed_request("GET", "/v1/app-gateway/link/policy?after=0", b"", 1),
            StatusCode::OK,
        ),
        (
            signed_request("POST", "/v1/app-gateway/link/report", &report, 2),
            StatusCode::NO_CONTENT,
        ),
        // The same request again: One refuses its nonce, through the relay as anywhere.
        (
            signed_request("POST", "/v1/app-gateway/link/report", &report, 2),
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for (request, status) in asks {
        let (near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve_connection(far, relay.clone()));
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(near))
                .await
                .unwrap();
        tokio::spawn(connection);
        let target = request.uri().to_string();
        let answer = sender.send_request(request).await.unwrap();
        assert_eq!(answer.status(), status, "{target}");
        if status == StatusCode::OK {
            let body = answer.into_body().collect().await.unwrap().to_bytes();
            let taken: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(taken, offer);
        }
    }
    let reports = fake.link_reports();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].1, 1);
    one.abort();
}
