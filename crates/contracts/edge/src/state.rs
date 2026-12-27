//! What a node's edge serves (spec 027 / H06 decisions 1-4, 7-11, 16-17): the full state One sends
//! with `edge.apply`, generation-guarded. Every option is a typed field: there is no raw provider
//! configuration (Q-H06-6).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The whole edge of one node at one generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeState {
    /// Strictly increasing per node; an older state is refused (decision 1).
    pub generation: u64,
    /// HTTP routes.
    #[serde(default)]
    pub http_routes: Vec<HttpRoute>,
    /// Layer-4 routes (decision 16).
    #[serde(default)]
    pub l4_routes: Vec<L4Route>,
    /// Certificates One holds for hosts of this node (decision 10a).
    #[serde(default)]
    pub certificates: Vec<CertificateBundle>,
    /// Node-wide settings.
    #[serde(default)]
    pub settings: EdgeSettings,
}

/// Node-wide edge settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct EdgeSettings {
    /// The ACME issuer for on-node HTTP-01 / TLS-ALPN-01 (decision 8); `None`: Let's Encrypt with
    /// no contact address (`ever_one_edge_caddy::LETS_ENCRYPT`).
    pub acme: Option<AcmeSettings>,
    /// HTTP/3 on UDP 443 (decision 1: on by default).
    pub http3: bool,
    /// The HTTP port (80) and the HTTPS port (443); changed only in sandboxes.
    pub http_port: u16,
    /// See [`EdgeSettings::http_port`].
    pub https_port: u16,
}

impl Default for EdgeSettings {
    fn default() -> Self {
        Self {
            acme: None,
            http3: true,
            http_port: 80,
            https_port: 443,
        }
    }
}

/// An ACME issuer (decision 8: Let's Encrypt by default, any directory).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcmeSettings {
    /// The directory URL.
    pub directory: String,
    /// The account's contact address.
    #[serde(default)]
    pub email: Option<String>,
    /// Extra roots that sign the directory's own TLS certificate (a self-hoster's or a test CA).
    #[serde(default)]
    pub directory_roots_pem: Option<String>,
    /// HTTP-01 is answered on the HTTP port (decision 8; on by default).
    #[serde(default = "yes")]
    pub http_01: bool,
    /// TLS-ALPN-01 is answered on the HTTPS port (decision 8; on by default): the one a node
    /// whose port 80 is closed is left with.
    #[serde(default = "yes")]
    pub tls_alpn_01: bool,
}

impl AcmeSettings {
    /// The issuer at `directory`, both challenges on.
    #[must_use]
    pub fn at(directory: &str) -> Self {
        Self {
            directory: directory.into(),
            email: None,
            directory_roots_pem: None,
            http_01: true,
            tls_alpn_01: true,
        }
    }
}

/// How a route talks to its upstreams.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// HTTP/1.1 (and HTTP/2 over TLS when the upstream offers it).
    #[default]
    Http,
    /// Cleartext HTTP/2.
    H2c,
    /// gRPC (cleartext HTTP/2).
    Grpc,
}

/// Read, write and idle timeouts, in seconds (decision 4: 60 s; SSE 3600 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timeouts {
    /// Reading the request.
    pub read_s: u32,
    /// Writing the response.
    pub write_s: u32,
    /// An idle connection.
    pub idle_s: u32,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            read_s: 60,
            write_s: 60,
            idle_s: 60,
        }
    }
}

/// Header changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Headers {
    /// Set on the request to the upstream.
    pub request_set: BTreeMap<String, String>,
    /// Set on the response.
    pub response_set: BTreeMap<String, String>,
    /// Removed from the response.
    pub response_remove: Vec<String>,
}

/// A path redirect (decision 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Redirect {
    /// The exact path redirected.
    pub from_path: String,
    /// Where to (a path or an absolute URL).
    pub to: String,
    /// 301, 302, 307 or 308.
    pub status: u16,
}

/// Who may pass (decision 4; `platform` and `oidc` are forward-auth gates, decision 4a).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Auth {
    /// Anyone.
    #[default]
    None,
    /// Basic authentication against these users (bcrypt hashes; resolved from the secret by One).
    Basic {
        /// The users.
        users: Vec<BasicUser>,
    },
    /// Workspace members with one of these roles, through One's forward-auth.
    Platform {
        /// The roles let in (any member when empty).
        #[serde(default)]
        roles: Vec<String>,
    },
    /// People signed in at a team's own OpenID Connect issuer, through One's forward-auth
    /// (decision 4a, H06). Nothing secret: the client's secret is a variable's name,
    /// which One reads at each sign-in.
    Oidc {
        /// The issuer.
        issuer: String,
        /// The client at the issuer.
        client_id: String,
        /// The variable holding the client's secret (none: a public client).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<String>,
        /// Verified addresses (or `@domain`) let in.
        #[serde(default)]
        allowed_emails: Vec<String>,
        /// Groups let in.
        #[serde(default)]
        allowed_groups: Vec<String>,
    },
    /// The node's app gateway decides (spec 088 decision 8): the public listener hands the request to
    /// the gateway's socket, and the gateway sends what it lets in to the proxy's inner listener, which
    /// picks this route by the app's id and serves it as compiled.
    App {
        /// The app's id (`app_…`), as the gateway's policy document names it.
        app: String,
    },
}

impl Auth {
    /// Whether One's forward-auth answers for the route (`platform`, `oidc`): the proxy asks the
    /// agent's gate first.
    #[must_use]
    pub const fn is_gate(&self) -> bool {
        matches!(self, Self::Platform { .. } | Self::Oidc { .. })
    }

    /// Whether the node's app gateway decides for the route.
    #[must_use]
    pub const fn is_app(&self) -> bool {
        matches!(self, Self::App { .. })
    }
}

/// A basic-auth user.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BasicUser {
    /// The user name.
    pub name: String,
    /// Its password's bcrypt hash.
    pub bcrypt: String,
}

impl std::fmt::Debug for BasicUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicUser")
            .field("name", &self.name)
            .field("bcrypt", &"<redacted>")
            .finish()
    }
}

/// A rate limit (decision 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    /// Requests per minute per key.
    pub requests_per_minute: u32,
    /// The burst above it.
    pub burst: u32,
    /// What counts as one caller: `ip`, or `header:<name>`.
    pub key: String,
}

/// The maintenance flag (decision 7a): 503 with `Retry-After` without contacting upstreams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Maintenance {
    /// The page's body (HTML).
    pub page: String,
    /// `Retry-After`, in seconds.
    pub retry_after_s: u32,
}

/// Where a host's certificate comes from (decisions 8-11).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Tls {
    /// Plain HTTP only (a sandbox, a host behind a trusted edge without TLS).
    None,
    /// ACME on the node: HTTP-01 (default) or TLS-ALPN-01.
    #[default]
    Acme,
    /// A certificate One holds and sends in [`EdgeState::certificates`].
    Certificate {
        /// The certificate's id.
        id: String,
    },
    /// TLS ends at a trusted edge in front: HTTP on 80 from these ranges only (decision 11).
    UpstreamTerminated {
        /// The trusted ranges (CIDRs).
        trusted: Vec<String>,
    },
}

/// One upstream: a process's port, which the agent resolves to an address (decision 2).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    /// The process key (H05).
    pub process: String,
    /// Its port.
    pub port: u16,
    /// `host:port`, filled by the agent from its own readiness state (providers need it).
    #[serde(default)]
    pub address: Option<String>,
}

/// An HTTP route (decision 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "decision 4's route options are independent switches, each a typed field"
)]
pub struct HttpRoute {
    /// Stable id: `<resource>/<route>`.
    pub id: String,
    /// The hosts it answers.
    pub hosts: Vec<String>,
    /// The path prefix (default `/`).
    #[serde(default = "root")]
    pub path: String,
    /// The prefix is removed before the upstream sees the path.
    #[serde(default)]
    pub strip_prefix: bool,
    /// A prefix added before the upstream sees the path.
    #[serde(default)]
    pub add_prefix: Option<String>,
    /// The upstreams (ready ones only, decision 3).
    #[serde(default)]
    pub upstreams: Vec<Upstream>,
    /// How it talks to them.
    #[serde(default)]
    pub protocol: Protocol,
    /// Server-sent events (no buffering, no compression, a long write timeout).
    #[serde(default)]
    pub sse: bool,
    /// WebSocket upgrades (default on).
    #[serde(default = "yes")]
    pub websocket: bool,
    /// The largest request body, in bytes (default 10 MiB).
    #[serde(default = "ten_mib")]
    pub body_limit: u64,
    /// Timeouts.
    #[serde(default)]
    pub timeouts: Timeouts,
    /// gzip and zstd (default on, never with SSE).
    #[serde(default = "yes")]
    pub compression: bool,
    /// Header changes.
    #[serde(default)]
    pub headers: Headers,
    /// Path redirects.
    #[serde(default)]
    pub redirects: Vec<Redirect>,
    /// Who may pass.
    #[serde(default)]
    pub auth: Auth,
    /// Paths exempt from `auth` and from maintenance.
    #[serde(default)]
    pub public_paths: Vec<String>,
    /// Allowed client ranges (CIDRs); everyone when empty.
    #[serde(default)]
    pub ip_allow: Vec<String>,
    /// A rate limit.
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    /// Replacement bodies (HTML) for 502, 503 and 504, whether an upstream answered them or the
    /// edge did (decision 7a).
    #[serde(default)]
    pub error_pages: BTreeMap<u16, String>,
    /// The maintenance flag, while set.
    #[serde(default)]
    pub maintenance: Option<Maintenance>,
    /// Where the hosts' certificates come from.
    #[serde(default)]
    pub tls: Tls,
    /// `X-Robots-Tag: noindex` (non-production generated hosts, decision 7).
    #[serde(default)]
    pub noindex: bool,
    /// `Strict-Transport-Security: `[`HSTS`] (its domain opted in, decision 7, H06).
    /// A `Strict-Transport-Security` the route sets itself wins.
    #[serde(default)]
    pub hsts: bool,
    /// Every request is answered `308` to `https://<this host>` with the same path and query (a
    /// domain's `www`/apex setting, decision 7, H06); the route serves nothing else.
    #[serde(default)]
    pub host_redirect: Option<String>,
    /// Which requests the node ships as `request` records (spec 037 / H16 decision 21); the
    /// proxy logs every one either way.
    #[serde(default)]
    pub access_log: AccessLog,
}

/// The `Strict-Transport-Security` of a route with `hsts`: a year, no subdomains, no preload
/// (decision 7, H06).
pub const HSTS: &str = "max-age=31536000";

/// The statuses a route's `error_pages` replace (decision 7a).
pub const ERROR_PAGE_CODES: [u16; 3] = [502, 503, 504];

/// The installation's page for `status` when the release has none (decision 7a, H06): what
/// happened, in a sentence, never indexed. `None` for a status error pages are not for.
#[must_use]
pub fn default_error_page(status: u16) -> Option<String> {
    let (title, said) = match status {
        502 => ("Bad gateway", "The app did not answer."),
        503 => (
            "Service unavailable",
            "The app cannot take requests right now.",
        ),
        504 => ("Gateway timeout", "The app took too long to answer."),
        _ => return None,
    };
    Some(format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width\"><meta name=\"robots\" content=\"noindex\"><title>{title}\
         </title><body style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:4rem auto;\
         padding:0 1rem;line-height:1.5\"><h1 style=\"font-size:1.25rem\">{title}</h1><p>{said} \
         Please try again in a moment.</p></body></html>"
    ))
}

/// Which of a route's requests the node ships as `request` records (spec 037 / H16 decision 21).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessLog {
    /// Every request.
    Full,
    /// Every answer of 400 or more, and one in ten of the rest past 10 requests a second.
    #[default]
    Sampled,
    /// None.
    Off,
}

fn root() -> String {
    "/".into()
}

fn yes() -> bool {
    true
}

fn ten_mib() -> u64 {
    10 * 1024 * 1024
}

impl HttpRoute {
    /// A route with the defaults of decision 4.
    #[must_use]
    pub fn new(id: impl Into<String>, hosts: &[&str], upstreams: Vec<Upstream>) -> Self {
        Self {
            id: id.into(),
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            path: root(),
            strip_prefix: false,
            add_prefix: None,
            upstreams,
            protocol: Protocol::Http,
            sse: false,
            websocket: true,
            body_limit: ten_mib(),
            timeouts: Timeouts::default(),
            compression: true,
            headers: Headers::default(),
            redirects: Vec::new(),
            auth: Auth::None,
            public_paths: Vec::new(),
            ip_allow: Vec::new(),
            rate_limit: None,
            error_pages: BTreeMap::new(),
            maintenance: None,
            tls: Tls::Acme,
            noindex: false,
            access_log: AccessLog::Sampled,
            hsts: false,
            host_redirect: None,
        }
    }
}

/// A layer-4 route (decision 16): a node port that forwards TCP connections or UDP datagrams to
/// upstreams. TLS routes (`terminate`, `passthrough`) may share a TCP node port, told apart by the
/// SNI name the client sends; any other route has its port to itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct L4Route {
    /// Stable id: `<resource>/<port name>`.
    pub id: String,
    /// The node port (One allocates it from the node's range; never the HTTP or HTTPS port).
    pub node_port: u16,
    /// TCP or UDP.
    pub protocol: L4Protocol,
    /// TLS on this route (TCP only).
    #[serde(default)]
    pub tls: L4Tls,
    /// The SNI names a TLS route answers: at least one for a TLS route, none for another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// The client ranges let in (CIDRs or addresses); empty: everyone. Others are closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ip_allow: Vec<String>,
    /// The PROXY protocol header the upstreams get first (TCP only).
    #[serde(default)]
    pub proxy_protocol: ProxyProtocol,
    /// The upstreams (several for H32's load balancers); a connection goes to a healthy one.
    pub upstreams: Vec<Upstream>,
    /// Active health checks of the upstreams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<L4Health>,
}

/// A layer-4 route's transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum L4Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl L4Protocol {
    /// `tcp` or `udp`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// TLS on a layer-4 route.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum L4Tls {
    /// The bytes go through as they come.
    #[default]
    None,
    /// The edge ends TLS with the hosts' certificate and forwards the plain stream: ACME on the
    /// node, or `certificate`, one One sends in [`EdgeState::certificates`].
    Terminate {
        /// The certificate's id; `None`: ACME.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        certificate: Option<String>,
    },
    /// TLS goes through to the upstream untouched; only the SNI name is read, to pick the route.
    Passthrough,
}

/// The PROXY protocol header a layer-4 route's upstreams get.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyProtocol {
    /// None.
    #[default]
    None,
    /// The text header.
    V1,
    /// The binary header.
    V2,
}

/// Active health checks of a layer-4 route's upstreams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct L4Health {
    /// `None`: a TCP connection opens. A path: an HTTP `GET` of it answers 2xx or 3xx.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_path: Option<String>,
    /// Seconds between checks.
    pub interval_s: u32,
    /// Seconds a check may take.
    pub timeout_s: u32,
    /// Checks passed in a row that make an upstream healthy again.
    pub healthy: u32,
    /// Checks failed in a row that make it unhealthy.
    pub unhealthy: u32,
}

/// A certificate One holds for hosts of this node (decision 10a).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateBundle {
    /// Its id.
    pub id: String,
    /// The names it covers.
    pub hosts: Vec<String>,
    /// The chain (PEM).
    pub chain_pem: String,
    /// The key (PEM), opened by the agent in memory only.
    pub key_pem: String,
    /// The process files it is written into besides the edge (decision 10c): each
    /// process's file at `path` is rewritten in place whenever a state carries this certificate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliver_to: Vec<DeliverTo>,
}

impl std::fmt::Debug for CertificateBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertificateBundle")
            .field("id", &self.id)
            .field("hosts", &self.hosts)
            .field("key_pem", &"<redacted>")
            .field("deliver_to", &self.deliver_to)
            .finish_non_exhaustive()
    }
}

/// A process file a certificate is written into (decision 10c).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverTo {
    /// The process key (H05), as in an upstream.
    pub process: String,
    /// The file's path in the process; the file says whether it holds the chain or the key.
    pub path: String,
}

/// Why a state cannot be served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The route (or `settings`).
    pub at: String,
    /// What is wrong.
    pub message: String,
}

/// A host name the edge may serve: lower-case DNS labels (a leading `*.` for a wildcard).
#[must_use]
pub fn valid_host(host: &str) -> bool {
    let name = host.strip_prefix("*.").unwrap_or(host);
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

impl EdgeState {
    /// Everything that makes this state unservable: bad hosts or paths, a `(host, path)` pair twice
    /// (decision 6), a route without a resolved upstream outside maintenance, bad redirects, an
    /// error page for another status.
    #[must_use]
    pub fn problems(&self) -> Vec<Problem> {
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        let mut ids = std::collections::BTreeSet::new();
        for r in &self.http_routes {
            let mut problem = |message: String| {
                out.push(Problem {
                    at: r.id.clone(),
                    message,
                });
            };
            if r.id.is_empty() || !ids.insert(r.id.clone()) {
                problem("a route id is empty or used twice".into());
            }
            if r.hosts.is_empty() {
                problem("a route answers at least one host".into());
            }
            if !r.path.starts_with('/') || r.path.contains("..") {
                problem(format!("`{}` is not a path prefix", r.path));
            }
            for h in &r.hosts {
                if !valid_host(h) {
                    problem(format!("`{h}` is not a host name"));
                }
                if !seen.insert((h.clone(), r.path.clone())) {
                    problem(format!("{h}{} is served twice", r.path));
                }
            }
            if r.maintenance.is_none() && r.upstreams.iter().any(|u| u.address.is_none()) {
                problem("an upstream has no address yet".into());
            }
            for redirect in &r.redirects {
                if !matches!(redirect.status, 301 | 302 | 307 | 308)
                    || !redirect.from_path.starts_with('/')
                {
                    problem(format!(
                        "the redirect from `{}` is not a path with 301, 302, 307 or 308",
                        redirect.from_path
                    ));
                }
            }
            for code in r.error_pages.keys() {
                if !ERROR_PAGE_CODES.contains(code) {
                    problem(format!(
                        "an error page for {code}: only 502, 503 and 504 have one"
                    ));
                }
            }
        }
        self.l4_problems(&mut ids, &mut out);
        if self
            .settings
            .acme
            .as_ref()
            .is_some_and(|a| !a.http_01 && !a.tls_alpn_01)
        {
            out.push(Problem {
                at: "settings".into(),
                message: "ACME needs HTTP-01 or TLS-ALPN-01".into(),
            });
        }
        out
    }

    /// Decision 16's rules for the layer-4 routes: a port is the edge's own (HTTP, HTTPS) or
    /// one route's, unless every route on it is TLS with SNI names of its own; TLS, SNI names and
    /// the PROXY protocol are TCP's; a certificate a route names is in the state.
    fn l4_problems(&self, ids: &mut std::collections::BTreeSet<String>, out: &mut Vec<Problem>) {
        let mut ports: BTreeMap<(u16, L4Protocol), Vec<&L4Route>> = BTreeMap::new();
        for r in &self.l4_routes {
            let mut problem = |message: String| {
                out.push(Problem {
                    at: r.id.clone(),
                    message,
                });
            };
            if r.id.is_empty() || !ids.insert(r.id.clone()) {
                problem("a route id is empty or used twice".into());
            }
            let edge_ports = [self.settings.http_port, self.settings.https_port];
            if r.node_port == 0
                || (r.protocol == L4Protocol::Tcp && edge_ports.contains(&r.node_port))
                || (r.protocol == L4Protocol::Udp
                    && self.settings.http3
                    && r.node_port == self.settings.https_port)
            {
                problem(format!(
                    "node port {} is not free: 0, or the edge's own HTTP or HTTPS port",
                    r.node_port
                ));
            }
            let tls = !matches!(r.tls, L4Tls::None);
            if r.protocol == L4Protocol::Udp && (tls || r.proxy_protocol != ProxyProtocol::None) {
                problem("TLS and the PROXY protocol are for TCP routes".into());
            }
            if tls && r.hosts.is_empty() {
                problem("a TLS route answers at least one SNI name".into());
            }
            if !tls && !r.hosts.is_empty() {
                problem("SNI names are for TLS routes".into());
            }
            for h in &r.hosts {
                if !valid_host(h) {
                    problem(format!("`{h}` is not a host name"));
                }
            }
            if let L4Tls::Terminate {
                certificate: Some(id),
            } = &r.tls
                && !self.certificates.iter().any(|c| &c.id == id)
            {
                problem(format!("certificate `{id}` is not in the state"));
            }
            if r.upstreams.iter().any(|u| u.address.is_none()) {
                problem("an upstream has no address yet".into());
            }
            if r.health.as_ref().is_some_and(|h| {
                h.interval_s == 0
                    || h.timeout_s == 0
                    || h.healthy == 0
                    || h.unhealthy == 0
                    || h.http_path.as_ref().is_some_and(|p| !p.starts_with('/'))
            }) {
                problem("a health check has a positive interval, timeout and counts, and a path starting with `/`".into());
            }
            ports.entry((r.node_port, r.protocol)).or_default().push(r);
        }
        for ((port, protocol), routes) in ports {
            if routes.len() < 2 {
                continue;
            }
            let at = routes
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if routes.iter().any(|r| matches!(r.tls, L4Tls::None)) {
                out.push(Problem {
                    at,
                    message: format!(
                        "{} port {port} is shared: only TLS routes share a port, by SNI name",
                        protocol.as_str()
                    ),
                });
                continue;
            }
            let mut names = std::collections::BTreeSet::new();
            for h in routes.iter().flat_map(|r| &r.hosts) {
                if !names.insert(h) {
                    out.push(Problem {
                        at: at.clone(),
                        message: format!("`{h}` is answered twice on port {port}"),
                    });
                }
            }
        }
    }
}
