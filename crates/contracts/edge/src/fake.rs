//! The in-memory edge (`fake`): it keeps the applied state and answers requests the way the
//! conformance scenarios describe, with echo upstreams it simulates itself. Tests of One's side
//! (the edge state compiler, H05's rollouts) use it, and it is the reference the scenarios are
//! checked against before a real provider runs them.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;

use crate::conformance::{EdgeHarness, L4Mode, L4Request, TestRequest, TestResponse, UNREACHABLE};
use crate::state::{
    CertificateBundle, EdgeSettings, EdgeState, HSTS, HttpRoute, L4Protocol, L4Tls, ProxyProtocol,
    Tls, Upstream,
};
use crate::{Applied, CertificateStatus, EdgeError, EdgeProvider, IssuedCertificate};

#[derive(Debug, Default)]
struct Inner {
    state: EdgeState,
    applied: Option<u64>,
    /// The certificates it holds per host, and when each stops being valid.
    held: BTreeMap<String, (IssuedCertificate, i64)>,
    /// Those obtained since `issued` last answered.
    fresh: Vec<IssuedCertificate>,
}

/// The in-memory edge.
#[derive(Debug, Clone, Default)]
pub struct FakeEdge {
    inner: Arc<Mutex<Inner>>,
}

impl FakeEdge {
    /// An edge serving nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The state served now.
    #[must_use]
    pub fn state(&self) -> EdgeState {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state
            .clone()
    }

    /// Simulates an ACME issuance (or renewal) for `host`: held from now on, reported once by
    /// `issued`.
    pub fn obtain(&self, host: &str, chain_pem: &str, key_pem: &str, not_after: i64) {
        let certificate = IssuedCertificate {
            host: host.to_owned(),
            chain_pem: chain_pem.to_owned(),
            key_pem: key_pem.to_owned(),
        };
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.fresh.push(certificate.clone());
        inner.held.insert(host.to_owned(), (certificate, not_after));
    }

    /// The certificate held for `host`.
    #[must_use]
    pub fn held(&self, host: &str) -> Option<IssuedCertificate> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .held
            .get(host)
            .map(|(c, _)| c.clone())
    }

    /// Forgets every certificate held (a node whose storage was wiped).
    pub fn wipe(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.held.clear();
        inner.fresh.clear();
    }

    /// Answers `request` as the edge would, with simulated echo upstreams.
    #[must_use]
    pub fn serve(&self, request: &TestRequest) -> TestResponse {
        let state = self.state();
        let (path, query) = request
            .path
            .split_once('?')
            .map_or((request.path.as_str(), None), |(p, q)| (p, Some(q)));
        let Some(route) = matching(&state.http_routes, &request.host, path) else {
            return answer(404, &[], "no route");
        };
        if request.scheme == "http" && matches!(route.tls, Tls::Acme | Tls::Certificate { .. }) {
            let location = format!("https://{}{}", request.host, request.path);
            return answer(308, &[("location", &location)], "");
        }
        if let Some(to) = &route.host_redirect {
            let location = format!("https://{to}{}", request.path);
            let mut moved = answer(308, &[("location", &location)], "");
            if route.hsts {
                moved
                    .headers
                    .insert("strict-transport-security".into(), HSTS.into());
            }
            return moved;
        }
        let public = route
            .public_paths
            .iter()
            .any(|p| path == p || path.starts_with(&format!("{}/", p.trim_end_matches('/'))));
        if let (Some(m), false) = (&route.maintenance, public) {
            return answer(
                503,
                &[("retry-after", &m.retry_after_s.to_string())],
                &m.page,
            );
        }
        if let Some(r) = route.redirects.iter().find(|r| r.from_path == path) {
            return answer(r.status, &[("location", &r.to)], "");
        }
        if u64::try_from(request.body.len()).unwrap_or(u64::MAX) > route.body_limit {
            return answer(413, &[], "request body too large");
        }
        let Some(upstream) = route
            .upstreams
            .iter()
            .find_map(|u| u.address.clone())
            .filter(|a| a != UNREACHABLE)
        else {
            return error_page(route, 502, answer(502, &[], "bad gateway"));
        };
        let mut upstream_path = path.to_owned();
        if route.strip_prefix && route.path != "/" {
            path.strip_prefix(route.path.trim_end_matches('/'))
                .filter(|rest| !rest.is_empty())
                .unwrap_or("/")
                .clone_into(&mut upstream_path);
        }
        if let Some(prefix) = &route.add_prefix {
            upstream_path = format!("{}{}", prefix.trim_end_matches('/'), upstream_path);
        }
        if let Some(q) = query {
            upstream_path = format!("{upstream_path}?{q}");
        }
        let mut headers: BTreeMap<String, String> = request
            .headers
            .iter()
            .map(|(k, v)| (k.to_lowercase(), v.clone()))
            .collect();
        for (k, v) in &route.headers.request_set {
            headers.insert(k.to_lowercase(), v.clone());
        }
        let mut body = format!(
            "upstream={}\npath={upstream_path}\n",
            upstream
                .strip_prefix("fake-")
                .and_then(|a| a.split(':').next())
                .unwrap_or(&upstream)
        );
        for (k, v) in headers.iter().filter(|(k, _)| k.starts_with("x-")) {
            let _ = writeln!(body, "header:{k}={v}");
        }
        let status = path
            .strip_prefix("/status/")
            .and_then(|code| code.parse().ok())
            .unwrap_or(200);
        with_response_headers(route, error_page(route, status, answer(status, &[], &body)))
    }

    /// Answers a layer-4 `request` as the edge would (decision 16), from the loopback client
    /// [`FAKE_CLIENT`], with simulated echo upstreams: `None` when nothing would come back.
    #[must_use]
    pub fn connect(&self, request: &L4Request) -> Option<String> {
        let state = self.state();
        let route = state
            .l4_routes
            .iter()
            .filter(|r| r.node_port == request.port && r.protocol == request.protocol)
            .find(|r| match (request.mode, request.sni.as_deref()) {
                (L4Mode::Plain, _) => matches!(r.tls, L4Tls::None),
                (_, Some(sni)) => {
                    !matches!(r.tls, L4Tls::None) && r.hosts.iter().any(|h| host_matches(h, sni))
                }
                (_, None) => false,
            })?;
        if !route.ip_allow.is_empty() && !route.ip_allow.iter().any(|r| allows(r, FAKE_CLIENT)) {
            return None;
        }
        // A client that speaks otherwise than the route: the handshake fails.
        match (request.mode, &route.tls) {
            (L4Mode::Plain, L4Tls::None)
            | (L4Mode::Tls, L4Tls::Terminate { .. })
            | (L4Mode::ClientHello, L4Tls::Passthrough) => {}
            _ => return None,
        }
        let upstream = route
            .upstreams
            .iter()
            .find_map(|u| u.address.clone())
            .filter(|a| a != UNREACHABLE)?;
        let name = upstream
            .strip_prefix("fake-")
            .and_then(|a| a.split(':').next())
            .unwrap_or(&upstream);
        let mut out = format!("upstream={name}\n");
        match route.proxy_protocol {
            ProxyProtocol::None => {}
            ProxyProtocol::V1 => {
                let _ = write!(
                    out,
                    "PROXY TCP4 {FAKE_CLIENT} 127.0.0.1 40000 {}\r\n",
                    request.port
                );
            }
            ProxyProtocol::V2 => out.push_str("\r\n\r\n\0\r\nQUIT\n"),
        }
        if request.mode == L4Mode::ClientHello {
            out.push_str("<ClientHello>");
        }
        out.push_str(&String::from_utf8_lossy(&request.payload));
        Some(out)
    }
}

/// The address the fake's layer-4 clients come from.
pub const FAKE_CLIENT: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Whether `range` (an address or a CIDR) holds `ip`.
fn allows(range: &str, ip: std::net::IpAddr) -> bool {
    let (base, bits) = range
        .split_once('/')
        .map_or((range, None), |(b, n)| (b, Some(n)));
    let Ok(base) = base.parse::<std::net::IpAddr>() else {
        return false;
    };
    let as_bits = |a: std::net::IpAddr| -> (u128, u32) {
        match a {
            std::net::IpAddr::V4(v4) => (u128::from(u32::from(v4)) << 96, 32),
            std::net::IpAddr::V6(v6) => (u128::from(v6), 128),
        }
    };
    let ((base, width), (ip, ip_width)) = (as_bits(base), as_bits(ip));
    if width != ip_width {
        return false;
    }
    let Some(bits) = bits.map_or(Some(width), |n| {
        n.parse::<u32>().ok().filter(|n| *n <= width)
    }) else {
        return false;
    };
    let mask = if bits == 0 {
        0
    } else {
        u128::MAX << (128 - bits)
    };
    base & mask == ip & mask
}

/// `response` with `route`'s response headers: its own changes, then `noindex` and HSTS.
fn with_response_headers(route: &HttpRoute, mut response: TestResponse) -> TestResponse {
    for (k, v) in &route.headers.response_set {
        response.headers.insert(k.to_lowercase(), v.clone());
    }
    for k in &route.headers.response_remove {
        response.headers.remove(&k.to_lowercase());
    }
    if route.noindex {
        response
            .headers
            .insert("x-robots-tag".into(), "noindex".into());
    }
    if route.hsts {
        response
            .headers
            .entry("strict-transport-security".into())
            .or_insert_with(|| HSTS.into());
    }
    response
}

/// `response`, with `route`'s page for its status instead of its body when there is one.
fn error_page(route: &HttpRoute, status: u16, response: TestResponse) -> TestResponse {
    route.error_pages.get(&status).map_or(response, |page| {
        answer(
            status,
            &[("content-type", "text/html; charset=utf-8")],
            page,
        )
    })
}

/// The route for a host and a path: the longest prefix, by path segment.
fn matching<'a>(routes: &'a [HttpRoute], host: &str, path: &str) -> Option<&'a HttpRoute> {
    routes
        .iter()
        .filter(|r| r.hosts.iter().any(|h| host_matches(h, host)))
        .filter(|r| {
            let prefix = r.path.trim_end_matches('/');
            prefix.is_empty() || path == prefix || path.starts_with(&format!("{prefix}/"))
        })
        .max_by_key(|r| r.path.len())
}

fn host_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(base) => host
            .split_once('.')
            .is_some_and(|(_, rest)| rest.eq_ignore_ascii_case(base)),
        None => pattern.eq_ignore_ascii_case(host),
    }
}

fn answer(status: u16, headers: &[(&str, &str)], body: &str) -> TestResponse {
    TestResponse {
        status,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        body: body.to_owned(),
    }
}

#[async_trait]
impl EdgeProvider for FakeEdge {
    fn id(&self) -> &'static str {
        "fake"
    }

    async fn apply(&self, state: &EdgeState) -> Result<Applied, EdgeError> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(applied) = inner.applied {
            if state.generation < applied {
                return Err(EdgeError::Stale {
                    applied,
                    offered: state.generation,
                });
            }
            if state.generation == applied {
                return Ok(Applied {
                    generation: applied,
                });
            }
        }
        if let Some(p) = state.problems().first() {
            return Err(EdgeError::Invalid(format!("{}: {}", p.at, p.message)));
        }
        inner.state = state.clone();
        inner.applied = Some(state.generation);
        Ok(Applied {
            generation: state.generation,
        })
    }

    async fn set_upstreams(&self, route: &str, upstreams: &[Upstream]) -> Result<(), EdgeError> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = inner.state.l4_routes.iter_mut().find(|r| r.id == route) {
            found.upstreams = upstreams.to_vec();
            return Ok(());
        }
        let found = inner
            .state
            .http_routes
            .iter_mut()
            .find(|r| r.id == route)
            .ok_or_else(|| EdgeError::NotFound(route.to_owned()))?;
        found.upstreams = upstreams.to_vec();
        Ok(())
    }

    async fn certificates(&self) -> Result<Vec<CertificateStatus>, EdgeError> {
        let state = self.state();
        let mut out = Vec::new();
        for r in &state.http_routes {
            let state_of = match &r.tls {
                Tls::Acme if state.settings.acme.is_some() => "issued",
                Tls::Acme => "pending",
                Tls::Certificate { .. } => "provided",
                Tls::None | Tls::UpstreamTerminated { .. } => continue,
            };
            for host in &r.hosts {
                out.push(CertificateStatus {
                    host: host.clone(),
                    state: state_of.into(),
                    not_after: None,
                    issuer: None,
                    detail: None,
                });
            }
        }
        Ok(out)
    }

    async fn issued(&self) -> Result<Vec<IssuedCertificate>, EdgeError> {
        Ok(std::mem::take(
            &mut self
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .fresh,
        ))
    }

    async fn holding(&self, host: &str) -> Option<i64> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .held
            .get(host)
            .map(|(_, not_after)| *not_after)
    }

    /// Adopted certificates are held with the end their chain says (`not_after=<secs>` in the
    /// fake's chains; the far future otherwise).
    async fn adopt(
        &self,
        _settings: &EdgeSettings,
        certificates: &[IssuedCertificate],
    ) -> Result<(), EdgeError> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for c in certificates {
            let not_after = c
                .chain_pem
                .split_once("not_after=")
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(i64::MAX);
            inner.held.insert(c.host.clone(), (c.clone(), not_after));
        }
        Ok(())
    }

    async fn served(&self) -> Option<EdgeState> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.applied.map(|_| inner.state.clone())
    }
}

/// The fake under the conformance scenarios: simulated echo upstreams, requests answered by
/// [`FakeEdge::serve`].
#[derive(Debug, Clone, Default)]
pub struct FakeHarness {
    /// The edge.
    pub edge: FakeEdge,
}

#[async_trait]
impl EdgeHarness for FakeHarness {
    fn provider(&self) -> &dyn EdgeProvider {
        &self.edge
    }

    async fn upstream(&self, name: &str) -> Upstream {
        Upstream {
            process: name.to_owned(),
            port: 8080,
            address: Some(format!("fake-{name}:8080")),
        }
    }

    async fn request(&self, request: TestRequest) -> TestResponse {
        self.edge.serve(&request)
    }

    fn layer4(&self) -> bool {
        true
    }

    async fn l4_upstream(&self, name: &str, _protocol: L4Protocol) -> Upstream {
        Upstream {
            process: name.to_owned(),
            port: 9000,
            address: Some(format!("fake-{name}:9000")),
        }
    }

    async fn l4_request(&self, request: L4Request) -> Option<String> {
        self.edge.connect(&request)
    }

    async fn l4_certificate(&self, id: &str, hosts: &[&str]) -> CertificateBundle {
        CertificateBundle {
            id: id.to_owned(),
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            chain_pem: format!("fake chain for {hosts:?}"),
            key_pem: "fake key".into(),
            deliver_to: Vec::new(),
        }
    }
}

#[cfg(test)]
crate::edge_conformance!(async { Some(super::FakeHarness::default()) });
