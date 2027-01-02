//! The node link end to end (spec 025 / H04) on the assembled app and real Postgres: an agent links
//! over the WebSocket and over the long-poll fallback, answers commands sent through the
//! `NodeCommands` slot, pushes log and metric batches, reports its facts to the node target, and is
//! one live process per server. The agent links with a node certificate it enrolled for, One signs
//! every command, and a revoked node never links again. A rotated token stops working: the link it
//! opened closes, on any replica, an enrolment issued before cannot be used, and the action refuses
//! a managed server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use ever_one_node_proto::frame::{
    Bye, Drops, Hello, LogBatch, LogLine, MetricBatch, Sample, Stream,
};
use ever_one_node_proto::{
    Answer, CommandError, CommandRequest, Facts, Frame, NodeCommands, NodeSink, NodeSinks,
    SUBPROTOCOL,
};
use ever_one_runner_agent::connect::{ConnectConfig, connect};
use ever_one_runner_agent::link::{Outbox, Transport};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_util::sync::CancellationToken;

use super::{App, Client, billing_until, pay, served_app, unique};

/// The node runtime over this link (spec 026 / H05).
#[cfg(feature = "plugin-target-node")]
mod ask;
/// Builds on a server through its agent (spec 032 / H11).
#[cfg(all(
    feature = "plugin-builder-node",
    feature = "plugin-builds",
    feature = "plugin-registry",
    feature = "plugin-registry-fake",
    feature = "plugin-builder-fake"
))]
mod builds_node;
/// Certificates a node's edge obtained, kept by One (spec 027 / H06).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_certificates;
/// The `platform` gate's asks and sign-in start (spec 027 / H06 decision 4a).
#[cfg(all(feature = "plugin-target-node", feature = "plugin-domains"))]
mod edge_gate;
/// The `oidc` gate's round trip at the team's issuer (spec 027 / H06 decision 4a).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources",
    feature = "plugin-secrets",
    feature = "plugin-sso-oidc",
    feature = "plugin-oidc-fake"
))]
mod edge_gate_oidc;
/// `noindex` and HSTS reach only their hosts (spec 027 / H06 decision 7).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_host_rules;
/// The installation's wildcard reaches platform nodes only (spec 027 / H06 decision 10b).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources",
    feature = "plugin-dns-fake"
))]
mod edge_installation;
/// The maintenance flag reaches the nodes without a deploy (spec 027 / H06 decision 7a).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_maintenance;
/// Layer-4 routes on node ports One allocates (spec 027 / H06 decision 16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_node_ports;
/// A binding change sends a node's edge scope again (spec 027 / H06 decision 16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_refresh;
/// A node without public ingress serves through One's relay (spec 027 / H06 decision 17).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-domains",
    feature = "plugin-resources"
))]
mod edge_relay;
/// Scheduled jobs' reports from a node (spec 040 / H19).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-resources",
    feature = "plugin-jobs"
))]
mod node_jobs;
/// Hosting logs from a node's workloads (spec 037 / H16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-resources",
    feature = "plugin-logs"
))]
mod node_logs;
/// A node's minute aggregates into the metrics store (spec 037 / H16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-resources",
    feature = "plugin-observe"
))]
mod node_metrics;
/// The edge's access lines as `request` records, by the workspace's client address mode (spec 037 /
/// H16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-resources",
    feature = "plugin-logs",
    feature = "plugin-observe"
))]
mod node_requests;
mod node_runtime;
/// Uptime checks run at a node's agent (`probe.run`, spec 037 / H16).
#[cfg(all(feature = "plugin-target-node", feature = "plugin-observe"))]
mod node_uptime;
/// The agent policy over this link (spec 025 / H04).
mod policy;
/// A hosted resource's lines read from its node (spec 037 / H16).
#[cfg(all(
    feature = "plugin-target-node",
    feature = "plugin-resources",
    feature = "plugin-logs"
))]
mod source_logs;
/// Enrolment tokens with a real agent (spec 025 / H04).
mod tokens;

fn tag() -> String {
    ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned()
}

pub(super) fn base(app: &App) -> String {
    app.assembled
        .composition
        .host
        .resources()
        .get::<ever_one_http_api::PublicUrl>()
        .unwrap()
        .0
}

fn slot<T: Clone + Send + Sync + 'static>(app: &App) -> T {
    app.assembled
        .composition
        .host
        .resources()
        .get::<T>()
        .unwrap()
}

/// A team on the Pro plan (servers of one's own come with it) and one server: `(id, token)`.
async fn server(app: &App, owner: &mut Client) -> (String, String) {
    let (status, team) = owner
        .call(
            Method::POST,
            "/v1/teams",
            Some(json!({ "name": format!("Nodes {}", tag()) })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let (_, checkout) = owner
        .call(
            Method::POST,
            "/v1/billing/checkout",
            Some(json!({ "plan": "pro" })),
        )
        .await;
    pay(owner, checkout["url"].as_str().unwrap()).await;
    billing_until(app, owner, |b| b["plan"]["key"] == "pro").await;
    let (status, server) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "node-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{server}");
    (
        server["id"].as_str().unwrap().to_owned(),
        server["token"].as_str().unwrap().to_owned(),
    )
}

/// A host as its files describe it, so the facts are the same on every machine.
fn host(scratch: &Path) -> ever_one_runner_agent::facts::Probe {
    let root = scratch.join("host");
    let write = |file: &str, text: &str| {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("proc/sys/kernel/osrelease", "6.8.0-e2e\n");
    write("proc/sys/kernel/hostname", "node-1\n");
    write("etc/os-release", "ID=debian\nVERSION_ID=\"12\"\n");
    write("sys/fs/cgroup/cgroup.controllers", "cpu memory\n");
    write("proc/meminfo", "MemTotal:        8192000 kB\n");
    write(
        "proc/cpuinfo",
        "processor\t: 0\nprocessor\t: 1\nprocessor\t: 2\n",
    );
    write("sys/class/drm/card0/device/vendor", "0x10de\n");
    let mut probe = ever_one_runner_agent::facts::Probe::at(&root);
    probe.engine_socket = root.join("no-engine.sock");
    probe
}

pub(super) struct Agent {
    cancel: CancellationToken,
    outbox: Arc<Outbox>,
    task: tokio::task::JoinHandle<()>,
}

impl Agent {
    /// Stops the agent and waits until its link has said goodbye.
    pub(super) async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.task).await;
    }
}

pub(super) fn agent(url: &str, token: &str, link: Transport, scratch: &Path) -> Agent {
    agent_with(
        url,
        token,
        link,
        scratch,
        ever_one_runner_agent::link::Handlers::new(),
        None,
    )
}

/// An agent with more command handlers.
fn agent_with(
    url: &str,
    token: &str,
    link: Transport,
    scratch: &Path,
    handlers: ever_one_runner_agent::link::Handlers,
    engine: Option<Arc<dyn ever_one_runner_agent::engine::Engine>>,
) -> Agent {
    let cancel = CancellationToken::new();
    let outbox = Arc::new(Outbox::new());
    let cfg = ConnectConfig {
        url: url.to_owned(),
        token: token.to_owned(),
        enroll: None,
        state_dir: None,
        in_process: true,
        link,
        probe: host(scratch),
        handlers,
        outbox: outbox.clone(),
        engine,
        geoip: None,
    };
    let task = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            let _ = connect(cfg, cancel).await;
        }
    });
    Agent {
        cancel,
        outbox,
        task,
    }
}

async fn server_view(owner: &mut Client, id: &str) -> Value {
    let (status, list) = owner.call(Method::GET, "/v1/compute/servers", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Waits until the server's link is in `mode` (or fails, after `seconds` or after
/// [`super::GIVE_UP`], whichever is longer).
pub(super) async fn link_mode(owner: &mut Client, id: &str, mode: &str, seconds: u64) -> Value {
    let mut last = Value::Null;
    for _ in 0..(seconds * 10).max(super::looks(100)) {
        last = server_view(owner, id).await;
        if last["link"]["mode"] == mode {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the link never became `{mode}`: {last}");
}

#[derive(Default)]
struct Counting {
    lines: AtomicUsize,
    samples: AtomicUsize,
}

impl NodeSink for Counting {
    fn logs(&self, _server: &str, batch: &LogBatch) {
        self.lines.fetch_add(batch.lines.len(), Ordering::SeqCst);
    }

    fn metrics(&self, _server: &str, batch: &MetricBatch) {
        self.samples
            .fetch_add(batch.samples.len(), Ordering::SeqCst);
    }
}

fn line(text: &str) -> LogLine {
    LogLine {
        at_ms: 1,
        source: "c1".into(),
        stream: Stream::Stdout,
        text: text.to_owned(),
        workload: None,
    }
}

fn sample() -> Sample {
    Sample {
        at_ms: 1,
        name: "cpu_millis".into(),
        subject: String::new(),
        value: 250.0,
        labels: std::collections::BTreeMap::new(),
        minute: None,
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + super::GIVE_UP;
    while tokio::time::Instant::now() < deadline {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

/// A raw WebSocket to the link endpoint, as a hand-written agent.
async fn raw(
    base: &str,
    token: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    u16,
> {
    let url = format!("{}/v1/compute/link", base.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", SUBPROTOCOL.parse().unwrap());
    match tokio_tungstenite::connect_async(request).await {
        Ok((socket, response)) => {
            assert_eq!(
                response
                    .headers()
                    .get("sec-websocket-protocol")
                    .and_then(|v| v.to_str().ok()),
                Some(SUBPROTOCOL),
                "One names the subprotocol"
            );
            Ok(socket)
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            Err(response.status().as_u16())
        }
        Err(e) => panic!("{e}"),
    }
}

fn hello(boot: &str) -> Frame {
    Frame::Hello(Box::new(Hello {
        protocols: vec![1],
        agent_version: "0.0.0-raw".into(),
        boot: boot.into(),
        role: "node".into(),
        commands: vec![],
        capabilities: std::collections::BTreeMap::new(),
        facts: Facts::default(),
        dropped: Drops::default(),
        certificate: None,
        proof: None,
        proof_at_ms: None,
    }))
}

/// A `hello` proven with `identity`'s certificate.
fn proven_hello(boot: &str, identity: &ever_one_runner_agent::identity::Identity) -> Frame {
    let Frame::Hello(mut hello) = hello(boot) else {
        unreachable!()
    };
    let at_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let (certificate, proof) = identity.hello_proof(boot, at_ms).expect("a certificate");
    hello.certificate = Some(certificate);
    hello.proof = Some(proof);
    hello.proof_at_ms = Some(at_ms);
    Frame::Hello(hello)
}

/// The first frame One answers a raw `hello` with.
async fn answer_to(base: &str, token: &str, hello: Frame) -> Frame {
    let mut socket = raw(base, token).await.unwrap();
    socket
        .send(Message::Binary(hello.encode().unwrap().into()))
        .await
        .unwrap();
    let answer = socket.next().await.unwrap().unwrap();
    let Message::Binary(bytes) = answer else {
        panic!("a frame, not {answer:?}");
    };
    Frame::decode(&bytes).unwrap()
}

/// A-H04-5, A-H04-12 and decision 11 over the WebSocket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_links_answers_commands_pushes_batches_and_reports_its_facts() {
    let scratch = std::env::temp_dir().join(format!("one-link-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("link")).await;
    let (id, token) = server(&app, &mut owner).await;
    let before = server_view(&mut owner, &id).await;
    assert_eq!(before["link"]["mode"], "offline");
    assert_eq!(before["facts"], json!({}));

    // A wrong token never gets a socket.
    assert_eq!(raw(&base, "not-the-token").await.err(), Some(401));

    let sinks = Arc::new(Counting::default());
    slot::<NodeSinks>(&app).add(sinks.clone());
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    let view = link_mode(&mut owner, &id, "ws", 20).await;

    // The facts the agent sent in `hello` are on the server…
    assert_eq!(view["status"], "online");
    // …it enrolled for a node certificate before linking (decision 8)…
    assert_eq!(view["identity"]["certified"], true, "{view}");
    assert!(view["identity"]["certificate_until"].is_string(), "{view}");
    assert_eq!(view["identity"]["revoked_at"], Value::Null);
    assert_eq!(view["facts"]["kernel"], "6.8.0-e2e");
    assert_eq!(view["facts"]["distribution"]["id"], "debian");
    assert_eq!(view["facts"]["cgroup"], "v2");
    assert!(view["link"]["agent_version"].is_string());
    assert!(view["link"]["since"].is_string());
    // …and on its node target, as capabilities and capacity (A-H04-12).
    let (_, targets) = owner
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    let target = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "node")
        .cloned()
        .expect("the server's node target");
    assert_eq!(target["capabilities"]["gpu"], true, "{target}");
    assert_eq!(target["capacity"]["memory_mib"], 8000, "{target}");
    assert_eq!(target["capacity"]["cpus"], 3, "{target}");

    // A command through the slot reaches the agent and its answer comes back.
    let commands = slot::<NodeCommands>(&app);
    let info = commands.link(&id).await.unwrap().expect("a link");
    assert_eq!(info.mode, "ws");
    assert_eq!(
        info.identity, "certificate",
        "the link is proven by the certificate"
    );
    assert!(info.supports("facts") && info.supports("engine.info"));
    let facts = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), format!("e2e:{id}:1")),
        )
        .await
        .unwrap();
    let Answer::Done { value, replayed } = facts else {
        panic!("done");
    };
    assert_eq!(
        (value["kernel"].as_str(), replayed),
        (Some("6.8.0-e2e"), false)
    );
    // The same key again is answered from the agent's record.
    let again = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), format!("e2e:{id}:1")),
        )
        .await
        .unwrap();
    assert!(matches!(again, Answer::Done { replayed: true, .. }));
    // A command the agent does not advertise is refused before it is sent; one it refuses
    // itself comes back with its code.
    assert_eq!(
        commands
            .send(&id, CommandRequest::new("apply", json!({}), "e2e:apply"))
            .await,
        Err(CommandError::Unsupported("apply".into()))
    );
    let no_engine = commands
        .send(
            &id,
            CommandRequest::new("engine.info", json!({}), "e2e:engine"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&no_engine, CommandError::Refused { code, .. } if code == "not_found"),
        "{no_engine:?}"
    );
    // The same link through the workload seam (spec 024's `AgentLink`).
    let directory = slot::<ever_one_deploy_api::workload_target::TargetDirectory>(&app);
    let channel = directory
        .link(target["id"].as_str().unwrap())
        .await
        .unwrap()
        .expect("a node target's link is its server's");
    assert!(channel.connected());
    let key = ever_one_deploy_api::workload_target::IdempotencyKey::derived("e2e-seam");
    let through_seam = channel.call("facts", json!({}), key).await.unwrap();
    assert_eq!(through_seam["cpus"], 3);

    // Logs and metrics travel while commands do.
    for n in 0..20 {
        node.outbox
            .logs(vec![line(&format!("line {n}")), line("more")]);
        node.outbox.metrics(vec![sample()]);
    }
    let concurrent = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), "e2e:concurrent"),
        )
        .await;
    assert!(concurrent.is_ok(), "{concurrent:?}");
    until("the batches", || {
        sinks.lines.load(Ordering::SeqCst) == 40 && sinks.samples.load(Ordering::SeqCst) == 20
    })
    .await;

    // Once the node has a certificate, the token alone no longer links it (decision 8)…
    let frame = answer_to(&base, &token, hello("token-only")).await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::IDENTITY),
        "{frame:?}"
    );
    // …and one live agent per server (decision 11): a second process with a certificate of its
    // own is told so and gets no link.
    let second = ever_one_runner_agent::identity::Identity::load(None);
    second
        .enroll(&reqwest::Client::new(), &base, &token)
        .await
        .unwrap();
    let frame = answer_to(&base, &token, proven_hello("another-boot", &second)).await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::REPLACED),
        "{frame:?}"
    );
    assert_eq!(server_view(&mut owner, &id).await["link"]["mode"], "ws");
    assert!(
        commands.link(&id).await.unwrap().is_some(),
        "the first agent kept its link"
    );

    // The agent stops: it says goodbye, the node is offline at once, commands are unreachable…
    node.stop().await;
    link_mode(&mut owner, &id, "offline", 10).await;
    assert_eq!(
        commands
            .send(&id, CommandRequest::new("facts", json!({}), "e2e:offline"))
            .await,
        Err(CommandError::Unreachable(id.clone()))
    );
    assert!(
        directory
            .link(target["id"].as_str().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    // …and the next agent process (a new boot id) is admitted at once, not after 90 seconds.
    let restarted = agent(&base, &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 15).await;
    restarted.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The protocol's refusals on the real endpoint: a reserved frame, and anything before `hello`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_endpoint_refuses_a_pty_frame_and_a_link_without_hello() {
    let scratch = std::env::temp_dir().join(format!("one-link-raw-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkraw")).await;
    let (id, token) = server(&app, &mut owner).await;

    // A hand-written agent links…
    let mut socket = raw(&base, &token).await.unwrap();
    socket
        .send(Message::Binary(hello("raw-boot").encode().unwrap().into()))
        .await
        .unwrap();
    let Message::Binary(bytes) = socket.next().await.unwrap().unwrap() else {
        panic!("a frame");
    };
    let Frame::Welcome(welcome) = Frame::decode(&bytes).unwrap() else {
        panic!("welcome");
    };
    assert_eq!(
        (welcome.server.as_str(), welcome.protocol),
        (id.as_str(), 1)
    );
    assert_eq!(
        (welcome.ping_every_ms, welcome.silent_after_ms),
        (5_000, 15_000)
    );
    // A node that never enrolled for a certificate links with its token.
    assert_eq!(welcome.identity.as_deref(), Some("token"));
    link_mode(&mut owner, &id, "ws", 10).await;
    // …and sends a `pty` frame: the type is reserved, the link ends, the node is offline.
    let pty = rmp_serde::to_vec_named(&json!({ "t": "pty", "d": { "data": "bHM=" } })).unwrap();
    socket.send(Message::Binary(pty.into())).await.unwrap();
    let mut closed = false;
    while let Ok(Some(message)) = tokio::time::timeout(super::GIVE_UP, socket.next()).await {
        if matches!(message, Ok(Message::Close(_)) | Err(_)) {
            closed = true;
            break;
        }
    }
    assert!(closed, "One closed the link");
    link_mode(&mut owner, &id, "offline", 10).await;

    // Known-good control: the same agent links again and an ordinary frame keeps the link.
    let mut socket = raw(&base, &token).await.unwrap();
    socket
        .send(Message::Binary(hello("raw-boot").encode().unwrap().into()))
        .await
        .unwrap();
    let _ = socket.next().await.unwrap().unwrap();
    let ping = Frame::Ping(ever_one_node_proto::frame::Ping::default());
    socket
        .send(Message::Binary(ping.encode().unwrap().into()))
        .await
        .unwrap();
    link_mode(&mut owner, &id, "ws", 10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server_view(&mut owner, &id).await["link"]["mode"], "ws");
    drop(socket);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A reverse proxy that passes plain HTTP and refuses every WebSocket upgrade, as a strict
/// corporate proxy does. Returns its base URL.
async fn proxy_without_websockets(upstream: String) -> String {
    use axum::body::Body;
    use axum::extract::{Request, State};
    use axum::response::Response;

    async fn forward(State(upstream): State<String>, request: Request) -> Response {
        let refused = |status: StatusCode| {
            Response::builder()
                .status(status)
                .body(Body::empty())
                .unwrap()
        };
        if request.headers().contains_key("upgrade") {
            return refused(StatusCode::FORBIDDEN);
        }
        let (parts, body) = request.into_parts();
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", axum::http::uri::PathAndQuery::as_str);
        let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
            return refused(StatusCode::BAD_REQUEST);
        };
        let mut forwarded = reqwest::Client::new()
            .request(parts.method, format!("{upstream}{path}"))
            .body(bytes);
        for name in ["authorization", "content-type"] {
            if let Some(value) = parts.headers.get(name) {
                forwarded = forwarded.header(name, value);
            }
        }
        match forwarded.send().await {
            Ok(answer) => {
                let status = answer.status();
                let content_type = answer.headers().get("content-type").cloned();
                let body = answer.bytes().await.unwrap_or_default();
                let mut response = Response::builder().status(status);
                if let Some(content_type) = content_type {
                    response = response.header("content-type", content_type);
                }
                response.body(Body::from(body)).unwrap()
            }
            Err(_) => refused(StatusCode::BAD_GATEWAY),
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let router = axum::Router::new().fallback(forward).with_state(upstream);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

/// A-H04-6: with `WebSocket` upgrades blocked the agent falls back to long-poll on its own,
/// and the link carries the same commands and batches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_websockets_blocked_the_agent_links_over_long_poll() {
    let scratch = std::env::temp_dir().join(format!("one-link-poll-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkpoll")).await;
    let (id, token) = server(&app, &mut owner).await;
    let sinks = Arc::new(Counting::default());
    slot::<NodeSinks>(&app).add(sinks.clone());
    let commands = slot::<NodeCommands>(&app);

    // The proxy refuses the upgrade (known-bad control for the WebSocket path)…
    let proxy = proxy_without_websockets(base.clone()).await;
    assert_eq!(raw(&proxy, &token).await.err(), Some(403));
    // …so an agent left to choose (`auto`) ends up on long-poll.
    let node = agent(&proxy, &token, Transport::Auto, &scratch);
    let view = link_mode(&mut owner, &id, "long-poll", 30).await;
    assert_eq!(view["facts"]["kernel"], "6.8.0-e2e");
    assert_eq!(commands.link(&id).await.unwrap().unwrap().mode, "long-poll");

    let facts = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), format!("e2e:{id}:poll")),
        )
        .await
        .unwrap();
    assert_eq!(facts.done().unwrap()["hostname"], "node-1");
    node.outbox.logs(vec![line("over http"), line("too")]);
    node.outbox.metrics(vec![sample()]);
    until("the batches over long-poll", || {
        sinks.lines.load(Ordering::SeqCst) == 2 && sinks.samples.load(Ordering::SeqCst) == 1
    })
    .await;
    // An idle fallback link stays up: both sides keep sending within the liveness interval.
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(
        server_view(&mut owner, &id).await["link"]["mode"],
        "long-poll"
    );
    assert!(
        commands
            .send(
                &id,
                CommandRequest::new("facts", json!({}), "e2e:poll:after-idle")
            )
            .await
            .is_ok()
    );

    node.stop().await;
    link_mode(&mut owner, &id, "offline", 10).await;

    // Known-good control: without the proxy the same agent setting gets the WebSocket.
    let direct = agent(&base, &token, Transport::Auto, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    direct.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
    let _ = PathBuf::new();
}

/// A-H04-20 and decision 8a: a revoked node's link closes at once, its handshake and its
/// certificate requests are refused from then on, and the commands that reached it before were
/// signed by One (A-H04-8 end to end: the agent pinned One's key and checked every one).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_node_is_closed_and_never_links_again() {
    let scratch = std::env::temp_dir().join(format!("one-link-revoke-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkrevoke")).await;
    let (id, token) = server(&app, &mut owner).await;
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    let commands = slot::<NodeCommands>(&app);
    assert_eq!(
        commands.link(&id).await.unwrap().unwrap().identity,
        "certificate"
    );
    // The agent pinned One's command key and runs a command One signed.
    let signed = commands
        .send(
            &id,
            CommandRequest::new("facts", json!({}), format!("e2e:{id}:signed")),
        )
        .await;
    assert!(signed.is_ok(), "{signed:?}");

    // Another person cannot revoke this team's server.
    let mut stranger = app.sign_in(&unique("linkstranger")).await;
    let (status, _) = stranger
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/revoke"),
            Some(json!({})),
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(server_view(&mut owner, &id).await["link"]["mode"], "ws");

    // The owner revokes it: the link closes now and the node is unreachable.
    let (status, body) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/revoke"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = link_mode(&mut owner, &id, "offline", 10).await;
    assert!(view["identity"]["revoked_at"].is_string(), "{view}");
    assert_eq!(
        commands
            .send(&id, CommandRequest::new("facts", json!({}), "e2e:revoked"))
            .await,
        Err(CommandError::Unreachable(id.clone()))
    );
    // The handshake is refused, with the token alone or a certificate…
    let frame = answer_to(&base, &token, hello("after-revoke")).await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::REVOKED),
        "{frame:?}"
    );
    // …and no certificate is issued to it again.
    let late = ever_one_runner_agent::identity::Identity::load(None);
    let refused = late.enroll(&reqwest::Client::new(), &base, &token).await;
    assert!(
        refused.as_ref().is_err_and(|e| e.contains("403")),
        "{refused:?}"
    );
    // The agent that was linked stays out.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        server_view(&mut owner, &id).await["link"]["mode"],
        "offline"
    );
    node.stop().await;

    // Known-good control: another server of the same team still links.
    let (other, other_token) = {
        let (status, server) = owner
            .call(
                Method::POST,
                "/v1/compute/servers",
                Some(json!({ "name": "node-2" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{server}");
        (
            server["id"].as_str().unwrap().to_owned(),
            server["token"].as_str().unwrap().to_owned(),
        )
    };
    let fine = agent(&base, &other_token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &other, "ws", 20).await;
    fine.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Decision 8a: a `cluster-agent` server (spec H07's in-cluster agent) links like any node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_agent_server_links_like_a_node() {
    let scratch = std::env::temp_dir().join(format!("one-link-cluster-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkcluster")).await;
    let (id, token) = server(&app, &mut owner).await;
    sqlx::query("UPDATE p_compute.servers SET kind = 'cluster-agent' WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    let view = link_mode(&mut owner, &id, "ws", 20).await;
    assert_eq!(view["kind"], "cluster-agent");
    assert_eq!(view["identity"]["certified"], true, "{view}");
    // Known-bad control: a kind the column does not know is refused.
    let unknown = sqlx::query("UPDATE p_compute.servers SET kind = 'mystery' WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await;
    assert!(unknown.is_err());
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A `probes` event with one reading of `disk`.
fn disk_reading(status: &str) -> Frame {
    Frame::Event(ever_one_node_proto::frame::Event {
        kind: ever_one_node_proto::probe::EVENT.to_owned(),
        at_ms: 0,
        task: None,
        data: json!({ "readings": [
            { "probe": "disk", "status": status, "detail": { "free_mib": 700 } },
            { "probe": "clock", "status": "pass" },
        ] }),
    })
}

/// The health of the team's node target (the team has one server).
async fn node_health(owner: &mut Client) -> Value {
    let (_, targets) = owner
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "node")
        .map_or(Value::Null, |t| t["health"].clone())
}

async fn checkups(app: &App, server: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM one_outbox
          WHERE event_type = 'compute.node_checkup' AND data->>'server' = $1",
    )
    .bind(server)
    .fetch_one(app.inspect())
    .await
    .unwrap()
}

/// Waits until the server's disk probe has failed `n` readings in a row.
async fn until_failing(app: &App, server: &str, n: i32) {
    let mut kept = None;
    for _ in 0..super::looks(25) {
        kept = sqlx::query_scalar::<_, i32>(
            "SELECT readings FROM p_compute.host_findings WHERE server_id = $1 AND probe = 'disk'",
        )
        .bind(server)
        .fetch_optional(app.inspect())
        .await
        .unwrap();
        if kept == Some(n) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never {n} failing readings: {kept:?}");
}

/// Moves the first reading of the disk probe's failing run to `seconds` from now.
async fn first_failed(app: &App, server: &str, seconds: i32) {
    let moved = sqlx::query(
        "UPDATE p_compute.host_findings SET first_at = now() + make_interval(secs => $2)
          WHERE server_id = $1 AND probe = 'disk'",
    )
    .bind(server)
    .bind(f64::from(seconds))
    .execute(app.inspect())
    .await
    .unwrap();
    assert_eq!(moved.rows_affected(), 1);
}

/// A-H04-18 and decision 17a: a probe finding flips the node's health only after 5 readings over
/// at least 30 s, and then the node's reconcile program is told once (`checkup`); a flapping
/// probe never does; a passing reading clears it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_finding_counts_after_thirty_seconds_and_a_flapping_one_never_does() {
    let scratch = std::env::temp_dir().join(format!("one-link-probes-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkprobes")).await;
    let (id, token) = server(&app, &mut owner).await;
    let mut socket = raw(&base, &token).await.unwrap();
    let mut send = async |frame: Frame| {
        socket
            .send(Message::Binary(frame.encode().unwrap().into()))
            .await
            .unwrap();
    };
    send(hello("probe-boot")).await;
    link_mode(&mut owner, &id, "ws", 10).await;
    assert_eq!(node_health(&mut owner).await, "healthy");

    // Flapping: failing and passing by turns, never five in a row.
    for i in 0..8 {
        send(disk_reading(if i % 2 == 0 { "fail" } else { "pass" })).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(node_health(&mut owner).await, "healthy");
    assert_eq!(checkups(&app, &id).await, 0);

    // Failing steadily: five readings within thirty seconds are not enough. However long the
    // machine takes between two of them, they are: the first one's time is moved ahead.
    for n in 1..=5 {
        send(disk_reading("fail")).await;
        until_failing(&app, &id, n).await;
        if n == 1 {
            first_failed(&app, &id, 60).await;
        }
    }
    assert_eq!(node_health(&mut owner).await, "healthy");
    assert_eq!(server_view(&mut owner, &id).await["findings"], json!([]));
    // The sixth, more than thirty seconds after the first, counts: degraded, the finding shown,
    // one checkup.
    first_failed(&app, &id, -31).await;
    send(disk_reading("fail")).await;
    let mut health = Value::Null;
    for _ in 0..super::looks(100) {
        health = node_health(&mut owner).await;
        if health == "degraded" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(health, "degraded");
    let view = server_view(&mut owner, &id).await;
    assert_eq!(view["findings"][0]["probe"], "disk", "{view}");
    assert_eq!(view["findings"][0]["detail"]["free_mib"], 700, "{view}");
    assert_eq!(checkups(&app, &id).await, 1);
    // More failing readings tell nobody again.
    send(disk_reading("fail")).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(checkups(&app, &id).await, 1, "one checkup per finding");

    // A passing reading clears it: healthy again, and the reconcile program is told.
    send(disk_reading("pass")).await;
    for _ in 0..super::looks(100) {
        health = node_health(&mut owner).await;
        if health == "healthy" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(health, "healthy");
    assert_eq!(server_view(&mut owner, &id).await["findings"], json!([]));
    assert_eq!(checkups(&app, &id).await, 2);
    drop(socket);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The team's node target as the API shows it (the team has one server).
async fn node_target(owner: &mut Client) -> Value {
    let (_, targets) = owner
        .call(Method::GET, "/v1/compute/targets?scope=workspace", None)
        .await;
    targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["kind"] == "node")
        .cloned()
        .unwrap_or_default()
}

/// Spec 025 decision 18: a person labels a server and gives it roles; its node target carries those
/// labels and Ever One's `ever.*` ones; a server group is a saved selector that answers the servers
/// it selects, within the workspace only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn labels_roles_and_server_groups_select_servers() {
    let scratch = std::env::temp_dir().join(format!("one-groups-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("groups")).await;
    let (id, _token) = server(&app, &mut owner).await;
    let labels = format!("/v1/compute/servers/{id}/labels");

    let (status, body) = owner
        .call(
            Method::PUT,
            &labels,
            Some(json!({ "labels": { "tier": "prod", "zone": "a" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // `null` removes a label; a label the change does not name stays.
    let (_, body) = owner
        .call(
            Method::PUT,
            &labels,
            Some(json!({ "labels": { "zone": null } })),
        )
        .await;
    assert_eq!(body["labels"], json!({ "tier": "prod" }));
    // Ever One's labels and malformed ones are refused, and change nothing.
    for bad in [
        json!({ "labels": { "ever.region": "x" } }),
        json!({ "labels": { "tier": "pr od" } }),
        json!({ "labels": { "tier": 3 } }),
    ] {
        let (status, body) = owner.call(Method::PUT, &labels, Some(bad.clone())).await;
        assert!(status.is_client_error(), "{bad}: {status} {body}");
    }
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{id}/roles"),
            Some(json!({ "roles": ["run", "build"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let view = server_view(&mut owner, &id).await;
    assert_eq!(view["labels"], json!({ "tier": "prod" }), "{view}");
    assert_eq!(view["roles"], json!(["build", "run"]), "{view}");
    // The node target carries the server's labels and `ever.role=builder`.
    let target = node_target(&mut owner).await;
    assert_eq!(target["labels"]["tier"], "prod", "{target}");
    assert_eq!(target["labels"]["ever.role"], "builder", "{target}");

    // Groups: saved selectors, each answering what it selects now.
    let group = |name: &str| format!("/v1/compute/server-groups/{name}");
    for (name, selector, members) in [
        ("prod", "tier=prod", json!([id])),
        ("builders", "ever.role=builder,tier!=test", json!([id])),
        ("staging", "tier=staging", json!([])),
    ] {
        let (status, body) = owner
            .call(
                Method::PUT,
                &group(name),
                Some(json!({ "selector": selector })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["servers"], members, "{name}: {body}");
    }
    let (status, body) = owner
        .call(
            Method::PUT,
            &group("broken"),
            Some(json!({ "selector": "tier=pr od" })),
        )
        .await;
    assert!(status.is_client_error(), "{status} {body}");
    let (_, list) = owner
        .call(Method::GET, "/v1/compute/server-groups", None)
        .await;
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["builders", "prod", "staging"]);
    // Relabelling moves the server between groups.
    owner
        .call(
            Method::PUT,
            &labels,
            Some(json!({ "labels": { "tier": "staging" } })),
        )
        .await;
    let (_, list) = owner
        .call(Method::GET, "/v1/compute/server-groups", None)
        .await;
    let staging = list
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["name"] == "staging")
        .unwrap()
        .clone();
    assert_eq!(staging["servers"], json!([id]), "{list}");
    let (status, _) = owner.call(Method::DELETE, &group("staging"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = owner.call(Method::DELETE, &group("staging"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Another team sees none of this team's groups, and cannot label its server.
    let mut stranger = app.sign_in(&unique("groupsother")).await;
    let (_, theirs) = stranger
        .call(Method::GET, "/v1/compute/server-groups", None)
        .await;
    assert_eq!(theirs, json!([]), "{theirs}");
    let (status, _) = stranger
        .call(
            Method::PUT,
            &labels,
            Some(json!({ "labels": { "x": "y" } })),
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A-H04-15: with three replicas of Ever One on one database, a command issued in replica A for a
/// node linked to replica B arrives once and its answer returns; a resent key is answered from the
/// record. When B is gone (its heartbeat stale) the command is `Unreachable`; once the agent links
/// to C the same call completes through C.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_reaches_a_node_linked_to_another_replica() {
    let scratch = std::env::temp_dir().join(format!("one-relay-{}", ulid::Ulid::new()));
    let Some(a) = served_app(&scratch.join("a"), json!({})).await else {
        return;
    };
    let Some(b) = served_app(&scratch.join("b"), json!({})).await else {
        return;
    };
    let Some(c) = served_app(&scratch.join("c"), json!({})).await else {
        return;
    };
    let mut owner = a.sign_in(&unique("relay")).await;
    let (id, token) = server(&a, &mut owner).await;
    let from_a = slot::<NodeCommands>(&a);
    // Not linked anywhere yet.
    assert_eq!(
        from_a
            .send(&id, CommandRequest::new("facts", json!({}), "relay:0"))
            .await,
        Err(CommandError::Unreachable(id.clone()))
    );

    let on_b = agent(&base(&b), &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    // A sees B's link, as B recorded it…
    let mut info = None;
    for _ in 0..super::looks(100) {
        info = from_a.link(&id).await.unwrap();
        if info.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let info = info.expect("A sees the link B holds");
    assert!(info.supports("facts"), "{info:?}");
    // …and a command from A reaches the node through B, and its answer comes back.
    let answer = from_a
        .send(&id, CommandRequest::new("facts", json!({}), "relay:1"))
        .await
        .unwrap();
    let Answer::Done { value, replayed } = answer else {
        panic!("done");
    };
    assert_eq!(
        (value["hostname"].as_str(), replayed),
        (Some("node-1"), false)
    );
    // The same key again: answered from the record, nothing sent twice.
    let again = from_a
        .send(&id, CommandRequest::new("facts", json!({}), "relay:1"))
        .await
        .unwrap();
    assert!(
        matches!(again, Answer::Done { replayed: true, .. }),
        "{again:?}"
    );
    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_compute.node_commands WHERE server_id = $1 AND idempotency_key = 'relay:1'",
    )
    .bind(&id)
    .fetch_one(a.inspect())
    .await
    .unwrap();
    assert_eq!(rows, 1, "one row per key");
    // A refusal travels back as a refusal.
    let refused = from_a
        .send(
            &id,
            CommandRequest::new("engine.info", json!({}), "relay:2"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&refused, CommandError::Refused { code, .. } if code == "not_found"),
        "{refused:?}"
    );

    // B "dies": its heartbeat goes stale. A no longer routes to it.
    let b_replica: String =
        sqlx::query_scalar("SELECT replica_id FROM p_compute.links WHERE server_id = $1")
            .bind(&id)
            .fetch_one(a.inspect())
            .await
            .unwrap();
    on_b.stop().await;
    sqlx::query("UPDATE p_compute.replicas SET seen_at = now() - interval '1 hour' WHERE id = $1")
        .bind(&b_replica)
        .execute(a.inspect())
        .await
        .unwrap();
    assert_eq!(
        from_a
            .send(&id, CommandRequest::new("facts", json!({}), "relay:3"))
            .await,
        Err(CommandError::Unreachable(id.clone()))
    );
    // The agent links to C: the same key now completes through C.
    let on_c = agent(&base(&c), &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    let mut through_c = Err(CommandError::Unreachable(id.clone()));
    // The agent's reconnect back-off and C's link record take a few seconds on a loaded host.
    for _ in 0..super::looks(100) {
        through_c = from_a
            .send(&id, CommandRequest::new("facts", json!({}), "relay:3"))
            .await;
        if through_c.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        matches!(through_c, Ok(Answer::Done { .. })),
        "{through_c:?}"
    );
    let holder: String =
        sqlx::query_scalar("SELECT replica_id FROM p_compute.links WHERE server_id = $1")
            .bind(&id)
            .fetch_one(a.inspect())
            .await
            .unwrap();
    assert_ne!(holder, b_replica, "C holds the link now");
    on_c.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A-H04-10 and decision 15: staff publish a signed release; it rolls out in waves to the linked
/// nodes on its channel (a pinned node is left out). A wave whose nodes come back with the new
/// version lets the next one start; a wave whose node does not halts the rollout, naming it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollout_goes_in_waves_and_halts_on_a_wave_that_does_not_come_back() {
    use base64::Engine as _;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use sqlx::Row as _;
    let rng = ring::rand::SystemRandom::new();
    let release_key =
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref()).unwrap();
    let public =
        base64::engine::general_purpose::STANDARD.encode(release_key.public_key().as_ref());
    let scratch = std::env::temp_dir().join(format!("one-rollout-{}", ulid::Ulid::new()));
    let Some(app) = served_app(
        &scratch,
        json!({ "compute": { "agent_release_public_key": public, "rollout_wave_timeout_s": 3600 } }),
    )
    .await
    else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("rollout")).await;
    let (first, token) = server(&app, &mut owner).await;
    let mut nodes = vec![(first, token)];
    for name in ["node-2", "node-3"] {
        let (status, s) = owner
            .call(
                Method::POST,
                "/v1/compute/servers",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{s}");
        nodes.push((
            s["id"].as_str().unwrap().to_owned(),
            s["token"].as_str().unwrap().to_owned(),
        ));
    }
    let mut agents = Vec::new();
    for (id, token) in &nodes {
        agents.push(agent(&base, token, Transport::WebSocket, &scratch.join(id)));
        link_mode(&mut owner, id, "ws", 20).await;
    }
    // A rollout covers the whole installation: these nodes follow `edge`, which no other test's
    // servers do, so servers linked by tests running alongside stay out of its waves.
    for (id, _) in &nodes[..2] {
        let (status, body) = owner
            .call(
                Method::PUT,
                &format!("/v1/compute/servers/{id}/agent"),
                Some(json!({ "channel": "edge" })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // The third node stays on its version.
    let pinned = nodes[2].0.clone();
    let (status, body) = owner
        .call(
            Method::PUT,
            &format!("/v1/compute/servers/{pinned}/agent"),
            Some(json!({ "channel": "edge", "pin": "0.0.1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        server_view(&mut owner, &pinned).await["agent"]["pin"],
        "0.0.1"
    );

    // A version of this run only: releases are kept per installation, and the database is too.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let version_text = format!("9.9.{stamp}");
    let version = version_text.as_str();
    let arch = std::env::consts::ARCH;
    let sha256 = "ab".repeat(32);
    let message = ever_one_node_proto::release::release_message(version, arch, &sha256);
    let release = json!({
        "version": version, "arch": arch, "channel": "edge", "url": "https://releases.invalid/ever-node",
        "sha256": sha256,
        "signature": base64::engine::general_purpose::STANDARD.encode(release_key.sign(&message).as_ref()),
    });
    // Only staff publish.
    let (status, _) = owner
        .call(
            Method::POST,
            "/v1/compute/agent-releases",
            Some(release.clone()),
        )
        .await;
    assert!(status.is_client_error(), "{status}");
    let mut sam = super::targets::staff(&app).await;
    let (status, published) = sam
        .call(Method::POST, "/v1/compute/agent-releases", Some(release))
        .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    let (rollout, program) = (
        published["rollout"].as_str().unwrap().to_owned(),
        published["program"].as_str().unwrap().to_owned(),
    );

    // Drive the rollout. The first wave's node "comes back" with the new version (its row says
    // so, as after a restart); the second wave's does not, and its time is over at once: the moment
    // it was sent is moved back. A wave has an hour, so no wave's time ends by itself.
    let mut first_wave = None;
    let mut row = Value::Null;
    for _ in 0..super::looks(250) {
        app.drive_program(&program).await;
        let r = sqlx::query(
            "SELECT status, wave, nodes, halted_reason FROM p_compute.agent_rollouts WHERE id = $1",
        )
        .bind(&rollout)
        .fetch_one(app.inspect())
        .await
        .unwrap();
        row = json!({
            "status": r.get::<String, _>("status"),
            "wave": r.get::<i32, _>("wave"),
            "nodes": r.get::<Value, _>("nodes"),
            "reason": r.get::<Option<String>, _>("halted_reason"),
        });
        if row["wave"] == 0
            && first_wave.is_none()
            && row["nodes"].as_array().is_some_and(|n| n.len() == 1)
        {
            let node = row["nodes"][0].as_str().unwrap().to_owned();
            sqlx::query("UPDATE p_compute.servers SET agent_version = $2 WHERE id = $1")
                .bind(&node)
                .bind(version)
                .execute(app.inspect())
                .await
                .unwrap();
            first_wave = Some(node);
        }
        if row["wave"] == 1 {
            sqlx::query(
                "UPDATE one_program SET state = jsonb_set(state, '{sent_at_ms}', '0')
                  WHERE id = $1 AND label = 'watch' AND status = 'waiting'",
            )
            .bind(&program)
            .execute(app.inspect())
            .await
            .unwrap();
        }
        if row["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let first_wave = first_wave.expect("a first wave of one node");
    assert_eq!(row["status"], "halted", "{row}");
    assert_eq!(row["wave"], 1, "the second wave halted: {row}");
    let second = row["nodes"][0].as_str().unwrap().to_owned();
    assert_ne!(second, first_wave);
    assert_ne!(second, pinned, "the pinned node is never in a wave");
    assert_ne!(first_wave, pinned);
    assert!(row["reason"].as_str().unwrap().contains(&second), "{row}");
    let (_, listed) = sam
        .call(Method::GET, "/v1/compute/agent-rollouts", None)
        .await;
    let mine = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == rollout)
        .cloned()
        .unwrap();
    assert_eq!(
        (mine["status"].as_str(), mine["version"].as_str()),
        (Some("halted"), Some(version))
    );
    for a in agents {
        a.stop().await;
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A-H04-11 over the link: `compute.servers.uninstall` answers the plan on a dry run (nothing
/// changes), then removes exactly what the installer recorded on the host and keeps everything
/// else; a server of another team cannot be uninstalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_shows_its_plan_and_removes_only_what_was_installed() {
    let scratch = std::env::temp_dir().join(format!("one-uninstall-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("uninstall")).await;
    let (id, token) = server(&app, &mut owner).await;
    // The host as the binary installer leaves it, and a file of the person's own.
    let root = scratch.join("host");
    for (path, text) in [
        (
            "etc/ever-one/artefacts",
            "unit ever-one-agent.service\nfile /usr/local/bin/ever-node\ndir /etc/ever-one\n",
        ),
        ("etc/ever-one/agent.env", "ONE_AGENT_URL=x\n"),
        ("usr/local/bin/ever-node", "binary"),
        ("srv/app/data.db", "the person's"),
    ] {
        let p = root.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    let path = format!("/v1/compute/servers/{id}/uninstall");

    let (status, body) = owner
        .call(Method::POST, &path, Some(json!({ "dry_run": true })))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let plan = body["result"]["plan"].as_array().unwrap().clone();
    let named: Vec<(&str, &str)> = plan
        .iter()
        .map(|s| (s["act"].as_str().unwrap(), s["name"].as_str().unwrap()))
        .collect();
    assert_eq!(
        named,
        [
            ("remove", "/usr/local/bin/ever-node"),
            ("remove", "/etc/ever-one"),
            ("stop", "ever-one-agent.service"),
        ],
        "{body}"
    );
    assert!(
        root.join("usr/local/bin/ever-node").exists(),
        "a dry run changes nothing"
    );

    // Another team cannot uninstall it; a wrong choice is refused.
    let mut stranger = app.sign_in(&unique("uninstallother")).await;
    let (status, _) = stranger.call(Method::POST, &path, Some(json!({}))).await;
    assert!(status.is_client_error(), "{status}");
    let (status, _) = owner
        .call(Method::POST, &path, Some(json!({ "workloads": "some" })))
        .await;
    assert!(status.is_client_error(), "{status}");

    let (status, body) = owner
        .call(
            Method::POST,
            &path,
            Some(json!({ "workloads": "keep", "request": "u-1" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["dry_run"], false, "{body}");
    assert!(!root.join("usr/local/bin/ever-node").exists());
    assert!(!root.join("etc/ever-one").exists());
    assert!(
        root.join("srv/app/data.db").exists(),
        "the person's files stay"
    );
    // The same request again reads the same answer, and nothing runs twice.
    let (_, again) = owner
        .call(
            Method::POST,
            &path,
            Some(json!({ "workloads": "keep", "request": "u-1" })),
        )
        .await;
    assert_eq!(again["result"], body["result"]);
    node.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The console's asks of H04: one server by id, and its link history (up, down and refused,
/// with the reason), newest first, kept per team.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_is_read_by_id_with_its_link_history() {
    let scratch = std::env::temp_dir().join(format!("one-history-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("history")).await;
    let (id, token) = server(&app, &mut owner).await;
    let one = format!("/v1/compute/servers/{id}");
    let history = format!("/v1/compute/servers/{id}/link-history");

    let (status, view) = owner.call(Method::GET, &one, None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        (view["id"].as_str(), view["link"]["mode"].as_str()),
        (Some(id.as_str()), Some("offline"))
    );
    let (status, _) = owner
        .call(Method::GET, "/v1/compute/servers/srv_nope", None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its page reads its tasks by its own id: they are its node target's (spec 040 decision 26).
    let target = node_target(&mut owner).await["id"].clone();
    let (status, tasks) = owner
        .call(Method::GET, &format!("/v1/jobs/servers/{id}/tasks"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{tasks}");
    assert_eq!(tasks["server"], target, "{tasks}");
    assert_eq!(tasks["jobs"].as_array().map(Vec::len), Some(2), "{tasks}");
    let mut other = app.sign_in(&unique("history-other")).await;
    let (status, hidden) = other
        .call(Method::GET, &format!("/v1/jobs/servers/{id}/tasks"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    let (_, empty) = owner.call(Method::GET, &history, None).await;
    assert_eq!(empty["events"], json!([]), "{empty}");

    // The agent links and stops: up, then down with its goodbye.
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    node.stop().await;
    link_mode(&mut owner, &id, "offline", 10).await;
    // A hand-written agent with the token only is refused now the server has a certificate.
    let frame = answer_to(&base, &token, hello("token-only")).await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::IDENTITY),
        "{frame:?}"
    );

    let mut events = Value::Null;
    for _ in 0..super::looks(100) {
        let (_, body) = owner.call(Method::GET, &history, None).await;
        events = body["events"].clone();
        if events.as_array().is_some_and(|e| e.len() >= 3) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let kinds: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["refused", "down", "up"], "{events}");
    assert!(
        events[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("identity:"),
        "{events}"
    );
    assert_eq!(events[1]["reason"], "bye: shutdown", "{events}");
    assert_eq!(
        (events[2]["mode"].as_str(), events[2]["reason"].as_str()),
        (Some("ws"), Some("certificate")),
        "{events}"
    );
    assert!(events[2]["at"].is_string() && events[2]["agent_version"].is_string());
    let (_, newest) = owner
        .call(Method::GET, &format!("{history}?limit=1"), None)
        .await;
    assert_eq!(newest["events"].as_array().unwrap().len(), 1);

    // Another team sees neither the server nor its history.
    let mut stranger = app.sign_in(&unique("historyother")).await;
    for path in [&one, &history] {
        let (status, _) = stranger.call(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Calls the action `name` as `owner`: its status and answer.
async fn act(owner: &mut Client, name: &str, input: Value) -> (StatusCode, Value) {
    owner
        .call(
            Method::POST,
            &format!("/v1/actions/{name}"),
            Some(json!({ "input": input })),
        )
        .await
}

/// The newest reason the link of `server` went down, from its history.
async fn last_down(app: &App, server: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT reason FROM p_compute.server_link_events
          WHERE server_id = $1 AND event = 'down' ORDER BY id DESC LIMIT 1",
    )
    .bind(server)
    .fetch_optional(app.inspect())
    .await
    .unwrap()
}

/// What One answers an agent process `boot` that says it is alive.
async fn beat(base: &str, token: &str, boot: &str) -> u16 {
    let answer = reqwest::Client::new()
        .post(format!("{base}/v1/compute/agent/heartbeat"))
        .bearer_auth(token)
        .json(&json!({ "boot": boot }))
        .send()
        .await
        .unwrap();
    answer.status().as_u16()
}

/// What One answers an agent process `boot` that asks for jobs and waits `wait` seconds for them.
async fn poll_jobs(base: &str, token: &str, boot: &str, wait: u8) -> u16 {
    let answer = reqwest::Client::new()
        .get(format!(
            "{base}/v1/compute/agent/jobs?wait={wait}&boot={boot}"
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    answer.status().as_u16()
}

/// Queues a job for server `id` as no deployment would, without an environment: the process it is
/// handed to hears nothing of it, and it is `exited` then.
async fn queue_job(app: &App, id: &str) -> String {
    let job = unique("job");
    sqlx::query("INSERT INTO p_compute.server_jobs (id, server_id, kind) VALUES ($1, $2, 'test')")
        .bind(&job)
        .bind(id)
        .execute(app.inspect())
        .await
        .unwrap();
    job
}

/// The state of the job `job`.
async fn job_state(app: &App, job: &str) -> String {
    sqlx::query_scalar("SELECT state FROM p_compute.server_jobs WHERE id = $1")
        .bind(job)
        .fetch_one(app.inspect())
        .await
        .unwrap()
}

/// An agent restarts while requests of the old process are still on their way. The goodbye frees
/// the server, a heartbeat arrives after it, a poll for jobs is still open, and the next process
/// links all the same and gets the jobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_of_an_agent_that_said_goodbye_takes_the_server_back() {
    let scratch = std::env::temp_dir().join(format!("one-late-beat-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("latebeat")).await;
    let (id, token) = server(&app, &mut owner).await;
    let mut socket = raw(&base, &token).await.unwrap();
    socket
        .send(Message::Binary(hello("old").encode().unwrap().into()))
        .await
        .unwrap();
    link_mode(&mut owner, &id, "ws", 20).await;
    assert_eq!(beat(&base, &token, "old").await, 200, "control");
    let open = {
        let (base, token) = (base.clone(), token.clone());
        tokio::spawn(async move { poll_jobs(&base, &token, "old", 25).await })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bye = Frame::Bye(Bye::new(Bye::SHUTDOWN, "the agent is stopping"));
    socket
        .send(Message::Binary(bye.encode().unwrap().into()))
        .await
        .unwrap();
    link_mode(&mut owner, &id, "offline", 20).await;
    assert_eq!(
        last_down(&app, &id).await,
        Some(format!("bye: {}", Bye::SHUTDOWN))
    );

    assert_eq!(beat(&base, &token, "old").await, 409);
    let ended = tokio::time::timeout(super::GIVE_UP, open).await;
    assert_eq!(ended.unwrap().unwrap(), 409, "the poll that was open");
    let job = queue_job(&app, &id).await;
    assert_eq!(poll_jobs(&base, &token, "old", 0).await, 409);
    assert_eq!(job_state(&app, &job).await, "queued");
    let frame = answer_to(&base, &token, hello("new")).await;
    assert!(matches!(&frame, Frame::Welcome(_)), "{frame:?}");
    assert_eq!(poll_jobs(&base, &token, "new", 0).await, 200);
    assert_eq!(job_state(&app, &job).await, "exited", "handed over");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An agent crashes and is back at once. It is refused while the old process may still be alive:
/// it is handed no job, and its polls for jobs are no sign of life of that one. 90 seconds after
/// the crash it links.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_that_is_refused_does_not_keep_the_crashed_one_alive() {
    let scratch = std::env::temp_dir().join(format!("one-crashed-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("crashed")).await;
    let (id, token) = server(&app, &mut owner).await;
    let mut socket = raw(&base, &token).await.unwrap();
    socket
        .send(Message::Binary(hello("crashed").encode().unwrap().into()))
        .await
        .unwrap();
    link_mode(&mut owner, &id, "ws", 20).await;
    drop(socket);
    link_mode(&mut owner, &id, "offline", 20).await;
    let frame = answer_to(&base, &token, hello("back")).await;
    assert!(
        matches!(&frame, Frame::Bye(bye) if bye.code == Bye::REPLACED),
        "{frame:?}"
    );

    let heard = async |seconds: Option<i32>| -> i32 {
        if let Some(seconds) = seconds {
            sqlx::query(
                "UPDATE p_compute.servers SET last_seen_at = now() - make_interval(secs => $2)
                  WHERE id = $1",
            )
            .bind(&id)
            .bind(f64::from(seconds))
            .execute(app.inspect())
            .await
            .unwrap();
        }
        sqlx::query_scalar(
            "SELECT extract(epoch FROM now() - last_seen_at)::int FROM p_compute.servers
              WHERE id = $1",
        )
        .bind(&id)
        .fetch_one(app.inspect())
        .await
        .unwrap()
    };
    heard(Some(60)).await;
    let job = queue_job(&app, &id).await;
    assert_eq!(poll_jobs(&base, &token, "back", 0).await, 409);
    assert_eq!(job_state(&app, &job).await, "queued");
    assert!(heard(None).await >= 60, "no sign of life of the crashed");
    assert_eq!(poll_jobs(&base, &token, "crashed", 0).await, 200, "control");
    assert_eq!(job_state(&app, &job).await, "exited", "handed over");
    assert!(heard(None).await < 60, "its own poll is one");

    heard(Some(91)).await;
    assert_eq!(poll_jobs(&base, &token, "back", 0).await, 200);
    assert!(heard(None).await >= 91, "no sign of life of the crashed");
    let frame = answer_to(&base, &token, hello("back")).await;
    assert!(matches!(&frame, Frame::Welcome(_)), "{frame:?}");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// "The old token stops working" holds for a link already open with it. The rotate closes it at
/// once (`token_replaced` in its history), the old token opens no link again, and the new one does
/// (control).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotate_closes_the_link_open_with_the_old_token_which_never_links_again() {
    let scratch = std::env::temp_dir().join(format!("one-link-rotate-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("linkrotate")).await;
    let (id, token) = server(&app, &mut owner).await;
    let node = agent(&base, &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;

    let (status, issued) = act(
        &mut owner,
        "compute.servers.token.rotate",
        json!({ "server": id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    let fresh = issued["token"].as_str().unwrap().to_owned();
    link_mode(&mut owner, &id, "offline", 10).await;
    assert_eq!(
        last_down(&app, &id).await.as_deref(),
        Some("token_replaced")
    );
    // The old token opens no link: refused at the upgrade, and the agent that held it stays out.
    assert_eq!(raw(&base, &token).await.err(), Some(401));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        server_view(&mut owner, &id).await["link"]["mode"],
        "offline"
    );
    node.stop().await;

    // Control: the new token links.
    let renewed = agent(&base, &fresh, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    renewed.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The same across replicas: a rotate taken by replica A closes the link replica B holds, within
/// B's 15-second look at the server (the path a revocation takes, decision 8a).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rotate_on_one_replica_closes_the_link_another_replica_holds() {
    let scratch = std::env::temp_dir().join(format!("one-rotate-relay-{}", ulid::Ulid::new()));
    let Some(a) = served_app(&scratch.join("a"), json!({})).await else {
        return;
    };
    let Some(b) = served_app(&scratch.join("b"), json!({})).await else {
        return;
    };
    let mut owner = a.sign_in(&unique("rotaterelay")).await;
    let (id, token) = server(&a, &mut owner).await;
    let on_b = agent(&base(&b), &token, Transport::WebSocket, &scratch);
    link_mode(&mut owner, &id, "ws", 20).await;
    // A holds no link for it: B does. A finds B's link only once B's heartbeat is in
    // `p_compute.replicas` (its first beat 2 s after boot, then every 10 s, a lost write only
    // logged), so A looks until it does, as `a_command_reaches_a_node_linked_to_another_replica`
    // does. Read once, it can be too early: "A sees B's link".
    let from_a = slot::<NodeCommands>(&a);
    let mut info = None;
    for _ in 0..super::looks(100) {
        info = from_a.link(&id).await.unwrap();
        if info.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        info.is_some_and(|info| info.mode == "ws"),
        "A sees B's link"
    );

    let (status, issued) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/token"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    link_mode(&mut owner, &id, "offline", 45).await;
    assert_eq!(last_down(&a, &id).await.as_deref(), Some("token_replaced"));
    assert_eq!(raw(&base(&b), &token).await.err(), Some(401));
    on_b.stop().await;
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An unexpired enrolment (cloud-init's, or the one the SSH bootstrap installs with) is a way to a
/// new token: a rotate ends it, so it mints none afterwards (control: the same enrolment on a
/// server that was not rotated is exchanged for a token).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enrolment_issued_before_a_rotate_cannot_be_used_after_it() {
    let scratch = std::env::temp_dir().join(format!("one-rotate-enrol-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let base = base(&app);
    let mut owner = app.sign_in(&unique("rotateenrol")).await;
    let (rotated, _) = server(&app, &mut owner).await;
    let (status, other) = owner
        .call(
            Method::POST,
            "/v1/compute/servers",
            Some(json!({ "name": "node-2" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let kept = other["id"].as_str().unwrap().to_owned();
    // Each server gets an enrolment valid for an hour (One keeps its hash only).
    let enrolment = |id: &str| format!("enrol-e2e-{id}");
    for id in [&rotated, &kept] {
        sqlx::query(
            "UPDATE p_compute.servers
                SET enroll_hash = $2, enroll_expires_at = now() + interval '1 hour'
              WHERE id = $1",
        )
        .bind(id)
        .bind(ever_one_auth::tokens::hash(&enrolment(id)))
        .execute(app.inspect())
        .await
        .unwrap();
    }
    let (status, issued) = act(
        &mut owner,
        "compute.servers.token.rotate",
        json!({ "server": rotated }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{issued}");

    let enrol = |id: String| {
        let base = base.clone();
        async move {
            reqwest::Client::new()
                .post(format!("{base}/v1/compute/agent/enroll"))
                .bearer_auth(enrolment(&id))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(enrol(rotated.clone()).await, 401, "the rotate ended it");
    assert_eq!(enrol(kept.clone()).await, 200, "control: not rotated");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A server the platform manages itself runs in the platform's own account, where the person cannot
/// restart its agent; a new token would leave it offline. The action refuses it, saying why and
/// what to do instead, and changes nothing; the REST route keeps what it does (the console warns
/// before it calls it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rotate_action_refuses_a_managed_server_and_the_route_still_rotates() {
    let scratch = std::env::temp_dir().join(format!("one-rotate-managed-{}", ulid::Ulid::new()));
    let Some(app) = served_app(&scratch, json!({})).await else {
        return;
    };
    let mut owner = app.sign_in(&unique("rotatemanaged")).await;
    let (id, _) = server(&app, &mut owner).await;
    sqlx::query("UPDATE p_compute.servers SET kind = 'managed' WHERE id = $1")
        .bind(&id)
        .execute(app.inspect())
        .await
        .unwrap();
    let pool = app.inspect().clone();
    let hash = || {
        let (pool, id) = (pool.clone(), id.clone());
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT token_hash FROM p_compute.servers WHERE id = $1",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let before = hash().await;
    let (status, refused) = act(
        &mut owner,
        "compute.servers.token.rotate",
        json!({ "server": id }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let detail = refused["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("managed") && detail.contains("offline") && detail.contains("instead"),
        "why, and what to do instead: {refused}"
    );
    assert!(refused.get("token").is_none(), "{refused}");
    assert_eq!(hash().await, before, "nothing changed");

    // The REST route keeps what it does today.
    let (status, issued) = owner
        .call(
            Method::POST,
            &format!("/v1/compute/servers/{id}/token"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    assert_ne!(hash().await, before, "the route rotated it");
    let _ = std::fs::remove_dir_all(&scratch);
}
