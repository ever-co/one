//! `ever-app-gateway serve` (spec 088) over a real port, a real store and real keys, with an app behind it:
//! a person reaches the app, a head that means two things never reaches the core, an app that is away, slow
//! or too large is named, a stream and a WebSocket pass as they come and end when the person is removed,
//! another upgrade is not carried, a request body that stops coming ends its request, and the drain lets
//! what is under way finish.
//!
//! Every limit that bounds time is shortened here, and every bound of the test is at least five times what
//! the slowest run on a loaded machine took.
#![allow(clippy::expect_used, clippy::panic, reason = "this is a test")]

mod running;

use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use http_body_util::BodyExt as _;
use running::{App, Gateway, NOTES, code_of, connect, empty, send, signed_in, to_notes};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use ever_one_app_gateway_server::serve::Limits;

/// Five times the slowest wait seen for a step that should take a moment.
const MOMENT: Duration = Duration::from_secs(10);

/// Limits for a test: what bounds time is short.
fn quick() -> Limits {
    Limits {
        recheck: Duration::from_millis(200),
        head_time: Duration::from_millis(300),
        answer_time: Duration::from_secs(2),
        // A port where nothing listens takes Windows two seconds to refuse.
        connect: Duration::from_millis(500),
        drain: Duration::from_secs(1),
        body_idle: Duration::from_millis(300),
        ..Limits::default()
    }
}

/// What a test waits for, at most [`MOMENT`]: a gateway that held an answer back fails, not hangs.
async fn in_time<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(MOMENT, future).await.expect("in time")
}

/// Writes `raw` on a new connection and reads until the gateway closes it, at most [`MOMENT`].
async fn raw(gateway: &Gateway, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(gateway.front).await.expect("it listens");
    stream.write_all(raw).await.expect("written");
    let mut answer = Vec::new();
    let read = tokio::time::timeout(MOMENT, stream.read_to_end(&mut answer)).await;
    read.expect("the gateway closes the connection")
        .expect("read");
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn a_person_reaches_the_app_and_its_answer_comes_back() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = send(gateway.front, to_notes("GET", "/", Some(&session), empty())).await;
    assert_eq!(answer.status(), 200);
    let fields = answer.headers().clone();
    assert_eq!(
        fields["seen-identity"], "yes",
        "the app got the person's token"
    );
    assert!(
        fields.get("x-private").is_none(),
        "a field of one connection stays behind"
    );
    assert_eq!(
        fields["x-content-type-options"], "nosniff",
        "the core judged the answer"
    );
    let body = answer
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    assert_eq!(&body[..], b"ok");

    // Without a session the app is not reached.
    let answer = send(gateway.front, to_notes("GET", "/", None, empty())).await;
    assert_eq!(code_of(answer).await, (401, "sign_in_required".to_owned()));
}

#[tokio::test]
async fn a_head_that_means_two_things_never_reaches_the_core() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let host = format!("Host: {NOTES}\r\n");
    for (why, head) in [
        (
            "two lengths",
            format!("POST / HTTP/1.1\r\n{host}Content-Length: 3\r\nContent-Length: 4\r\n\r\nabcd"),
        ),
        (
            "two hosts",
            format!("GET / HTTP/1.1\r\n{host}Host: wiki.example.com\r\n\r\n"),
        ),
        (
            "an absolute address",
            format!("GET http://wiki.example.com/ HTTP/1.1\r\n{host}\r\n"),
        ),
        ("no host", "GET / HTTP/1.1\r\n\r\n".to_owned()),
        (
            "a coding before chunked",
            format!("POST / HTTP/1.1\r\n{host}Transfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n"),
        ),
        (
            "a coding in HTTP/1.0, which has none (RFC 9112, section 6.1)",
            format!("POST / HTTP/1.0\r\n{host}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
        ),
    ] {
        let answer = raw(&gateway, head.as_bytes()).await;
        let status = answer.split(' ').nth(1);
        assert_eq!(status, Some("400"), "{why}: {answer}");
        assert!(
            answer.contains("bad_request") || answer.contains("content-length: 0"),
            "{why}: {answer}"
        );
    }
    let big = format!(
        "GET / HTTP/1.1\r\n{host}X-Big: {}\r\n\r\n",
        "x".repeat(70 * 1024)
    );
    let answer = raw(&gateway, big.as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 431"),
        "a head above the limit: {answer}"
    );
    let many = (0..200).fold(String::new(), |mut many, n| {
        write!(many, "X-Field-{n}: {n}\r\n").expect("a string takes it");
        many
    });
    let answer = raw(
        &gateway,
        format!("GET / HTTP/1.1\r\n{host}{many}\r\n").as_bytes(),
    )
    .await;
    assert!(
        answer.starts_with("HTTP/1.1 431"),
        "more fields than the limit: {answer}"
    );

    // A head that comes too slowly: the connection closes after the limit, without an answer.
    let begun = Instant::now();
    let answer = raw(&gateway, b"GET / HTTP/1.1\r\nHost: notes").await;
    assert!(begun.elapsed() < MOMENT, "{:?}", begun.elapsed());
    assert!(!answer.contains("200"), "{answer}");
}

/// RFC 9112, section 6.3: a body with a length and a coding is read by its coding, and the length does not
/// go on. The HTTP library takes the length off before the gateway sees the head, so the app reads the
/// body the way the gateway did.
#[tokio::test]
async fn a_body_with_a_length_and_a_coding_goes_on_by_its_coding() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let head = format!(
        "POST /upload HTTP/1.1\r\nHost: {NOTES}\r\nOrigin: https://{NOTES}\r\nCookie: {}\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        running::cookie(&session)
    );
    let answer = raw(&gateway, head.as_bytes()).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains("seen-length: none"), "{answer}");
    assert!(answer.ends_with('5'), "{answer}");
}

/// The same with a request hidden in the body: a program that read the length would see a second request
/// after four bytes. The gateway reads the coding, so the app gets one request, its body framed once, and
/// the hidden one only as bytes of that body. Should the HTTP library refuse such a head one day, nothing
/// reaches the app at all.
#[tokio::test]
async fn a_request_hidden_in_a_body_with_a_length_and_a_coding_never_reaches_the_app() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let cookie = running::cookie(&session);
    let hidden = format!("GET /hidden HTTP/1.1\r\nHost: {NOTES}\r\nCookie: {cookie}\r\n\r\n");
    let head = format!(
        "POST /upload HTTP/1.1\r\nHost: {NOTES}\r\nOrigin: https://{NOTES}\r\nCookie: {cookie}\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{hidden}\r\n0\r\n\r\n",
        hidden.len()
    );
    let answer = raw(&gateway, head.as_bytes()).await;
    // Anything that went on to the app would have been seen by now.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen = app.seen.lock().expect("the list").clone();
    if answer.split(' ').nth(1) == Some("400") {
        assert!(
            seen.is_empty(),
            "refused, and nothing reached the app: {seen:?}"
        );
        return;
    }
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(seen, ["POST /upload"], "one request, never the hidden one");
    assert!(
        answer.contains("seen-length: none"),
        "framed once, by its coding: {answer}"
    );
    assert!(
        answer.ends_with(&hidden.len().to_string()),
        "the hidden bytes were body: {answer}"
    );
}

/// An app that switches protocols to whatever it is asked, then sends bytes that no check saw.
async fn switching_app() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let port = listener.local_addr().expect("an address").port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let [read] = byte;
                    head.push(read);
                }
                let switched = b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\nunchecked bytes";
                let _sent = stream.write_all(switched).await;
                tokio::time::sleep(MOMENT).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn an_app_that_switches_protocols_unasked_is_not_carried() {
    let gateway = Gateway::start(switching_app().await, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/", Some(&session), empty()),
    ))
    .await;
    assert_eq!(code_of(answer).await, (502, "app_unreachable".to_owned()));
}

/// A body that stops coming ends its request after the limit, and the app's connection that carried it is
/// closed, not kept for the next request.
#[tokio::test]
async fn a_request_body_that_stops_coming_ends_the_request() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    for _ in 0..2 {
        let answer = in_time(send(
            gateway.front,
            to_notes("GET", "/", Some(&session), empty()),
        ))
        .await;
        assert_eq!(answer.status(), 200);
        answer.into_body().collect().await.expect("a body");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        app.accepted.load(Ordering::SeqCst),
        1,
        "the connection to the app was kept"
    );

    let (frames, waiting) = tokio::sync::mpsc::channel(1);
    let hello = hyper::body::Frame::data(bytes::Bytes::from_static(b"hello"));
    frames.send(Ok(hello)).await.expect("sent");
    let trickle = to_notes(
        "POST",
        "/upload",
        Some(&session),
        running::tokio_stream_of(waiting),
    );
    let begun = Instant::now();
    let answer = in_time(send(gateway.front, trickle)).await;
    assert_eq!(code_of(answer).await, (400, "bad_request".to_owned()));
    assert!(begun.elapsed() < MOMENT, "{:?}", begun.elapsed());
    assert_eq!(
        app.received.load(Ordering::SeqCst),
        5,
        "the app got what came"
    );
    in_time(async {
        while app.open.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    drop(frames);

    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/", Some(&session), empty()),
    ))
    .await;
    assert_eq!(answer.status(), 200);
    assert_eq!(
        app.accepted.load(Ordering::SeqCst),
        2,
        "a new connection, not the cut one"
    );
}

#[tokio::test]
async fn an_app_that_is_away_slow_or_too_large_is_named() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let slow = send(
        gateway.front,
        to_notes("GET", "/slow", Some(&session), empty()),
    )
    .await;
    assert_eq!(code_of(slow).await, (504, "app_too_slow".to_owned()));
    let big = send(
        gateway.front,
        to_notes("GET", "/head", Some(&session), empty()),
    )
    .await;
    assert_eq!(code_of(big).await, (502, "app_unreachable".to_owned()));

    // A port where nothing listens.
    let nothing = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let port = nothing.local_addr().expect("an address").port();
    drop(nothing);
    let away = Gateway::start(port, quick()).await;
    let session = signed_in(&away.store, "ses_ben").await;
    let answer = send(away.front, to_notes("GET", "/", Some(&session), empty())).await;
    assert_eq!(code_of(answer).await, (502, "app_unreachable".to_owned()));
}

/// Reads the next event of a stream, at most [`MOMENT`].
async fn next_event(body: &mut hyper::body::Incoming) -> Option<String> {
    loop {
        let frame = tokio::time::timeout(MOMENT, body.frame())
            .await
            .expect("an event in time")?;
        let Ok(frame) = frame else { return None };
        if let Some(data) = frame.data_ref() {
            return Some(String::from_utf8_lossy(data).into_owned());
        }
    }
}

/// Opens a WebSocket to the notes as `session`.
async fn socket(gateway: &Gateway, session: &str) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let mut request = format!("ws://{NOTES}/socket")
        .into_client_request()
        .expect("a request");
    let fields = request.headers_mut();
    fields.insert("cookie", running::cookie(session).parse().expect("a field"));
    fields.insert(
        "origin",
        format!("https://{NOTES}").parse().expect("a field"),
    );
    let stream = TcpStream::connect(gateway.front).await.expect("it listens");
    let (socket, answer) = in_time(tokio_tungstenite::client_async(request, stream))
        .await
        .expect("the WebSocket opens");
    assert_eq!(answer.status(), 101);
    socket
}

#[tokio::test]
async fn a_stream_and_a_websocket_pass_as_they_come() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/events", Some(&session), empty()),
    ))
    .await;
    assert_eq!(answer.status(), 200);
    let mut events = answer.into_body();
    let mut socket = socket(&gateway, &session).await;
    // Each one is sent only after the one before arrived: a gateway that held them back would wait forever.
    for number in 1..=3 {
        app.next();
        assert_eq!(
            next_event(&mut events).await.as_deref(),
            Some(format!("data: {number}\n\n").as_str())
        );
        let said = tokio::time::timeout(MOMENT, socket.next())
            .await
            .expect("in time");
        assert_eq!(
            said.expect("a message").expect("a message"),
            Message::Text(number.to_string().into())
        );
    }
    socket
        .send(Message::Text("hello".into()))
        .await
        .expect("sent");
    let said = tokio::time::timeout(MOMENT, socket.next())
        .await
        .expect("in time");
    assert_eq!(
        said.expect("a message").expect("a message"),
        Message::Text("echo hello".into())
    );
}

#[tokio::test]
async fn a_removed_person_loses_their_stream_and_socket_within_the_check() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/events", Some(&session), empty()),
    ))
    .await;
    let mut events = answer.into_body();
    let mut socket = socket(&gateway, &session).await;
    app.next();
    assert!(next_event(&mut events).await.is_some());
    assert!(socket.next().await.is_some());

    let removed = Instant::now();
    gateway.offer(2, "removed").await;
    let ended = tokio::time::timeout(MOMENT, async {
        loop {
            match events.frame().await {
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            }
        }
    });
    ended.await.expect("the stream ends");
    let closed = tokio::time::timeout(MOMENT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            }
        }
    });
    closed.await.expect("the WebSocket ends");
    assert!(removed.elapsed() < MOMENT, "{:?}", removed.elapsed());
    // And a new one is not let in.
    let answer = send(gateway.front, to_notes("GET", "/", Some(&session), empty())).await;
    assert_ne!(answer.status(), 200);
}

/// While the store is away the policy in memory still answers whether a stream may stay: the person is
/// active, so it stays (decision 16). Decision 95's end, when the task that asks is gone, is a unit test
/// of `serve::open`.
#[tokio::test]
async fn a_stream_stays_while_the_store_is_away() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/events", Some(&session), empty()),
    ))
    .await;
    let mut events = answer.into_body();
    app.next();
    assert!(next_event(&mut events).await.is_some());
    gateway.store.close().await;
    // Asked again three times meanwhile.
    tokio::time::sleep(quick().recheck * 3).await;
    app.next();
    assert_eq!(
        next_event(&mut events).await.as_deref(),
        Some("data: 2\n\n")
    );
}

#[tokio::test]
async fn another_upgrade_is_not_carried() {
    let app = App::start().await;
    let gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let mut request = to_notes("GET", "/upgrade", Some(&session), empty());
    let fields = request.headers_mut();
    fields.insert("connection", "upgrade".parse().expect("a field"));
    fields.insert("upgrade", "h2c".parse().expect("a field"));
    let answer = send(gateway.front, request).await;
    assert_eq!(answer.status(), 200);
    let body = answer
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    assert_eq!(&body[..], b"plain", "the app got an ordinary request");
}

#[tokio::test]
async fn the_drain_lets_the_request_under_way_finish_and_cuts_what_stays_open() {
    let app = App::start().await;
    let mut gateway = Gateway::start(app.port, quick()).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let answer = in_time(send(
        gateway.front,
        to_notes("GET", "/events", Some(&session), empty()),
    ))
    .await;
    let mut events = answer.into_body();
    let mut waiting = connect(gateway.front).await;
    let under_way =
        tokio::spawn(waiting.send_request(to_notes("GET", "/wait", Some(&session), empty())));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let begun = Instant::now();
    let drained = gateway.drain().await;
    assert!(
        !drained.clean,
        "the stream was still open at the limit of the drain"
    );
    assert!(begun.elapsed() < MOMENT, "{:?}", begun.elapsed());
    let answer = under_way
        .await
        .expect("the task")
        .expect("the request under way got its answer");
    assert_eq!(answer.status(), 200);
    let ended = tokio::time::timeout(MOMENT, async {
        loop {
            match events.frame().await {
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            }
        }
    });
    ended.await.expect("the stream was cut");
    assert!(
        TcpStream::connect(gateway.front).await.is_err() || send_fails(&gateway).await,
        "no new connection is served"
    );
}

async fn send_fails(gateway: &Gateway) -> bool {
    let Ok(stream) = TcpStream::connect(gateway.front).await else {
        return true;
    };
    let handshake = hyper::client::conn::http1::handshake::<_, running::Body>(
        hyper_util::rt::TokioIo::new(stream),
    );
    let Ok((mut send, connection)) = handshake.await else {
        return true;
    };
    tokio::spawn(connection);
    send.send_request(to_notes("GET", "/", None, empty()))
        .await
        .is_err()
}

/// Decision 7's front listener as a socket of the machine (Unix): the entry in front is whoever may open it.
#[cfg(unix)]
#[tokio::test]
async fn a_socket_of_the_machine_serves_as_the_front() {
    use std::os::unix::fs::PermissionsExt as _;

    use ever_one_app_gateway_server::serve::{Listen, SOCKET_FOLDER_MOST};
    let app = App::start().await;
    let folder = std::env::temp_dir().join(format!(
        "ever-gateway-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ));
    std::fs::create_dir(&folder).expect("a folder");
    let mode = std::fs::Permissions::from_mode(SOCKET_FOLDER_MOST);
    std::fs::set_permissions(&folder, mode).expect("its mode");
    let path = folder.join("front.sock");
    let gateway = Gateway::start_on(app.port, quick(), Listen::Socket(path.clone())).await;
    let session = signed_in(&gateway.store, "ses_ben").await;
    let stream = tokio::net::UnixStream::connect(&path)
        .await
        .expect("it listens");
    let (mut send, connection) = hyper::client::conn::http1::handshake::<_, running::Body>(
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .expect("HTTP");
    tokio::spawn(connection);
    let answer = in_time(send.send_request(to_notes("GET", "/", Some(&session), empty())))
        .await
        .expect("an answer");
    assert_eq!(answer.status(), 200);
    let _gone = std::fs::remove_dir_all(&folder);
}

/// What the services listener answers to one request written as `head`.
async fn services_answer(gateway: &Gateway, head: &str) -> String {
    let address = gateway.services.expect("a services listener");
    let mut stream = TcpStream::connect(address).await.expect("it listens");
    stream.write_all(head.as_bytes()).await.expect("written");
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_string(&mut answer))
        .await
        .expect("an answer in time")
        .expect("an answer");
    answer
}

/// The services listener (decision 7) answers the key set alone, as the home answers it,
/// whatever host and fields the request names; anything else is a plain 404 that never reaches
/// the core.
#[tokio::test]
async fn the_services_listener_answers_the_key_set_alone() {
    let app = App::start().await;
    let gateway = Gateway::start_with_services(app.port, quick()).await;
    let asked = |line: &str| {
        format!(
            "{line}\r\nHost: {NOTES}\r\nX-Forwarded-For: 10.9.9.9\r\nCookie: ever_gate=1\r\n\
             Connection: close\r\n\r\n"
        )
    };
    let set = services_answer(
        &gateway,
        &asked("GET /.well-known/ever-apps/jwks.json HTTP/1.1"),
    )
    .await;
    assert!(set.starts_with("HTTP/1.1 200 "), "{set}");
    assert!(set.contains("\"keys\""), "{set}");
    assert!(
        set.to_ascii_lowercase()
            .contains("cache-control: public, max-age=300"),
        "{set}"
    );
    for line in [
        "POST /.well-known/ever-apps/jwks.json HTTP/1.1",
        "HEAD /.well-known/ever-apps/jwks.json HTTP/1.1",
        "GET /.well-known/ever-apps/jwks.json?x=1 HTTP/1.1",
        "GET /authorize HTTP/1.1",
        "GET / HTTP/1.1",
        "GET /.ever/session HTTP/1.1",
    ] {
        let answer = services_answer(&gateway, &asked(line)).await;
        assert!(answer.starts_with("HTTP/1.1 404 "), "{line}: {answer}");
        assert!(
            !answer.contains("\"error\""),
            "plain, not the core's: {answer}"
        );
    }
}
