//! What the tests of `serve` share: a gateway that serves on a port with a real store and real keys, an app
//! behind it on another port, and a client that speaks HTTP/1.1 to the gateway as the entry in front does.
#![allow(dead_code, reason = "each file of tests uses a part of this")]

use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use ever_one_app_gateway_core::{
    Answered, Bytes as CoreBytes, Decision, Entry, Event, Hash, Millis, Offer, Part, Person, Pin,
    Profile, Reach, Session, SessionKind, Settings, StoreOp,
};
use ever_one_app_gateway_server::serve::{Apps, Clock, Limits, Listen, Running, Serve, Services};
use ever_one_app_gateway_server::shell::{Outside, Shell};
use ever_one_app_gateway_server::store::Store;
use ever_one_app_gateway_server::vault::Vault;
use ever_one_crypto::es256::Es256Signer;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper::http::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};

pub(crate) const NOW: Millis = 1_797_667_200_000;
pub(crate) const DAY: Millis = 86_400_000;
pub(crate) const HOME: &str = "apps.example.com";
pub(crate) const NOTES: &str = "notes.example.com";

/// The control plane: its key signs the documents.
pub(crate) struct ControlPlane(Es256Signer);

impl ControlPlane {
    pub(crate) fn new() -> Self {
        Self(Es256Signer::generate().expect("a key").1)
    }

    pub(crate) fn pin(&self) -> Pin {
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

    /// The document in one part, and its head with the signature of this key.
    pub(crate) fn offer(&self, document: &Value) -> (Offer, Offered) {
        Self::offer_with(&self.0, document)
    }

    pub(crate) fn offer_with(signer: &Es256Signer, document: &Value) -> (Offer, Offered) {
        let bytes = serde_json::to_vec(document).expect("JSON");
        let part = part_of(&bytes);
        let head = json!({
            "gateway": document["gateway"],
            "kind": "policy",
            "parts": [part.digest],
            "protocol": document["protocol"],
            "size": bytes.len(),
            "version": document["version"],
        });
        let head = serde_json::to_vec(&head).expect("JSON");
        let signature = signer.sign(&head).expect("a signature").to_vec();
        let offer = Offer {
            head: CoreBytes(head),
            signature: CoreBytes(signature),
            next_signature: None,
        };
        (offer, Offered(vec![part]))
    }
}

/// The parts of a document that the caller has.
pub(crate) struct Offered(Vec<Part>);

impl Outside for Offered {
    fn body(&mut self, _limit: usize) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(Some(Vec::new()))
    }

    fn parts(&mut self, digests: &[String]) -> impl Future<Output = Vec<Part>> + Send {
        let parts = self.0.iter().filter(|part| digests.contains(&part.digest));
        std::future::ready(parts.cloned().collect())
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
        bytes: CoreBytes(bytes.to_vec()),
    }
}

/// One app at the notes, on this port; `per_ben` may edit it. `ben` says whether `per_ben` is active.
pub(crate) fn document(version: u64, port: u16, ben: &str) -> Value {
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
            "host": NOTES,
            "route": { "port": port },
            "access": {
                "default": "invited",
                "publicRoutes": [],
                "roles": ["admin", "editor", "user"],
            },
            "grants": [{ "subject": "per_ben", "role": "editor" }],
        }],
        "people": [
            { "id": "per_ada", "status": "active", "groups": ["admins"] },
            { "id": "per_ben", "status": ben, "groups": ["members"] },
        ],
        "groups": [],
    })
}

pub(crate) fn settings(control: &ControlPlane) -> Settings {
    Settings {
        gateway: "gtw_1".to_owned(),
        workspace: "wks_1".to_owned(),
        pin: control.pin(),
        home: HOME.to_owned(),
        profile: Profile::Web,
        entry: Entry::default(),
        reach: Reach::Machine,
    }
}

fn vault() -> Vault {
    let line = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    Vault::read("gtw_1", &line).expect("a file of keys")
}

/// The hash under which the core looks a session up (S2 section 3).
pub(crate) fn session_hash(value: &str) -> Hash {
    let mut text = Vec::new();
    for part in ["session", "gtw_1", value] {
        text.extend((part.len() as u64).to_be_bytes());
        text.extend(part.as_bytes());
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, &text);
    Hash(digest.as_ref().try_into().expect("32 bytes"))
}

/// A session of `per_ben` at the home and one at the notes under the session id `sid`, as the way through
/// the home leaves them. Returns the value of the app's session.
pub(crate) async fn signed_in(store: &Store, sid: &str) -> String {
    signed_in_at(store, sid, NOW).await
}

/// The same, signed in at `now`.
pub(crate) async fn signed_in_at(store: &Store, sid: &str, now: Millis) -> String {
    let value = format!("a-made-up-session-of-ben-at-the-notes-{sid}");
    let home = format!("a-made-up-session-of-ben-at-the-home-{sid}");
    for (kind, host, value) in [
        (SessionKind::Home, HOME, &home),
        (SessionKind::App, NOTES, &value),
    ] {
        let session = Session {
            hash: session_hash(value),
            kind,
            sid: sid.to_owned(),
            host: host.to_owned(),
            person: Person {
                id: "per_ben".to_owned(),
                source: "src_1".to_owned(),
                email: Some("ben@example.com".to_owned()),
                email_verified: true,
                name: Some("BEN".to_owned()),
                picture: None,
                stated_groups: Vec::new(),
            },
            signed_in_at: now,
            seen_at: now,
            ends_at: now + 7 * DAY,
        };
        let put = StoreOp::SessionPut {
            session: Box::new(session),
            replaces: None,
        };
        let answer = store.step(&put, &[]).await;
        assert!(matches!(answer, Answered::Done), "{answer:?}");
    }
    value
}

/// Sessions at the notes of `count` people who signed in, as A-H67-31's seeded data; their values.
pub(crate) async fn seeded(store: &Store, count: usize) -> Vec<String> {
    let mut values = Vec::with_capacity(count);
    for number in 0..count {
        values.push(signed_in(store, &format!("ses_{number:05}")).await);
    }
    values
}

/// The field that carries the app's session.
pub(crate) fn cookie(value: &str) -> String {
    format!("__Host-ever_app={value}")
}

/// A gateway that serves, with the first document taken.
pub(crate) struct Gateway {
    pub(crate) front: SocketAddr,
    /// The services listener's address, when it has one (decision 7).
    pub(crate) services: Option<SocketAddr>,
    pub(crate) running: Option<Running>,
    pub(crate) shell: Arc<Shell>,
    pub(crate) store: Store,
    pub(crate) control: ControlPlane,
    pub(crate) clock: Clock,
    pub(crate) app_port: u16,
}

/// A clock that starts at [`NOW`] and goes as the computer's.
pub(crate) fn clock() -> Clock {
    let start = Instant::now();
    Arc::new(move || NOW + u64::try_from(start.elapsed().as_millis()).expect("a short test"))
}

impl Gateway {
    /// Serves on a free port, before an app on `app_port`.
    pub(crate) async fn start(app_port: u16, limits: Limits) -> Self {
        let any: SocketAddr = "127.0.0.1:0".parse().expect("an address");
        Self::start_on(app_port, limits, Listen::Port(any)).await
    }

    /// Serves on `front`; a socket of the machine is the entry in front (S2 section 2, step 9).
    pub(crate) async fn start_on(app_port: u16, limits: Limits, front: Listen) -> Self {
        Self::start_with(app_port, limits, front, None).await
    }

    /// The same, with its daily copies in `copies`.
    pub(crate) async fn start_with(
        app_port: u16,
        limits: Limits,
        front: Listen,
        copies: Option<std::path::PathBuf>,
    ) -> Self {
        Self::start_full(app_port, limits, front, copies, false).await
    }

    /// Serves on a free port, and the services listener on another (decision 7).
    pub(crate) async fn start_with_services(app_port: u16, limits: Limits) -> Self {
        let any: SocketAddr = "127.0.0.1:0".parse().expect("an address");
        Self::start_full(app_port, limits, Listen::Port(any), None, true).await
    }

    async fn start_full(
        app_port: u16,
        limits: Limits,
        front: Listen,
        copies: Option<std::path::PathBuf>,
        services: bool,
    ) -> Self {
        let folder = std::env::temp_dir().join(format!(
            "ever-gateway-serve-{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ));
        std::fs::create_dir_all(&folder).expect("a folder for the file");
        let store = Store::file(&folder.join("gateway.db"))
            .await
            .expect("the file opens");
        let control = ControlPlane::new();
        let mut settings = settings(&control);
        settings.entry.local_socket = !matches!(front, Listen::Port(_));
        let shell = Arc::new(Shell::new(settings, store.clone(), vault()));
        let clock = clock();
        let serve = Serve {
            shell: Arc::clone(&shell),
            limits,
            clock: Arc::clone(&clock),
            apps: Apps::Host("127.0.0.1".to_owned()),
            copies,
        };
        let services = services.then(|| Services {
            address: "127.0.0.1:0".parse().expect("an address"),
            home: HOME.to_owned(),
        });
        let running = serve
            .start_serving(front, services)
            .await
            .expect("it serves");
        let services = running.services;
        #[cfg_attr(
            not(unix),
            allow(
                clippy::infallible_destructuring_match,
                reason = "Unix has a second kind"
            )
        )]
        let front = match running.front.clone() {
            Listen::Port(front) => front,
            #[cfg(unix)]
            Listen::Socket(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
        };
        let gateway = Self {
            front,
            services,
            running: Some(running),
            shell,
            store,
            control,
            clock,
            app_port,
        };
        gateway.offer(1, "active").await;
        gateway
    }

    /// Offers a document of this version, as the control plane does.
    pub(crate) async fn offer(&self, version: u64, ben: &str) {
        let (offer, mut parts) = self.control.offer(&document(version, self.app_port, ben));
        let taken = self
            .shell
            .event(Event::Policy(offer), (self.clock)(), &mut parts)
            .await;
        assert!(
            matches!(taken, Ok(Decision::PolicyTaken { version: v, .. }) if v == version),
            "{taken:?}"
        );
    }

    pub(crate) async fn drain(&mut self) -> ever_one_app_gateway_server::serve::Drained {
        self.running.take().expect("it runs").drain().await
    }
}

/// The body every test sends and gets.
pub(crate) type Body = UnsyncBoxBody<Bytes, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed_unsync()
}

pub(crate) fn full(text: impl Into<Bytes>) -> Body {
    Full::new(text.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

/// One connection to `to`, as the entry in front opens it.
pub(crate) async fn connect(to: SocketAddr) -> hyper::client::conn::http1::SendRequest<Body> {
    let stream = TcpStream::connect(to).await.expect("it listens");
    stream.set_nodelay(true).expect("no delay");
    let (send, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("HTTP");
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });
    send
}

/// Sends one request on a new connection.
pub(crate) async fn send(to: SocketAddr, request: Request<Body>) -> Response<Incoming> {
    let mut send = connect(to).await;
    send.send_request(request).await.expect("an answer")
}

/// A request to the notes, as the person `session` names, from a page of the notes.
pub(crate) fn to_notes(
    method: &str,
    path: &str,
    session: Option<&str>,
    body: Body,
) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", NOTES);
    if let Some(value) = session {
        request = request.header("Cookie", cookie(value));
    }
    if method != "GET" {
        request = request.header("Origin", format!("https://{NOTES}"));
    }
    request.body(body).expect("a request")
}

/// The code of S2 section 6 in an answer of the gateway, and its status.
pub(crate) async fn code_of(answer: Response<Incoming>) -> (u16, String) {
    let status = answer.status().as_u16();
    let body = answer
        .into_body()
        .collect()
        .await
        .expect("the body")
        .to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    (
        status,
        body["error"]["code"].as_str().unwrap_or("none").to_owned(),
    )
}

/// The app behind the gateway, made to show what passes and what does not.
pub(crate) struct App {
    pub(crate) port: u16,
    /// Bytes of the request bodies read so far.
    pub(crate) received: Arc<AtomicU64>,
    /// Every open stream and socket sends its event or message `n` when the round is `n` or more.
    round: tokio::sync::watch::Sender<u32>,
    /// Each request the app got, as its method and path.
    pub(crate) seen: Arc<std::sync::Mutex<Vec<String>>>,
    /// Connections the app took, and those of them still open.
    pub(crate) accepted: Arc<AtomicU64>,
    pub(crate) open: Arc<AtomicU64>,
}

impl App {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let port = listener.local_addr().expect("an address").port();
        let app = Self {
            port,
            received: Arc::new(AtomicU64::new(0)),
            round: tokio::sync::watch::Sender::new(0),
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
            accepted: Arc::new(AtomicU64::new(0)),
            open: Arc::new(AtomicU64::new(0)),
        };
        let shared = (
            Arc::clone(&app.received),
            app.round.subscribe(),
            Arc::clone(&app.seen),
        );
        let (accepted, open) = (Arc::clone(&app.accepted), Arc::clone(&app.open));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                stream.set_nodelay(true).expect("no delay");
                accepted.fetch_add(1, Ordering::SeqCst);
                open.fetch_add(1, Ordering::SeqCst);
                let shared = shared.clone();
                let open = Arc::clone(&open);
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let shared = shared.clone();
                        async move { Ok::<_, Infallible>(app_answers(request, shared).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        app
    }

    /// Lets every open stream and socket send its next one.
    pub(crate) fn next(&self) {
        self.round.send_modify(|round| *round += 1);
    }
}

type Shared = (
    Arc<AtomicU64>,
    tokio::sync::watch::Receiver<u32>,
    Arc<std::sync::Mutex<Vec<String>>>,
);

async fn app_answers(mut request: Request<Incoming>, shared: Shared) -> Response<Body> {
    let (received, round, seen) = shared;
    let path = request.uri().path().to_owned();
    if let Ok(mut seen) = seen.lock() {
        seen.push(format!("{} {path}", request.method()));
    }
    match path.as_str() {
        "/" => {
            let identity = request.headers().contains_key("x-ever-identity");
            Response::builder()
                .header("seen-identity", if identity { "yes" } else { "no" })
                .header("connection", "x-private")
                .header("x-private", "only for the connection")
                .body(full("ok"))
                .expect("an answer")
        }
        "/upload" => {
            let length = request.headers().get("content-length").cloned();
            let length = length.map_or_else(
                || "none".into(),
                |length| length.to_str().unwrap_or("?").to_owned(),
            );
            let mut body = request.into_body();
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else { break };
                if let Some(data) = frame.data_ref() {
                    received.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
            }
            let count = received.load(Ordering::Relaxed).to_string();
            Response::builder()
                .header("seen-length", length)
                .body(full(count))
                .expect("an answer")
        }
        "/events" => events(&round),
        "/socket" => socket(&mut request, round),
        "/wait" => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Response::new(full("done"))
        }
        "/upgrade" => {
            let asked = request.headers().get("upgrade").is_some();
            Response::new(full(if asked { "asked to upgrade" } else { "plain" }))
        }
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Response::new(full("late"))
        }
        "/head" => {
            let big = "x".repeat(100 * 1024);
            Response::builder()
                .header("x-big", big)
                .body(full("ok"))
                .expect("an answer")
        }
        _ => Response::builder()
            .status(404)
            .body(empty())
            .expect("an answer"),
    }
}

/// A stream of events: event `n` when the round is `n`.
fn events(round: &tokio::sync::watch::Receiver<u32>) -> Response<Body> {
    let (send, events) =
        tokio::sync::mpsc::channel::<Result<hyper::body::Frame<Bytes>, Infallible>>(1);
    let mut round = round.clone();
    tokio::spawn(async move {
        for number in 1_u32.. {
            if round.wait_for(|now| *now >= number).await.is_err() {
                return;
            }
            let event = format!("data: {number}\n\n");
            if send
                .send(Ok(hyper::body::Frame::data(Bytes::from(event))))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let stream = tokio_stream_of(events);
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(stream)
        .expect("an answer")
}

/// A WebSocket that echoes, and says `n` when the round is `n`.
fn socket(
    request: &mut Request<Incoming>,
    round: tokio::sync::watch::Receiver<u32>,
) -> Response<Body> {
    let key = request
        .headers()
        .get("sec-websocket-key")
        .map(|key| tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes()));
    let Some(accept) = key else {
        return Response::builder()
            .status(400)
            .body(empty())
            .expect("an answer");
    };
    let upgrade = hyper::upgrade::on(request);
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
        .await;
        socket_app(socket, round).await;
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(empty())
        .expect("an answer")
}

/// Echoes what the person sends, and sends `n` each time it may.
async fn socket_app<S>(
    socket: tokio_tungstenite::WebSocketStream<S>,
    mut round: tokio::sync::watch::Receiver<u32>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    let (mut out, mut inside) = socket.split();
    let mut number = 0_u32;
    loop {
        tokio::select! {
            said = inside.next() => match said {
                Some(Ok(Message::Text(text))) => {
                    if out.send(Message::Text(format!("echo {text}").into())).await.is_err() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                _ => return,
            },
            ready = async { round.wait_for(|now| *now > number).await.map(|_| ()) } => {
                if ready.is_err() {
                    return;
                }
                number += 1;
                if out.send(Message::Text(number.to_string().into())).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// A body from a channel of frames.
pub(crate) fn tokio_stream_of(
    mut frames: tokio::sync::mpsc::Receiver<Result<hyper::body::Frame<Bytes>, Infallible>>,
) -> Body {
    let stream = futures_util::stream::poll_fn(move |cx| frames.poll_recv(cx));
    http_body_util::StreamBody::new(stream)
        .map_err(|never| match never {})
        .boxed_unsync()
}
