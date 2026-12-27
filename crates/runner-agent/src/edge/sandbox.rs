//! The edge on a real Caddy, in `tools/edge-sandbox` (spec 027 / H06): the conformance scenarios
//! (A-H06-1, HTTP), a certificate by HTTP-01 from the local ACME server (A-H06-2), the admin
//! API on its socket only (A-H06-6), a wiped node serving the certificate One kept without a
//! new order (A-H06-12), and the `platform` gate through the agent's gate socket (A-H06-14). Each
//! runs when `EDGE_SANDBOX_NAME` is set (`test.sh` sets it, one test at a time: they share the
//! sandbox's Caddy). With `EDGE_SANDBOX_EDGE_IMAGE` naming an image built from
//! `deploy/docker/edge/Dockerfile`, the edge runs it with its modules on, and the layer-4
//! scenarios run too (decision 16), with scenario 7 ([`postgres`]: `psql` with
//! `sslmode=verify-full` to a TLS Postgres on a node port) when `EDGE_SANDBOX_POSTGRES_IMAGE`
//! names its image too.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_edge_api::conformance::{EdgeHarness, L4Mode, L4Request, TestRequest, TestResponse};
use ever_one_edge_api::{
    AcmeSettings, CertificateBundle, EdgeProvider, EdgeSettings, EdgeState, HttpRoute, L4Protocol,
    Tls, Upstream,
};
use ever_one_edge_caddy::{CaddyEdge, Modules, UnixAdmin};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::Start as _;
use super::container::{CaddyStart, Config, IMAGE};
use crate::engine::Engine as _;
use crate::engine::docker::DockerEngine;

#[cfg(target_os = "linux")]
mod app_gateway;
mod postgres;
mod tunnel;

/// The sandbox `up.sh` made, from the environment `test.sh` passes.
#[derive(Debug, Clone)]
struct Sandbox {
    name: String,
    http_port: u16,
    https_port: u16,
    directory: String,
    management: String,
    ca: String,
    run_volume: String,
    data_volume: String,
    /// The edge's own image (with its modules), when the run names one; the stock one otherwise.
    edge_image: Option<String>,
}

fn var(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} (tools/edge-sandbox/test.sh sets it)"))
}

fn sandbox() -> Option<Sandbox> {
    let name = std::env::var("EDGE_SANDBOX_NAME").ok()?;
    Some(Sandbox {
        name,
        http_port: var("EDGE_SANDBOX_HTTP_PORT").parse().unwrap(),
        https_port: var("EDGE_SANDBOX_HTTPS_PORT").parse().unwrap(),
        directory: var("EDGE_SANDBOX_ACME_DIRECTORY"),
        management: var("EDGE_SANDBOX_ACME_MANAGEMENT"),
        ca: std::fs::read_to_string(var("EDGE_SANDBOX_ACME_CA_FILE")).unwrap(),
        run_volume: var("EDGE_SANDBOX_RUN_VOLUME"),
        data_volume: var("EDGE_SANDBOX_DATA_VOLUME"),
        edge_image: std::env::var("EDGE_SANDBOX_EDGE_IMAGE")
            .ok()
            .filter(|i| !i.is_empty()),
    })
}

impl Sandbox {
    fn config(&self) -> Config {
        Config {
            name: format!("{}-edge", self.name),
            image: self.edge_image.clone().unwrap_or_else(|| IMAGE.into()),
            run_dir: PathBuf::from("/sandbox/run"),
            run_source: self.run_volume.clone(),
            run_in_edge: "/run/ever-edge".into(),
            data_dir: PathBuf::from("/sandbox/data"),
            data_source: self.data_volume.clone(),
            edge_gid: None,
        }
    }

    fn settings(&self) -> EdgeSettings {
        EdgeSettings {
            acme: Some(AcmeSettings {
                directory_roots_pem: Some(self.ca.clone()),
                ..AcmeSettings::at(&self.directory)
            }),
            http3: true,
            http_port: self.http_port,
            https_port: self.https_port,
        }
    }

    fn engine() -> Arc<DockerEngine> {
        Arc::new(DockerEngine::connect(Path::new(&var("ONE_ENGINE_SOCKET"))).unwrap())
    }

    /// The sandbox's Caddy, started by the agent's own start, and a fresh provider for it.
    async fn caddy(&self) -> Arc<CaddyEdge> {
        let config = self.config();
        let admin = Arc::new(UnixAdmin::new(config.layout().admin_socket()));
        CaddyStart::new(Self::engine(), admin.clone(), config.clone())
            .start()
            .await
            .unwrap();
        let modules = Modules {
            rate_limit: self.edge_image.is_some(),
            layer4: self.edge_image.is_some(),
        };
        Arc::new(CaddyEdge::new(admin, config.layout()).with_modules(modules))
    }

    /// Removes the sandbox's Caddy, so the next [`Sandbox::caddy`] starts one.
    async fn remove_caddy(&self) {
        let engine = Self::engine();
        let name = self.config().name;
        for c in engine.containers().await.unwrap() {
            if c.name == name {
                let _ = engine.stop(&c.id, 2).await;
                engine.remove(&c.id).await.unwrap();
            }
        }
    }

    /// A client that sends `host` to the edge on this machine, trusting the local ACME server's
    /// issuing root.
    async fn client(&self, host: &str) -> reqwest::Client {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .resolve(host, SocketAddr::from(([127, 0, 0, 1], 0)));
        if let Some(root) = self.issuing_root().await {
            builder = builder.add_root_certificate(root);
        }
        builder.build().unwrap()
    }

    /// The ACME server's issuing root (it makes a new one each start).
    async fn issuing_root(&self) -> Option<reqwest::Certificate> {
        let ca = reqwest::Certificate::from_pem(self.ca.as_bytes()).ok()?;
        let management = reqwest::Client::builder()
            .add_root_certificate(ca)
            .build()
            .ok()?;
        let pem = management
            .get(format!("{}/roots/0", self.management))
            .send()
            .await
            .ok()?
            .text()
            .await
            .ok()?;
        reqwest::Certificate::from_pem(pem.as_bytes()).ok()
    }
}

/// An echo upstream on this machine (the conformance protocol): `upstream=<name>`, `path=…`,
/// and the `x-` request headers; besides, the cookies, and an `x_` header, which many apps read as
/// the one written with `-`.
async fn echo(name: &str) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let name = name.to_owned();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let name = name.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") && head.len() < 65_536 {
                    if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let mut lines = text.split("\r\n");
                let path = lines
                    .next()
                    .and_then(|l| l.split(' ').nth(1))
                    .unwrap_or("/")
                    .to_owned();
                let mut headers: Vec<(String, String)> = Vec::new();
                let mut length = 0_usize;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim().to_ascii_lowercase();
                        let v = v.trim().to_owned();
                        if k == "content-length" {
                            length = v.parse().unwrap_or(0);
                        }
                        if k.starts_with("x-") || k.starts_with("x_") || k == "cookie" {
                            headers.push((k, v));
                        }
                    }
                }
                let mut rest = vec![0_u8; length];
                let _ = stream.read_exact(&mut rest).await;
                // A slow answer keeps the request in flight (decision 3a's counts).
                if path.starts_with("/slow") {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                headers.sort();
                let mut body = format!("upstream={name}\npath={path}\n");
                for (k, v) in headers {
                    let _ = writeln!(body, "header:{k}={v}");
                }
                let status: u16 = path
                    .strip_prefix("/status/")
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(200);
                let answer = format!(
                    "HTTP/1.1 {status} Echo\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    address
}

/// A layer-4 echo upstream on this machine (the conformance protocol): `upstream=<name>` and a
/// line break, then what it receives (TCP: every byte until the client finishes; UDP: each
/// datagram, answered with one).
async fn l4_echo(name: &str, protocol: L4Protocol) -> SocketAddr {
    let hello = format!("upstream={name}\n").into_bytes();
    if protocol == L4Protocol::Udp {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = vec![0_u8; 65_536];
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                let mut answer = hello.clone();
                answer.extend_from_slice(&buf[..n]);
                let _ = socket.send_to(&answer, from).await;
            }
        });
        return address;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hello = hello.clone();
            tokio::spawn(async move {
                let (mut read, mut write) = stream.into_split();
                if write.write_all(&hello).await.is_ok() {
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                }
                let _ = write.shutdown().await;
            });
        }
    });
    address
}

/// The CA the layer-4 scenarios' certificates come from, which their TLS client trusts.
struct TestCa(rcgen::CertifiedIssuer<'static, rcgen::KeyPair>);

impl TestCa {
    fn new() -> Self {
        let mut params = rcgen::CertificateParams::default();
        // A name of its own: a leaf issued under the same name (rcgen's default) looks
        // self-issued to OpenSSL, which then does not build the chain (scenario 7's `psql`).
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Ever One edge sandbox CA");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let key = rcgen::KeyPair::generate().unwrap();
        Self(rcgen::CertifiedIssuer::self_signed(params, key).unwrap())
    }

    fn certificate(&self, id: &str, hosts: &[&str]) -> CertificateBundle {
        let names: Vec<String> = hosts.iter().map(|h| (*h).to_owned()).collect();
        let mut params = rcgen::CertificateParams::new(names.clone()).unwrap();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            hosts.first().copied().unwrap_or(id),
        );
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = params.signed_by(&key, &self.0).unwrap();
        CertificateBundle {
            id: id.to_owned(),
            hosts: names,
            chain_pem: format!("{}{}", leaf.pem(), self.0.pem()),
            key_pem: key.serialize_pem(),
            deliver_to: Vec::new(),
        }
    }

    fn client(&self) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.0.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    }
}

/// What came back from a node port: everything read until the edge or the upstream closed, or
/// `None` when nothing came back within the time a scenario waits.
async fn l4_send(ca: &TestCa, request: &L4Request) -> Option<String> {
    let wait = Duration::from_secs(5);
    let edge = SocketAddr::from(([127, 0, 0, 1], request.port));
    if request.protocol == L4Protocol::Udp {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.ok()?;
        socket.send_to(&request.payload, edge).await.ok()?;
        let mut buf = vec![0_u8; 65_536];
        let (n, _) = tokio::time::timeout(wait, socket.recv_from(&mut buf))
            .await
            .ok()?
            .ok()?;
        return Some(String::from_utf8_lossy(&buf[..n]).into_owned());
    }
    let mut stream = tokio::time::timeout(wait, tokio::net::TcpStream::connect(edge))
        .await
        .ok()?
        .ok()?;
    let sni = rustls::pki_types::ServerName::try_from(request.sni.clone().unwrap_or_default());
    let mut answer = Vec::new();
    let exchange = async {
        match (request.mode, sni) {
            (L4Mode::Plain, _) => {
                stream.write_all(&request.payload).await?;
                stream.shutdown().await?;
                stream.read_to_end(&mut answer).await
            }
            (L4Mode::Tls, Ok(sni)) => {
                let connector = tokio_rustls::TlsConnector::from(ca.client());
                let mut tls = connector.connect(sni, stream).await?;
                tls.write_all(&request.payload).await?;
                tls.shutdown().await?;
                tls.read_to_end(&mut answer).await
            }
            (L4Mode::ClientHello, Ok(sni)) => {
                // The handshake's first flight, as bytes: what a TLS client sends first.
                let mut client = rustls::ClientConnection::new(ca.client(), sni)
                    .map_err(std::io::Error::other)?;
                let mut hello = Vec::new();
                client.write_tls(&mut hello)?;
                stream.write_all(&hello).await?;
                stream.shutdown().await?;
                stream.read_to_end(&mut answer).await
            }
            (_, Err(e)) => Err(std::io::Error::other(e)),
        }
    };
    // A connection closed or cut short: what it answered before still counts, and nothing is no
    // answer.
    let _ended = tokio::time::timeout(wait, exchange).await;
    (!answer.is_empty()).then(|| String::from_utf8_lossy(&answer).into_owned())
}

/// Caddy under the conformance scenarios.
struct CaddyHarness {
    sandbox: Sandbox,
    edge: Arc<CaddyEdge>,
    ca: Arc<TestCa>,
}

async fn harness() -> Option<CaddyHarness> {
    let sandbox = sandbox()?;
    let edge = sandbox.caddy().await;
    Some(CaddyHarness {
        sandbox,
        edge,
        ca: Arc::new(TestCa::new()),
    })
}

#[async_trait]
impl EdgeHarness for CaddyHarness {
    fn provider(&self) -> &dyn EdgeProvider {
        self.edge.as_ref()
    }

    async fn upstream(&self, name: &str) -> Upstream {
        let address = echo(name).await;
        Upstream {
            process: format!("res_{name}/web"),
            port: address.port(),
            address: Some(address.to_string()),
        }
    }

    async fn request(&self, request: TestRequest) -> TestResponse {
        let port = if request.scheme == "https" {
            self.sandbox.https_port
        } else {
            self.sandbox.http_port
        };
        let client = self.sandbox.client(&request.host).await;
        let url = format!(
            "{}://{}:{port}{}",
            request.scheme, request.host, request.path
        );
        let method = reqwest::Method::from_bytes(request.method.as_bytes()).unwrap();
        let mut builder = client.request(method, url).body(request.body);
        for (k, v) in &request.headers {
            builder = builder.header(k, v);
        }
        let response = builder.send().await.unwrap();
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(k, v)| {
                let mut value = v.to_str().unwrap_or_default().to_owned();
                // The edge answers on the sandbox's ports; the scenarios speak of the standard
                // ones.
                if k.as_str() == "location" {
                    value = value
                        .replace(&format!(":{}", self.sandbox.https_port), "")
                        .replace(&format!(":{}", self.sandbox.http_port), "");
                }
                (k.as_str().to_owned(), value)
            })
            .collect();
        TestResponse {
            status,
            headers,
            body: response.text().await.unwrap_or_default(),
        }
    }

    fn settings(&self) -> EdgeSettings {
        self.sandbox.settings()
    }

    fn layer4(&self) -> bool {
        self.sandbox.edge_image.is_some()
    }

    /// The sandbox's layer-4 ports: its port base + 200 and up (`up.sh`).
    fn l4_port(&self, n: u16) -> u16 {
        self.sandbox.http_port + 120 + n
    }

    async fn l4_upstream(&self, name: &str, protocol: L4Protocol) -> Upstream {
        let address = l4_echo(name, protocol).await;
        Upstream {
            process: format!("res_{name}/{}", protocol.as_str()),
            port: address.port(),
            address: Some(address.to_string()),
        }
    }

    async fn l4_request(&self, request: L4Request) -> Option<String> {
        l4_send(&self.ca, &request).await
    }

    async fn l4_certificate(&self, id: &str, hosts: &[&str]) -> CertificateBundle {
        self.ca.certificate(id, hosts)
    }
}

ever_one_edge_api::edge_conformance!(harness());

/// The ports listening on this network stack (TCP, UDP), from `/proc/net`.
fn listening() -> (BTreeSet<u16>, BTreeSet<u16>) {
    let read = |files: &[&str], state: &str| -> BTreeSet<u16> {
        let mut out = BTreeSet::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.get(3) == Some(&state)
                    && let Some(port) = cols
                        .get(1)
                        .and_then(|a| a.rsplit(':').next())
                        .and_then(|p| u16::from_str_radix(p, 16).ok())
                {
                    out.insert(port);
                }
            }
        }
        out
    };
    (
        read(&["/proc/net/tcp", "/proc/net/tcp6"], "0A"),
        read(&["/proc/net/udp", "/proc/net/udp6"], "07"),
    )
}

/// A-H06-6: a started edge listens on its HTTP and HTTPS ports and nothing else; its admin API
/// is reached through the socket only (no TCP admin port, the default 2019 included).
#[tokio::test]
async fn the_admin_api_listens_on_its_socket_only() {
    let Some(sandbox) = sandbox() else {
        return;
    };
    sandbox.remove_caddy().await;
    let (tcp_before, udp_before) = listening();
    let edge = sandbox.caddy().await;
    let mut route = HttpRoute::new(
        "res_a/http",
        &["plain.test"],
        vec![Upstream {
            process: "res_a/web".into(),
            port: 9,
            address: Some("127.0.0.1:9".into()),
        }],
    );
    route.tls = Tls::None;
    edge.apply(&EdgeState {
        generation: 1,
        http_routes: vec![route],
        settings: sandbox.settings(),
        ..EdgeState::default()
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (tcp_after, udp_after) = listening();
    let tcp: BTreeSet<u16> = tcp_after.difference(&tcp_before).copied().collect();
    let udp: BTreeSet<u16> = udp_after.difference(&udp_before).copied().collect();
    let edge_ports = BTreeSet::from([sandbox.http_port, sandbox.https_port]);
    assert!(tcp.contains(&sandbox.http_port), "{tcp:?}");
    assert!(
        tcp.is_subset(&edge_ports),
        "TCP ports beyond the edge's: {tcp:?}"
    );
    assert!(
        udp.is_subset(&edge_ports),
        "UDP ports beyond the edge's: {udp:?}"
    );
    assert!(!tcp_after.contains(&2019), "no TCP admin port");
    let socket = sandbox.config().layout().admin_socket();
    assert!(socket.exists(), "the admin socket at {}", socket.display());
}

/// A-H06-2 (HTTP-01): a TLS host gets a certificate from the local ACME server, answers over
/// HTTPS with it, and the agent reads it back once to keep in One (decision 10a).
#[tokio::test]
async fn http_01_issues_a_certificate_from_the_local_acme_server() {
    let Some(h) = harness().await else {
        return;
    };
    let web = h.upstream("web").await;
    // A new host each run: the sandbox's data volume keeps what earlier runs obtained.
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let host = format!("h01-{}.test", &run[16..]);
    let mut route = HttpRoute::new("res_a/https", &[host.as_str()], vec![web]);
    route.tls = Tls::Acme;
    h.edge
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            settings: h.sandbox.settings(),
            ..EdgeState::default()
        })
        .await
        .unwrap();

    let mut status = Vec::new();
    for _ in 0..120 {
        status = h.edge.certificates().await.unwrap();
        if status.iter().any(|s| s.state == "issued") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let issued = status
        .iter()
        .find(|s| s.host == host)
        .unwrap_or_else(|| panic!("{status:?}"));
    assert_eq!(issued.state, "issued", "{status:?}");
    assert!(issued.not_after.unwrap() > 0);
    assert!(
        issued
            .issuer
            .as_deref()
            .unwrap_or_default()
            .contains("Pebble"),
        "{issued:?}"
    );

    let answer = h.request(TestRequest::get("https", &host, "/hello")).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(answer.echo("upstream"), Some("web"));

    let read_back = h.edge.issued().await.unwrap();
    assert_eq!(read_back.len(), 1);
    assert_eq!(read_back[0].host, host);
    assert!(read_back[0].key_pem.contains("PRIVATE KEY"));
    assert!(h.edge.issued().await.unwrap().is_empty(), "read back once");
}

/// One's side of the gate's asks, scripted (decision 4a): no token signs in, the
/// member's token passes, the viewer's is turned away, and the code `good` is the member's.
struct GateOne;

#[async_trait]
impl crate::link::Asker for GateOne {
    async fn ask(
        &self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, crate::link::AskError> {
        use ever_one_node_proto::runtime::{EDGE_GATE, EDGE_GATE_SESSION};
        match kind {
            EDGE_GATE => Ok(match payload["token"].as_str() {
                Some("member-token") => {
                    serde_json::json!({ "allow": true, "account": "acc_member" })
                }
                Some("viewer-token") => serde_json::json!({
                    "allow": false,
                    "reason": "this app lets in the roles admin; yours is viewer",
                }),
                _ => serde_json::json!({
                    "allow": false,
                    "location": "https://one.test/gate?host=gated.test&return=%2Fdashboard",
                }),
            }),
            EDGE_GATE_SESSION if payload["code"] == "good" => {
                Ok(serde_json::json!({ "token": "member-token", "max_age_s": 3600 }))
            }
            _ => Err(crate::link::AskError::Refused {
                code: "not_found".into(),
                message: "the sign-in code is unknown, used or past its minute".into(),
            }),
        }
    }
}

/// A route behind the `platform` gate on `gated.test`, applied to the sandbox's Caddy, with One
/// scripted ([`GateOne`]) behind the agent's gate socket and `/healthz` public. It is served over
/// HTTP behind a trusted edge (decision 11): the sandbox has no ACME here, and a gated route
/// without TLS of its own is refused. The gate listens until the guard is dropped.
async fn gated_route(h: &CaddyHarness) -> tokio_util::sync::DropGuard {
    // The agent's gate socket, in the run directory the sandbox's Caddy shares.
    let gate = Arc::new(super::gate::Gate::new(Arc::new(GateOne)));
    let cancel = tokio_util::sync::CancellationToken::new();
    let socket = h.sandbox.config().layout().gate_socket();
    // One left by an earlier test would look like this one, listening.
    let _ = std::fs::remove_file(&socket);
    tokio::spawn(super::gate::listen(socket.clone(), gate, cancel.clone()));
    for _ in 0..600 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut route = HttpRoute::new(
        "env_prod/res_gate/web",
        &["gated.test"],
        vec![h.upstream("gated").await],
    );
    route.auth = ever_one_edge_api::Auth::Platform {
        roles: vec!["admin".into()],
    };
    route.public_paths = vec!["/healthz".into()];
    route.tls = Tls::UpstreamTerminated {
        trusted: vec!["127.0.0.1/32".into()],
    };
    h.edge
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            settings: h.sandbox.settings(),
            ..EdgeState::default()
        })
        .await
        .unwrap();
    cancel.drop_guard()
}

/// A request to [`gated_route`]'s host.
fn gated_get(path: &str, headers: &[(&str, &str)]) -> TestRequest {
    let mut request = TestRequest::get("http", "gated.test", path);
    request.headers = headers
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    request
}

/// A-H06-14 (decision 4a) on a real Caddy: a route behind the `platform` gate asks
/// the agent's gate socket about every request (One scripted). An anonymous visitor is sent to
/// sign in, and the browser back from signing in gets the host's cookie. With it, a member
/// reaches the app, which hears the account from the agent and never from the client. A member
/// without the role is turned away, saying why. A public path is open to anyone, without an ask.
#[tokio::test]
async fn the_platform_gate_asks_the_agent_on_a_real_caddy() {
    let Some(h) = harness().await else {
        return;
    };
    let _listening = gated_route(&h).await;
    let get = gated_get;

    // Anonymous: sent to sign in; the app never sees the request.
    let anonymous = h.request(get("/dashboard", &[])).await;
    assert_eq!(anonymous.status, 302, "{anonymous:?}");
    assert_eq!(
        anonymous.headers.get("location").map(String::as_str),
        Some("https://one.test/gate?host=gated.test&return=%2Fdashboard")
    );
    assert_eq!(anonymous.echo("upstream"), None);
    // A public path: open to anyone.
    let health = h.request(get("/healthz", &[])).await;
    assert_eq!(health.status, 200, "{health:?}");
    assert_eq!(health.echo("upstream"), Some("gated"));

    // Back from signing in: the host's cookie, and on to the path asked for.
    let back = h
        .request(get(
            "/.ever/auth/callback?code=good&return=%2Fdashboard",
            &[],
        ))
        .await;
    assert_eq!(back.status, 302, "{back:?}");
    assert_eq!(
        back.headers.get("location").map(String::as_str),
        Some("/dashboard")
    );
    let cookie = back.headers.get("set-cookie").cloned().unwrap_or_default();
    assert!(
        cookie.starts_with("ever_gate=member-token;") && cookie.contains("HttpOnly"),
        "{cookie}"
    );
    let used = h
        .request(get("/.ever/auth/callback?code=used&return=%2F", &[]))
        .await;
    assert_eq!(used.status, 403, "{used:?}");

    // The member reaches the app, which hears the account from the agent, not the client.
    let member = h
        .request(get(
            "/dashboard",
            &[
                ("cookie", "ever_gate=member-token"),
                ("x-ever-account", "acc_forged"),
            ],
        ))
        .await;
    assert_eq!(member.status, 200, "{member:?}");
    assert_eq!(member.echo("upstream"), Some("gated"));
    assert_eq!(member.echo("header:x-ever-account"), Some("acc_member"));
    assert!(!member.body.contains("acc_forged"), "{}", member.body);

    // A member without the role: turned away, saying why.
    let viewer = h
        .request(get("/dashboard", &[("cookie", "ever_gate=viewer-token")]))
        .await;
    assert_eq!(viewer.status, 403, "{viewer:?}");
    assert!(viewer.body.contains("admin"), "{}", viewer.body);
    assert_eq!(viewer.echo("upstream"), None);
}

/// A-H67-3 (spec 088 decision 20) on a real Caddy: an app behind the gate never gets an account a
/// visitor made up, on a public path either and however the header's name is written, and never
/// gets the gate's cookie. Every other header and cookie reaches it unchanged.
#[tokio::test]
async fn a_gated_app_gets_no_forged_account_and_no_gate_cookie() {
    let Some(h) = harness().await else {
        return;
    };
    let _listening = gated_route(&h).await;

    // A public path, where nobody is asked: the visitor's own account header.
    for name in [
        "x-ever-account",
        "X-EVER-ACCOUNT",
        "x_ever_account",
        "x-ever_account",
        "x_ever-account",
    ] {
        let forged = h
            .request(gated_get(
                "/healthz",
                &[(name, "acc_forged"), ("x-kept", "yes")],
            ))
            .await;
        assert_eq!(forged.status, 200, "{forged:?}");
        assert_eq!(forged.echo("upstream"), Some("gated"));
        assert!(
            !forged.body.contains("acc_forged"),
            "{name} on a public path: {}",
            forged.body
        );
        assert_eq!(forged.echo("header:x-kept"), Some("yes"));
        // Behind the gate the app hears the agent's account only.
        let member = h
            .request(gated_get(
                "/dashboard",
                &[("cookie", "ever_gate=member-token"), (name, "acc_forged")],
            ))
            .await;
        assert_eq!(member.echo("header:x-ever-account"), Some("acc_member"));
        assert!(
            !member.body.contains("acc_forged"),
            "{name} behind the gate: {}",
            member.body
        );
    }

    // The gate's cookie, wherever it stands; the app's own stay as they were.
    for path in ["/healthz", "/dashboard"] {
        for (sent, kept) in [
            ("ever_gate=member-token", None),
            (
                "ever_gate=member-token; theme=dark; lang=en",
                Some("theme=dark; lang=en"),
            ),
            (
                "theme=dark; ever_gate=member-token; lang=en",
                Some("theme=dark; lang=en"),
            ),
            (
                "theme=dark; lang=en; ever_gate=member-token",
                Some("theme=dark; lang=en"),
            ),
            (
                "ever_gate=member-token; ever_gate=older; theme=dark",
                Some("theme=dark"),
            ),
            (
                "my_ever_gate=1; ever_gate=member-token; ever_gate2=2; q=ever_gate",
                Some("my_ever_gate=1; ever_gate2=2; q=ever_gate"),
            ),
        ] {
            let answer = h.request(gated_get(path, &[("cookie", sent)])).await;
            assert_eq!(answer.status, 200, "{path}, {sent}: {answer:?}");
            assert_eq!(answer.echo("header:cookie"), kept, "{path}, {sent}");
        }
        // Two lines of cookies, one of them the gate's alone: the other line still arrives.
        let two = h
            .request(gated_get(
                path,
                &[
                    ("cookie", "ever_gate=member-token"),
                    ("cookie", "theme=dark"),
                ],
            ))
            .await;
        assert_eq!(two.status, 200, "{two:?}");
        assert!(two.body.contains("theme=dark"), "{path}: {}", two.body);
        assert!(!two.body.contains("member-token"), "{path}: {}", two.body);
    }
}

/// One's side of the certificate asks for one host: it keeps `kept` and hands it back.
struct KeptByOne(ever_one_edge_api::IssuedCertificate);

#[async_trait]
impl crate::link::Asker for KeptByOne {
    async fn ask(
        &self,
        kind: &str,
        _payload: serde_json::Value,
    ) -> Result<serde_json::Value, crate::link::AskError> {
        match kind {
            ever_one_edge_api::kept::FETCH => Ok(serde_json::json!({
                "certificates": [self.0],
            })),
            ever_one_edge_api::kept::KEEP => Ok(serde_json::json!({ "kept": false })),
            other => Err(crate::link::AskError::NotAnswered(other.into())),
        }
    }
}

/// No readiness: the sandbox's upstreams carry their addresses.
struct NoReadiness;

#[async_trait]
impl super::Resolve for NoReadiness {
    async fn addresses(&self, _key: &str, _port: u16) -> Vec<String> {
        Vec::new()
    }
}

/// The DER of the first certificate in `pem`.
fn first_der(pem: &str) -> Vec<u8> {
    use base64::Engine as _;
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(body)
        .unwrap()
}

/// The certificate the edge serves for `host` (DER).
async fn served_certificate(h: &CaddyHarness, host: &str) -> Vec<u8> {
    let mut builder = reqwest::Client::builder()
        .tls_info(true)
        .timeout(Duration::from_secs(10))
        .resolve(host, SocketAddr::from(([127, 0, 0, 1], 0)));
    if let Some(root) = h.sandbox.issuing_root().await {
        builder = builder.add_root_certificate(root);
    }
    let response = builder
        .build()
        .unwrap()
        .get(format!("https://{host}:{}/", h.sandbox.https_port))
        .send()
        .await
        .unwrap();
    response
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(reqwest::tls::TlsInfo::peer_certificate)
        .map(<[u8]>::to_vec)
        .unwrap()
}

/// A-H06-12 (decision 10a): a node replaced with nothing stored (its proxy and its data gone)
/// takes One's kept certificate into Caddy's own store before serving the host. Caddy serves that
/// very certificate at once and orders none, and the agent does not hand it back to One.
#[tokio::test]
async fn a_wiped_node_serves_the_kept_certificate_without_a_new_order() {
    let Some(h) = harness().await else {
        return;
    };
    let web = h.upstream("web").await;
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let host = format!("kept-{}.test", &run[16..]);
    let mut route = HttpRoute::new("res_a/https", &[host.as_str()], vec![web]);
    route.tls = Tls::Acme;
    let state = EdgeState {
        generation: 1,
        http_routes: vec![route],
        settings: h.sandbox.settings(),
        ..EdgeState::default()
    };
    h.edge.apply(&state).await.unwrap();
    assert_eq!(issued(&h.edge, &host).await.state, "issued");
    let kept = h
        .edge
        .issued()
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.host == host)
        .unwrap();

    // The node is replaced: its proxy and everything Caddy stored are gone.
    h.sandbox.remove_caddy().await;
    std::fs::remove_dir_all(h.sandbox.config().data_dir.join("caddy")).unwrap();
    let caddy = h.sandbox.caddy().await;
    assert_eq!(caddy.holding(&host).await, None);
    let agent = super::Edge::new(caddy.clone(), Arc::new(NoReadiness), None);
    agent.set_asker(Arc::new(KeptByOne(kept.clone())));
    agent.apply(&state).await.unwrap();

    // Issued at once: the kept certificate, nothing ordered (a new order would take seconds and
    // bring another certificate).
    let status = caddy.certificates().await.unwrap();
    assert!(
        status.iter().any(|s| s.host == host && s.state == "issued"),
        "{status:?}"
    );
    let replaced = CaddyHarness {
        sandbox: h.sandbox.clone(),
        edge: caddy.clone(),
        ca: h.ca.clone(),
    };
    for _ in 0..2 {
        assert_eq!(
            served_certificate(&replaced, &host).await,
            first_der(&kept.chain_pem)
        );
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    assert_eq!(agent.sync_certificates().await.0, 0, "not handed back");
}

/// The certificate's status after an issuance of `host`, waiting at most a minute.
async fn issued(edge: &CaddyEdge, host: &str) -> ever_one_edge_api::CertificateStatus {
    let mut status = Vec::new();
    for _ in 0..120 {
        status = edge.certificates().await.unwrap();
        if status.iter().any(|s| s.host == host && s.state == "issued") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    status
        .into_iter()
        .find(|s| s.host == host)
        .unwrap_or_else(|| panic!("no status for {host}"))
}

/// Decision 8: a node whose port 80 is closed still gets its certificate, by TLS-ALPN-01; and the
/// HTTPS server offers HTTP/3 on UDP (A-H06-15's HTTP/3 part).
#[tokio::test]
async fn tls_alpn_01_issues_without_http_01_and_http_3_is_offered() {
    let Some(h) = harness().await else {
        return;
    };
    let web = h.upstream("web").await;
    let run = ulid::Ulid::new().to_string().to_lowercase();
    let host = format!("alpn-{}.test", &run[16..]);
    let mut route = HttpRoute::new("res_a/https", &[host.as_str()], vec![web]);
    route.tls = Tls::Acme;
    let mut settings = h.sandbox.settings();
    if let Some(acme) = settings.acme.as_mut() {
        acme.http_01 = false;
    }
    h.edge
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            settings,
            ..EdgeState::default()
        })
        .await
        .unwrap();
    let status = issued(&h.edge, &host).await;
    assert_eq!(status.state, "issued", "{status:?}");

    let answer = h.request(TestRequest::get("https", &host, "/")).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(answer.echo("upstream"), Some("web"));
    let alt_svc = answer.headers.get("alt-svc").cloned().unwrap_or_default();
    assert!(
        alt_svc.contains(&format!("h3=\":{}\"", h.sandbox.https_port)),
        "{alt_svc}"
    );
    assert!(
        listening().1.contains(&h.sandbox.https_port),
        "HTTP/3 listens on UDP"
    );
}

/// Decision 3a: a request in flight is counted on its upstream, and its access line reaches the
/// agent with the route and the upstream and without the query string.
#[tokio::test]
async fn access_lines_and_in_flight_counts_reach_the_agent() {
    let Some(h) = harness().await else {
        return;
    };
    let (lines, mut received) = tokio::sync::mpsc::channel(64);
    let cancel = tokio_util::sync::CancellationToken::new();
    let socket = h.sandbox.config().layout().access_socket();
    tokio::spawn(super::access::listen(
        socket,
        move |line| {
            let _ = lines.try_send(line);
        },
        cancel.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let slow = h.upstream("slow").await;
    let address = slow.address.clone().unwrap();
    let mut route = HttpRoute::new("res_a/http", &["logs.test"], vec![slow]);
    route.tls = Tls::None;
    h.edge
        .apply(&EdgeState {
            generation: 1,
            http_routes: vec![route],
            settings: h.sandbox.settings(),
            ..EdgeState::default()
        })
        .await
        .unwrap();

    let client = h.sandbox.client("logs.test").await;
    let url = format!(
        "http://logs.test:{}/slow/page?token=secret",
        h.sandbox.http_port
    );
    let ask = || {
        let (client, url) = (client.clone(), url.clone());
        tokio::spawn(async move { client.get(url).send().await.map(|r| r.status()) })
    };
    let mut request = ask();
    let mut counted = 0;
    for _ in 0..1_200 {
        let loads = h.edge.in_flight().await.unwrap();
        counted = loads
            .iter()
            .find(|l| l.address == address)
            .map_or(0, |l| l.in_flight);
        if counted > 0 {
            break;
        }
        // Answered before it was counted: the next one.
        if request.is_finished() {
            request = ask();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(counted, 1, "the request in flight is counted");
    assert_eq!(request.await.unwrap().unwrap().as_u16(), 200);

    // Caddy's writer to the socket redials at most every 10 s after a failed write, and drops
    // the line meanwhile: an earlier test's lines, with no one listening, may have just failed.
    // The same request is sent again until a line arrives.
    let mut line = None;
    for _ in 0..30 {
        if let Ok(got) = tokio::time::timeout(Duration::from_secs(4), received.recv()).await {
            line = got;
            break;
        }
        let client = h.sandbox.client("logs.test").await;
        let url = url.clone();
        tokio::spawn(async move {
            let _ = client.get(url).send().await;
        });
    }
    let line = line.expect("an access line within two minutes");
    cancel.cancel();
    assert_eq!(line.path, "/slow/page");
    assert_eq!(line.route, "res_a/http");
    assert_eq!(line.host, "logs.test");
    assert_eq!(line.status, 200);
    assert_eq!(line.upstream, address);
    assert!(line.duration_ms >= 1500, "{line:?}");
    assert!(!super::access::log_line(&line).text.contains("secret"));
}
