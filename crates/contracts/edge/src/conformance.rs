//! The scenarios every edge provider passes (A-H06-1), against a harness that runs the provider,
//! starts echo upstreams and sends requests to the edge. The in-memory [`crate::fake::FakeEdge`]
//! passes them in this crate; `edge-caddy` passes them against Caddy in the edge sandbox.
//!
//! **The echo upstream** answers every request `200` with a body of lines: `upstream=<name>`,
//! `path=<the path it received, query included>`, and `header:<name>=<value>` for each request
//! header whose name starts with `x-` (lower case, sorted). A path `/status/<code>` is answered
//! with that status instead, the same body.
//!
//! **[`UNREACHABLE`]** is an upstream address nothing listens on.
//!
//! **The layer-4 echo upstream** (decision 16) answers a TCP connection with `upstream=<name>`
//! and a line break, then every byte it receives (a PROXY header first, when the route sends one),
//! and closes when the client has finished sending. It answers a UDP datagram with one datagram:
//! the same line, then the datagram's bytes. A harness whose edge has no layer-4 support says so
//! ([`EdgeHarness::layer4`]), and the layer-4 scenarios that need it pass without running.

#![allow(
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    reason = "a scenario fails the way a test does: by panicking with what it saw"
)]

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::state::{
    CertificateBundle, EdgeSettings, EdgeState, HttpRoute, L4Protocol, L4Route, L4Tls, Maintenance,
    ProxyProtocol, Redirect, Tls, Upstream,
};
use crate::{EdgeError, EdgeProvider};

/// An upstream address nothing listens on: the edge's own 502.
pub const UNREACHABLE: &str = "127.0.0.1:1";

/// How a layer-4 test client speaks to a node port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum L4Mode {
    /// The payload as it is.
    Plain,
    /// A TLS handshake for the SNI name, trusting [`EdgeHarness::l4_certificate`]'s
    /// certificates, then the payload; the answer is what comes back inside TLS.
    Tls,
    /// A TLS `ClientHello` for the SNI name, sent as raw bytes; the answer is whatever comes back
    /// (through `passthrough`, the echo upstream's).
    ClientHello,
}

/// A connection (TCP) or a datagram (UDP) sent to a node port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L4Request {
    /// The node port.
    pub port: u16,
    /// TCP or UDP.
    pub protocol: L4Protocol,
    /// How the client speaks.
    pub mode: L4Mode,
    /// The SNI name, for [`L4Mode::Tls`] and [`L4Mode::ClientHello`].
    pub sni: Option<String>,
    /// What the client sends.
    pub payload: Vec<u8>,
}

impl L4Request {
    /// `payload` over a plain TCP connection.
    #[must_use]
    pub fn tcp(port: u16, payload: &[u8]) -> Self {
        Self {
            port,
            protocol: L4Protocol::Tcp,
            mode: L4Mode::Plain,
            sni: None,
            payload: payload.to_vec(),
        }
    }

    /// `payload` in one UDP datagram.
    #[must_use]
    pub fn udp(port: u16, payload: &[u8]) -> Self {
        Self {
            protocol: L4Protocol::Udp,
            ..Self::tcp(port, payload)
        }
    }

    /// `payload` over TLS for `sni`.
    #[must_use]
    pub fn tls(port: u16, sni: &str, payload: &[u8]) -> Self {
        Self {
            mode: L4Mode::Tls,
            sni: Some(sni.into()),
            ..Self::tcp(port, payload)
        }
    }

    /// A raw `ClientHello` for `sni`.
    #[must_use]
    pub fn client_hello(port: u16, sni: &str) -> Self {
        Self {
            mode: L4Mode::ClientHello,
            sni: Some(sni.into()),
            ..Self::tcp(port, &[])
        }
    }
}

/// A request sent to the edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRequest {
    /// `GET`, `POST`, …
    pub method: String,
    /// `http` or `https`.
    pub scheme: String,
    /// The `Host`.
    pub host: String,
    /// The path, with its query.
    pub path: String,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

impl TestRequest {
    /// `GET <scheme>://<host><path>`.
    #[must_use]
    pub fn get(scheme: &str, host: &str, path: &str) -> Self {
        Self {
            method: "GET".into(),
            scheme: scheme.into(),
            host: host.into(),
            path: path.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
}

/// What the edge answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestResponse {
    /// The status.
    pub status: u16,
    /// The headers (names lower case).
    pub headers: BTreeMap<String, String>,
    /// The body.
    pub body: String,
}

impl TestResponse {
    /// The echo upstream's `key=value` line, when it answered.
    #[must_use]
    pub fn echo(&self, key: &str) -> Option<&str> {
        self.body
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    }
}

/// A provider under test, with echo upstreams and a client.
#[async_trait]
pub trait EdgeHarness: Send + Sync {
    /// The provider.
    fn provider(&self) -> &dyn EdgeProvider;
    /// A running echo upstream called `name`, its address filled.
    async fn upstream(&self, name: &str) -> Upstream;
    /// Sends a request to the edge.
    async fn request(&self, request: TestRequest) -> TestResponse;
    /// The node settings every scenario's state carries (a sandbox's ports and test ACME
    /// directory; never a public issuer in a test).
    fn settings(&self) -> EdgeSettings {
        EdgeSettings::default()
    }
    /// Whether the edge serves layer-4 routes (an edge image with the layer-4 module).
    fn layer4(&self) -> bool {
        false
    }
    /// The `n`th node port the layer-4 scenarios may use.
    fn l4_port(&self, n: u16) -> u16 {
        20_000 + n
    }
    /// A running layer-4 echo upstream called `name`, its address filled.
    async fn l4_upstream(&self, name: &str, protocol: L4Protocol) -> Upstream {
        panic!("{name} ({protocol:?}): this harness has no layer-4 upstreams")
    }
    /// Sends a layer-4 request to the edge: what came back (lossy UTF-8), or `None` when the
    /// connection was refused or closed, or no datagram came back, without an answer.
    async fn l4_request(&self, request: L4Request) -> Option<String> {
        panic!("{request:?}: this harness sends no layer-4 requests")
    }
    /// A certificate with id `id` for `hosts`, which the harness's TLS client trusts.
    async fn l4_certificate(&self, id: &str, hosts: &[&str]) -> CertificateBundle {
        panic!("{id} for {hosts:?}: this harness makes no certificates")
    }
}

fn state(h: &dyn EdgeHarness, generation: u64, routes: Vec<HttpRoute>) -> EdgeState {
    EdgeState {
        generation,
        http_routes: routes,
        settings: h.settings(),
        ..EdgeState::default()
    }
}

/// A plain-HTTP route (the sandbox has no ACME in these scenarios).
fn route(id: &str, host: &str, path: &str, upstreams: Vec<Upstream>) -> HttpRoute {
    let mut r = HttpRoute::new(id, &[host], upstreams);
    r.path = path.into();
    r.tls = Tls::None;
    r
}

async fn apply(h: &dyn EdgeHarness, s: &EdgeState) {
    h.provider()
        .apply(s)
        .await
        .unwrap_or_else(|e| panic!("apply generation {}: {e}", s.generation));
}

/// A route answers from its upstream; an unknown host answers 404.
pub async fn a_route_serves_its_upstream(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    apply(
        h,
        &state(h, 1, vec![route("web/http", "web.test", "/", vec![web])]),
    )
    .await;
    let r = h
        .request(TestRequest::get("http", "web.test", "/hello?x=1"))
        .await;
    assert_eq!(r.status, 200, "{r:?}");
    assert_eq!(r.echo("upstream"), Some("web"));
    assert_eq!(r.echo("path"), Some("/hello?x=1"));
    let other = h.request(TestRequest::get("http", "other.test", "/")).await;
    assert_eq!(other.status, 404, "{other:?}");
}

/// The longest matching prefix wins; a prefix can be stripped or another added.
pub async fn path_prefixes_route_strip_and_add(h: &dyn EdgeHarness) {
    let (site, api, v2) = (
        h.upstream("site").await,
        h.upstream("api").await,
        h.upstream("v2").await,
    );
    let mut stripped = route("app/api", "app.test", "/api", vec![api]);
    stripped.strip_prefix = true;
    let mut added = route("app/v2", "app.test", "/two", vec![v2]);
    added.strip_prefix = true;
    added.add_prefix = Some("/v2".into());
    apply(
        h,
        &state(
            h,
            1,
            vec![
                route("app/site", "app.test", "/", vec![site]),
                stripped,
                added,
            ],
        ),
    )
    .await;
    let r = h
        .request(TestRequest::get("http", "app.test", "/api/users"))
        .await;
    assert_eq!(
        (r.echo("upstream"), r.echo("path")),
        (Some("api"), Some("/users"))
    );
    let r = h
        .request(TestRequest::get("http", "app.test", "/two/x"))
        .await;
    assert_eq!(
        (r.echo("upstream"), r.echo("path")),
        (Some("v2"), Some("/v2/x"))
    );
    let r = h
        .request(TestRequest::get("http", "app.test", "/apiary"))
        .await;
    assert_eq!(
        r.echo("upstream"),
        Some("site"),
        "a prefix is a path segment"
    );
}

/// Switching a route's upstreams sends new requests to the new ones (decision 2).
pub async fn upstreams_switch_without_a_new_state(h: &dyn EdgeHarness) {
    let (blue, green) = (h.upstream("blue").await, h.upstream("green").await);
    apply(
        h,
        &state(h, 1, vec![route("web/http", "web.test", "/", vec![blue])]),
    )
    .await;
    let r = h.request(TestRequest::get("http", "web.test", "/")).await;
    assert_eq!(r.echo("upstream"), Some("blue"));
    h.provider()
        .set_upstreams("web/http", &[green])
        .await
        .unwrap();
    let r = h.request(TestRequest::get("http", "web.test", "/")).await;
    assert_eq!(r.echo("upstream"), Some("green"));
    assert!(matches!(
        h.provider().set_upstreams("nope/http", &[]).await,
        Err(EdgeError::NotFound(_))
    ));
}

/// Redirect rules, request and response headers, `noindex` and HSTS.
pub async fn redirects_and_headers(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    let mut r = route("web/http", "web.test", "/", vec![web]);
    r.redirects.push(Redirect {
        from_path: "/old".into(),
        to: "/new".into(),
        status: 308,
    });
    r.headers
        .request_set
        .insert("X-From-Edge".into(), "yes".into());
    r.headers
        .response_set
        .insert("X-Frame-Options".into(), "DENY".into());
    r.noindex = true;
    r.hsts = true;
    apply(h, &state(h, 1, vec![r])).await;
    let moved = h
        .request(TestRequest::get("http", "web.test", "/old"))
        .await;
    assert_eq!(moved.status, 308, "{moved:?}");
    assert_eq!(
        moved.headers.get("location").map(String::as_str),
        Some("/new")
    );
    let ok = h.request(TestRequest::get("http", "web.test", "/")).await;
    assert_eq!(ok.echo("header:x-from-edge"), Some("yes"), "{ok:?}");
    assert_eq!(
        ok.headers.get("x-frame-options").map(String::as_str),
        Some("DENY")
    );
    assert_eq!(
        ok.headers.get("x-robots-tag").map(String::as_str),
        Some("noindex")
    );
    assert_eq!(
        ok.headers
            .get("strict-transport-security")
            .map(String::as_str),
        Some(crate::state::HSTS)
    );
}

/// While the maintenance flag is set, every path but the public ones answers 503 with
/// `Retry-After` without an upstream (decision 7a).
pub async fn maintenance_answers_without_upstreams(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    let mut r = route("web/http", "web.test", "/", vec![web]);
    r.maintenance = Some(Maintenance {
        page: "<p>Back soon</p>".into(),
        retry_after_s: 120,
    });
    r.public_paths.push("/hooks".into());
    apply(h, &state(h, 1, vec![r])).await;
    let down = h.request(TestRequest::get("http", "web.test", "/")).await;
    assert_eq!(down.status, 503, "{down:?}");
    assert_eq!(
        down.headers.get("retry-after").map(String::as_str),
        Some("120")
    );
    assert!(down.body.contains("Back soon"));
    let hook = h
        .request(TestRequest::get("http", "web.test", "/hooks/push"))
        .await;
    assert_eq!(hook.echo("upstream"), Some("web"), "{hook:?}");
}

/// Error pages (decision 7a) replace the body of an upstream's 502, 503 or 504 and of the edge's
/// own 502 when its upstream cannot be reached. A status without a page keeps its body, and a
/// page for another status is refused.
pub async fn error_pages_replace_bodies(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    let mut r = route("web/http", "web.test", "/", vec![web]);
    r.error_pages.insert(502, "<p>Down</p>".into());
    r.error_pages.insert(503, "<p>Busy</p>".into());
    let mut gone = route(
        "gone/http",
        "gone.test",
        "/",
        vec![Upstream {
            process: "res_gone/web".into(),
            port: 1,
            address: Some(UNREACHABLE.into()),
        }],
    );
    gone.error_pages.insert(502, "<p>Down</p>".into());
    apply(h, &state(h, 1, vec![r, gone])).await;
    let busy = h
        .request(TestRequest::get("http", "web.test", "/status/503"))
        .await;
    assert_eq!(busy.status, 503, "{busy:?}");
    assert!(busy.body.contains("Busy"), "{busy:?}");
    assert!(
        busy.headers
            .get("content-type")
            .is_some_and(|t| t.starts_with("text/html")),
        "{busy:?}"
    );
    let slow = h
        .request(TestRequest::get("http", "web.test", "/status/504"))
        .await;
    assert_eq!(slow.status, 504, "{slow:?}");
    assert_eq!(
        slow.echo("upstream"),
        Some("web"),
        "no page for 504: {slow:?}"
    );
    let down = h.request(TestRequest::get("http", "gone.test", "/")).await;
    assert_eq!(down.status, 502, "{down:?}");
    assert!(down.body.contains("Down"), "{down:?}");

    let web = h.upstream("web").await;
    let mut odd = route("web/http", "web.test", "/", vec![web]);
    odd.error_pages.insert(404, "<p>Gone</p>".into());
    assert!(matches!(
        h.provider().apply(&state(h, 2, vec![odd])).await,
        Err(EdgeError::Invalid(_))
    ));
}

/// A body over the route's limit is refused (413).
pub async fn bodies_over_the_limit_are_refused(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    let mut r = route("web/http", "web.test", "/", vec![web]);
    r.body_limit = 1024;
    apply(h, &state(h, 1, vec![r])).await;
    let mut big = TestRequest::get("http", "web.test", "/upload");
    big.method = "POST".into();
    big.body = vec![b'x'; 4096];
    assert_eq!(h.request(big).await.status, 413);
    let mut small = TestRequest::get("http", "web.test", "/upload");
    small.method = "POST".into();
    small.body = vec![b'x'; 100];
    assert_eq!(h.request(small).await.status, 200);
}

/// An older generation is refused; the one served is accepted again without a change; an
/// unservable state is refused and the served one stays.
pub async fn generations_guard_the_state(h: &dyn EdgeHarness) {
    let (one, two) = (h.upstream("one").await, h.upstream("two").await);
    apply(
        h,
        &state(
            h,
            5,
            vec![route("web/http", "web.test", "/", vec![two.clone()])],
        ),
    )
    .await;
    let older = h
        .provider()
        .apply(&state(
            h,
            4,
            vec![route("web/http", "web.test", "/", vec![one])],
        ))
        .await;
    assert!(
        matches!(
            older,
            Err(EdgeError::Stale {
                applied: 5,
                offered: 4
            })
        ),
        "{older:?}"
    );
    let same = h
        .provider()
        .apply(&state(
            h,
            5,
            vec![route("web/http", "web.test", "/", vec![two.clone()])],
        ))
        .await;
    assert!(same.is_ok(), "{same:?}");
    let twice = state(
        h,
        6,
        vec![
            route("a/http", "web.test", "/", vec![two.clone()]),
            route("b/http", "web.test", "/", vec![two.clone()]),
        ],
    );
    assert!(matches!(
        h.provider().apply(&twice).await,
        Err(EdgeError::Invalid(_))
    ));
    let r = h.request(TestRequest::get("http", "web.test", "/")).await;
    assert_eq!(r.echo("upstream"), Some("two"), "the served state stays");
}

/// A TLS host's plain-HTTP requests are redirected to HTTPS (decision 7).
pub async fn http_is_redirected_for_tls_hosts(h: &dyn EdgeHarness) {
    let web = h.upstream("web").await;
    let mut r = route("web/http", "secure.test", "/", vec![web]);
    r.tls = Tls::Acme;
    apply(h, &state(h, 1, vec![r])).await;
    let plain = h
        .request(TestRequest::get("http", "secure.test", "/a?b=1"))
        .await;
    assert!(matches!(plain.status, 301 | 308), "{plain:?}");
    assert_eq!(
        plain.headers.get("location").map(String::as_str),
        Some("https://secure.test/a?b=1")
    );
}

/// A layer-4 route on `port`, as plain as it gets.
fn l4(id: &str, port: u16, protocol: L4Protocol, upstreams: Vec<Upstream>) -> L4Route {
    L4Route {
        id: id.into(),
        node_port: port,
        protocol,
        tls: L4Tls::None,
        hosts: Vec::new(),
        ip_allow: Vec::new(),
        proxy_protocol: ProxyProtocol::None,
        upstreams,
        health: None,
    }
}

/// A TLS route for `host` on `port`.
fn l4_tls(id: &str, port: u16, host: &str, tls: L4Tls, upstream: Upstream) -> L4Route {
    L4Route {
        tls,
        hosts: vec![host.into()],
        ..l4(id, port, L4Protocol::Tcp, vec![upstream])
    }
}

fn l4_state(h: &dyn EdgeHarness, generation: u64, routes: Vec<L4Route>) -> EdgeState {
    EdgeState {
        l4_routes: routes,
        ..state(h, generation, Vec::new())
    }
}

/// The echo's answer `answer` came from `upstream` and carries `payload` last.
fn echoed(answer: Option<&String>, upstream: &str, payload: &str) {
    let answer = answer.unwrap_or_else(|| panic!("no answer from {upstream}"));
    assert!(
        answer.starts_with(&format!("upstream={upstream}\n")) && answer.ends_with(payload),
        "{answer:?}"
    );
}

/// Decision 16: a TCP route forwards the stream to its upstream, a PROXY header first when the
/// route asks for one; its upstreams switch without a new state; a port whose route is gone
/// answers nothing.
pub async fn tcp_routes_reach_their_upstream(h: &dyn EdgeHarness) {
    if !h.layer4() {
        return;
    }
    let (db_port, mq_port) = (h.l4_port(0), h.l4_port(1));
    let db = h.l4_upstream("db", L4Protocol::Tcp).await;
    let mq = h.l4_upstream("mq", L4Protocol::Tcp).await;
    let mut proxied = l4("mq/amqp", mq_port, L4Protocol::Tcp, vec![mq]);
    proxied.proxy_protocol = ProxyProtocol::V1;
    let mut s = l4_state(
        h,
        1,
        vec![l4("db/sql", db_port, L4Protocol::Tcp, vec![db]), proxied],
    );
    apply(h, &s).await;
    let plain = h.l4_request(L4Request::tcp(db_port, b"ping")).await;
    echoed(plain.as_ref(), "db", "ping");
    let with_header = h.l4_request(L4Request::tcp(mq_port, b"ping")).await;
    echoed(with_header.as_ref(), "mq", "ping");
    assert!(
        with_header
            .as_deref()
            .is_some_and(|a| a.starts_with("upstream=mq\nPROXY TCP")),
        "{with_header:?}"
    );

    // Another replica: switched without a new state (decision 3), as HTTP routes are.
    let replica = h.l4_upstream("db2", L4Protocol::Tcp).await;
    h.provider()
        .set_upstreams("db/sql", &[replica])
        .await
        .unwrap();
    let switched = h.l4_request(L4Request::tcp(db_port, b"ping")).await;
    echoed(switched.as_ref(), "db2", "ping");

    s.generation = 2;
    s.l4_routes.truncate(1);
    apply(h, &s).await;
    assert_eq!(h.l4_request(L4Request::tcp(mq_port, b"ping")).await, None);
    let still = h.l4_request(L4Request::tcp(db_port, b"pong")).await;
    echoed(still.as_ref(), "db", "pong");
}

/// Decision 16: TLS routes share a node port by SNI name. `terminate` ends TLS with the route's
/// certificate and forwards the plain stream; `passthrough` hands the client's TLS to the
/// upstream untouched; a name no route answers is closed, and so is a plain client.
pub async fn tls_routes_share_a_port_by_sni(h: &dyn EdgeHarness) {
    if !h.layer4() {
        return;
    }
    let port = h.l4_port(2);
    let up_a = h.l4_upstream("a", L4Protocol::Tcp).await;
    let up_b = h.l4_upstream("b", L4Protocol::Tcp).await;
    let up_p = h.l4_upstream("p", L4Protocol::Tcp).await;
    let terminate = |id: &str| L4Tls::Terminate {
        certificate: Some(id.into()),
    };
    let mut state = l4_state(
        h,
        1,
        vec![
            l4_tls("a/tls", port, "a.l4.test", terminate("cert-a"), up_a),
            l4_tls("b/tls", port, "b.l4.test", terminate("cert-b"), up_b),
            l4_tls("p/tls", port, "p.l4.test", L4Tls::Passthrough, up_p),
        ],
    );
    state.certificates = vec![
        h.l4_certificate("cert-a", &["a.l4.test"]).await,
        h.l4_certificate("cert-b", &["b.l4.test"]).await,
    ];
    apply(h, &state).await;
    let to_a = h
        .l4_request(L4Request::tls(port, "a.l4.test", b"ping"))
        .await;
    echoed(to_a.as_ref(), "a", "ping");
    let to_b = h
        .l4_request(L4Request::tls(port, "b.l4.test", b"ping"))
        .await;
    echoed(to_b.as_ref(), "b", "ping");
    let through = h
        .l4_request(L4Request::client_hello(port, "p.l4.test"))
        .await;
    assert!(
        through
            .as_deref()
            .is_some_and(|t| t.starts_with("upstream=p\n")),
        "the ClientHello reaches the upstream as it is: {through:?}"
    );
    assert_eq!(
        h.l4_request(L4Request::tls(port, "c.l4.test", b"ping"))
            .await,
        None
    );
    assert_eq!(h.l4_request(L4Request::tcp(port, b"ping")).await, None);
}

/// Decision 16: a UDP route forwards each datagram to its upstream, and the answer comes back.
pub async fn udp_routes_reach_their_upstream(h: &dyn EdgeHarness) {
    if !h.layer4() {
        return;
    }
    let port = h.l4_port(3);
    let dns = h.l4_upstream("dns", L4Protocol::Udp).await;
    apply(
        h,
        &l4_state(h, 1, vec![l4("dns/udp", port, L4Protocol::Udp, vec![dns])]),
    )
    .await;
    let answer = h.l4_request(L4Request::udp(port, b"query")).await;
    echoed(answer.as_ref(), "dns", "query");
}

/// Decision 16: a route's IP allow-list closes every other client (the harness's client is a
/// loopback address), and letting it in takes a new state only.
pub async fn l4_allow_lists_close_other_clients(h: &dyn EdgeHarness) {
    if !h.layer4() {
        return;
    }
    let port = h.l4_port(4);
    let db = h.l4_upstream("db", L4Protocol::Tcp).await;
    let mut route = l4("db/sql", port, L4Protocol::Tcp, vec![db]);
    route.ip_allow = vec!["192.0.2.0/24".into()];
    let mut s = l4_state(h, 1, vec![route]);
    apply(h, &s).await;
    assert_eq!(h.l4_request(L4Request::tcp(port, b"ping")).await, None);
    s.generation = 2;
    s.l4_routes[0].ip_allow = vec!["127.0.0.0/8".into(), "::1".into()];
    apply(h, &s).await;
    let answer = h.l4_request(L4Request::tcp(port, b"ping")).await;
    echoed(answer.as_ref(), "db", "ping");
}

/// Decision 16's rules hold before anything is served: a plain route never shares its port, the
/// edge's own ports are not node ports, TLS is TCP's, and an SNI name is answered once per port.
pub async fn l4_states_are_checked(h: &dyn EdgeHarness) {
    let up = |port: u16| Upstream {
        process: "db/sql".into(),
        port,
        address: Some(format!("127.0.0.1:{port}")),
    };
    let port = h.l4_port(5);
    let https = h.settings().https_port;
    let tls = |id: &str, host: &str| l4_tls(id, port, host, L4Tls::Passthrough, up(5432));
    let mut udp_tls = tls("c/udp", "c.l4.test");
    udp_tls.protocol = L4Protocol::Udp;
    for (generation, routes) in [
        (
            1,
            vec![
                tls("a/tls", "a.l4.test"),
                l4("b/sql", port, L4Protocol::Tcp, vec![up(5432)]),
            ],
        ),
        (2, vec![l4("b/sql", https, L4Protocol::Tcp, vec![up(5432)])]),
        (3, vec![udp_tls]),
        (
            4,
            vec![tls("a/tls", "a.l4.test"), tls("b/tls", "a.l4.test")],
        ),
    ] {
        let refused = h.provider().apply(&l4_state(h, generation, routes)).await;
        assert!(
            matches!(refused, Err(EdgeError::Invalid(_))),
            "generation {generation}: {refused:?}"
        );
    }
}

/// Every scenario as a test, against the harness the expression builds (once per test).
#[macro_export]
macro_rules! edge_conformance {
    ($harness:expr) => {
        mod edge_conformance {
            #[allow(unused_imports)]
            use super::*;
            $crate::edge_conformance!(@one $harness, a_route_serves_its_upstream);
            $crate::edge_conformance!(@one $harness, path_prefixes_route_strip_and_add);
            $crate::edge_conformance!(@one $harness, upstreams_switch_without_a_new_state);
            $crate::edge_conformance!(@one $harness, redirects_and_headers);
            $crate::edge_conformance!(@one $harness, maintenance_answers_without_upstreams);
            $crate::edge_conformance!(@one $harness, error_pages_replace_bodies);
            $crate::edge_conformance!(@one $harness, bodies_over_the_limit_are_refused);
            $crate::edge_conformance!(@one $harness, generations_guard_the_state);
            $crate::edge_conformance!(@one $harness, http_is_redirected_for_tls_hosts);
            $crate::edge_conformance!(@one $harness, tcp_routes_reach_their_upstream);
            $crate::edge_conformance!(@one $harness, tls_routes_share_a_port_by_sni);
            $crate::edge_conformance!(@one $harness, udp_routes_reach_their_upstream);
            $crate::edge_conformance!(@one $harness, l4_allow_lists_close_other_clients);
            $crate::edge_conformance!(@one $harness, l4_states_are_checked);
        }
    };
    (@one $harness:expr, $name:ident) => {
        #[tokio::test]
        async fn $name() {
            let Some(harness) = $harness.await else {
                return;
            };
            $crate::conformance::$name(&harness).await;
        }
    };
}
