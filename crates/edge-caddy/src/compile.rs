//! An [`EdgeState`] as Caddy's JSON configuration.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use std::collections::BTreeMap;

use ever_one_edge_api::{
    Auth, EdgeState, HSTS, HttpRoute, L4Protocol, L4Route, L4Tls, Protocol, ProxyProtocol,
    RateLimit, Tls, Upstream,
};
use serde_json::{Map, Value, json};

/// Where the compiled configuration expects things on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The admin API's unix socket (`/run/ever-edge/admin.sock`): kept in the configuration,
    /// since a load replaces it too.
    pub admin_socket: String,
    /// A file holding [`ever_one_edge_api::AcmeSettings::directory_roots_pem`], when there is one
    /// (the agent writes it beside Caddy's storage).
    pub directory_roots_file: Option<String>,
    /// The unix socket the agent reads access logs from (decision 3a), as Caddy sees it; Caddy
    /// connects to it and keeps serving when nobody listens.
    pub access_log_socket: Option<String>,
    /// The unix socket the agent answers the `platform` gate on (decision 4a, H06),
    /// as Caddy sees it; a gated route is refused without it.
    pub gate_socket: Option<String>,
    /// The node's app gateway's front (spec 088, decision 8), as Caddy sees it: a route of `app`
    /// hands each request there, on a connection of its own, so that a switch, which moves what
    /// it names (decision 11), changes nothing here; without it (no gateway serves yet) such a
    /// route answers 503 and reaches nothing.
    pub apps_socket: Option<String>,
    /// The socket of the inner listener (spec 088, decision 8), as Caddy sees it: the gateway sends
    /// what it lets in there, naming the app in [`ROUTE_FIELD`], and the route is served as
    /// compiled. Only the edge's group reaches it; it listens while a gateway serves. A route of
    /// `app` is refused without it.
    pub inner_socket: Option<String>,
    /// The edge's image carries the `rate_limit` module: the stock image does not, and a route's
    /// rate limit is refused by name until the node runs one that does.
    pub rate_limit_module: bool,
    /// The edge's image carries the `layer4` app (decision 16): the stock image does not, and
    /// layer-4 routes are refused until the node runs one that does.
    pub layer4_module: bool,
}

/// Where a browser comes back from signing in through the `platform` gate, on the app's host.
pub(crate) const GATE_CALLBACK: &str = "/.ever/auth/callback";

/// Where the agent answers whether a request passes the `platform` gate.
pub(crate) const GATE_CHECK: &str = "/.ever/gate";

/// The field by which the inner listener picks a route: the app's id, which only the gateway sends
/// (spec 088 decision 8; S2 section 2 step 2 removes it from outside).
pub const ROUTE_FIELD: &str = "X-Ever-Route";

/// How long an open stream (a WebSocket, an event stream) through the app gateway outlives a new
/// configuration: as long as the gateway that checks it drains (spec 088 decision 11, its
/// `DRAIN_MOST`). Without it every load, a switch of the gateway too, would cut them.
pub const GATEWAY_STREAMS_KEPT: &str = "15m";
/// `Retry-After` of an `app` route while the node runs no gateway, in seconds.
const GATEWAY_AWAY_RETRY: &str = "5";

/// The inner listener's socket mode: the edge's group, which the socket's folder gives it.
const INNER_SOCKET_MODE: &str = "0660";

/// The header naming a passing request's account, for the app: set from the agent's answer,
/// never from the client.
pub(crate) const GATE_ACCOUNT: &str = "X-Ever-Account";

/// The account header as a client may write it. Many programs give their code `X-Name` and
/// `X_Name` under one key, so each spelling would pass for the edge's own.
const GATE_ACCOUNT_SPELLINGS: [&str; 4] = [
    GATE_ACCOUNT,
    "X_Ever-Account",
    "X-Ever_Account",
    "X_Ever_Account",
];

/// Why a state cannot be served by Caddy yet: the route and the option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The route.
    pub route: String,
    /// What it asks for.
    pub option: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.route, self.option)
    }
}

/// The `@id` of a route's reverse proxy: `PATCH /id/<it>/upstreams` switches its upstreams.
#[must_use]
pub fn proxy_id(route: &str) -> String {
    let safe: String = route
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("proxy-{safe}")
}

/// The path matcher of a prefix: the prefix itself and everything under it, by path segment.
fn path_matcher(prefix: &str) -> Option<Value> {
    let trimmed = prefix.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    Some(json!([trimmed, format!("{trimmed}/*")]))
}

fn static_response(status: u16, headers: &[(&str, &str)], body: &str) -> Value {
    let mut handler = json!({ "handler": "static_response", "status_code": status });
    if !headers.is_empty() {
        let set: Map<String, Value> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), json!([v])))
            .collect();
        handler["headers"] = Value::Object(set);
    }
    if !body.is_empty() {
        handler["body"] = json!(body);
    }
    handler
}

/// What a route asks for that Caddy cannot serve yet.
fn unsupported(r: &HttpRoute, options: &Options) -> Option<&'static str> {
    if r.auth.is_app() {
        if options.inner_socket.is_none() {
            return Some("the `app` gate (this edge has no inner listener for an app gateway)");
        }
        // The gateway's policy says what is public; the edge does not decide that for such a route.
        if !r.public_paths.is_empty() {
            return Some("public paths on an `app` route (they are the gateway's public routes)");
        }
    }
    if r.auth.is_gate() {
        if options.gate_socket.is_none() {
            return Some("the platform sign-in gate (this edge has no gate socket)");
        }
        // The gate's cookie is `Secure`: over plain HTTP the browser would never send it back.
        if matches!(r.tls, Tls::None) {
            return Some("the platform sign-in gate on a route without HTTPS");
        }
    }
    if r.rate_limit.is_some() && !options.rate_limit_module {
        return Some("rate limits (this edge's image has no rate-limit module)");
    }
    None
}

/// The `Content-Type` of an error page.
const HTML: &str = "text/html; charset=utf-8";

/// A route's error pages for its upstream's answers (decision 7a): each status with a page is
/// answered with the page instead of the upstream's body.
fn page_responses(r: &HttpRoute) -> Vec<Value> {
    r.error_pages
        .iter()
        .map(|(code, page)| {
            json!({
                "match": { "status_code": [code] },
                "routes": [{ "handle": [static_response(*code, &[("Content-Type", HTML)], page)] }],
            })
        })
        .collect()
}

/// Each server's `errors` routes, from the error pages of the routes it serves.
fn with_error_routes(servers: &mut Map<String, Value>, routes: &[&HttpRoute]) {
    let (secure, plain): (Vec<&HttpRoute>, Vec<&HttpRoute>) = routes
        .iter()
        .copied()
        .partition(|r| matches!(r.tls, Tls::Acme | Tls::Certificate { .. }));
    for (name, served) in [("https", secure), ("http", plain)] {
        let errors = error_routes(&served);
        if !errors.is_empty() {
            servers[name]["errors"] = json!({ "routes": errors });
        }
    }
}

/// The inner listener (spec 088 decision 8), when a route of `app` needs it: plain HTTP on a local
/// socket that only the edge's group may open; no certificates, no redirects, no access lines of its
/// own (the public listener wrote the request's).
fn with_inner(servers: &mut Map<String, Value>, routes: &[&HttpRoute], options: &Options) {
    // While no gateway serves, nothing would reach it: the routes answer for themselves.
    let (Some(socket), Some(_)) = (
        options.inner_socket.as_deref(),
        options.apps_socket.as_deref(),
    ) else {
        return;
    };
    let apps: Vec<&HttpRoute> = routes.iter().copied().filter(|r| r.auth.is_app()).collect();
    if apps.is_empty() {
        return;
    }
    let mut inner = json!({
        "listen": [format!("unix/{socket}|{INNER_SOCKET_MODE}")],
        "protocols": ["h1"],
        "routes": inner_routes(&apps),
        "automatic_https": { "disable": true },
    });
    // The app's own trouble behind the gateway gets the route's error pages, as before.
    let errors = error_routes(&apps);
    if !errors.is_empty() {
        inner["errors"] = json!({ "routes": errors });
    }
    servers.insert("inner".into(), inner);
}

/// The server's `errors` routes: a route's error pages for the edge's own answers (an upstream
/// it cannot reach, or that took too long), matched as the route is, by host and path.
fn error_routes(routes: &[&HttpRoute]) -> Vec<Value> {
    let mut out = Vec::new();
    for r in routes {
        for (code, page) in &r.error_pages {
            let mut matcher = json!({
                "host": r.hosts,
                "expression": format!("{{http.error.status_code}} == {code}"),
            });
            if let Some(path) = path_matcher(&r.path) {
                matcher["path"] = path;
            }
            out.push(json!({
                "match": [matcher],
                "handle": [static_response(*code, &[("Content-Type", HTML)], page)],
                "terminal": true,
            }));
        }
    }
    out
}

/// A route's rate limit (decision 4, H06), as the `rate_limit` module's sliding windows per caller:
/// `requests_per_minute` in any minute, and `ceil(requests_per_minute / 60) + burst` in any second,
/// so a caller keeps to the rate and may go `burst` above its share of a second. A request over
/// either is answered 429 with `Retry-After`. The caller is the client's address (the one a trusted
/// proxy forwards, behind one) or a header's value. The zones are named after the route: the module
/// shares a zone's counts by name.
fn rate_limit(route: &str, limit: &RateLimit) -> Value {
    let key = limit.key.strip_prefix("header:").map_or_else(
        || "{http.request.client_ip}".to_owned(),
        |name| format!("{{http.request.header.{}}}", name.trim()),
    );
    let per_second = limit
        .requests_per_minute
        .div_ceil(60)
        .saturating_add(limit.burst);
    json!({ "handle": [{ "handler": "rate_limit", "rate_limits": {
        format!("{route}~minute"): {
            "key": key, "window": "1m", "max_events": limit.requests_per_minute },
        format!("{route}~second"): { "key": key, "window": "1s", "max_events": per_second },
    } }] })
}

/// The handlers of one route, in order (a subroute). `gate` is the agent's gate socket.
fn route_handlers(r: &HttpRoute, options: &Options) -> Vec<Value> {
    let gate = options.gate_socket.as_deref();
    // The access log line names the route and the upstream that answered (decision 3a).
    let mut routes = vec![json!({ "handle": [
        { "handler": "log_append", "key": "route", "value": r.id },
        { "handler": "log_append", "key": "upstream",
          "value": "{http.reverse_proxy.upstream.hostport}" },
    ] })];
    // Response headers apply to every answer of the route, the edge's own included.
    let mut set: Map<String, Value> = r
        .headers
        .response_set
        .iter()
        .map(|(k, v)| (k.clone(), json!([v])))
        .collect();
    if r.noindex {
        set.insert("X-Robots-Tag".into(), json!(["noindex"]));
    }
    // A `Strict-Transport-Security` the route sets itself wins.
    if r.hsts
        && !set
            .keys()
            .any(|k| k.eq_ignore_ascii_case("strict-transport-security"))
    {
        set.insert("Strict-Transport-Security".into(), json!([HSTS]));
    }
    if !set.is_empty() || !r.headers.response_remove.is_empty() {
        let mut response = json!({ "set": set, "deferred": true });
        if !r.headers.response_remove.is_empty() {
            response["delete"] = json!(r.headers.response_remove);
        }
        routes.push(json!({ "handle": [{ "handler": "headers", "response": response }] }));
    }
    // A domain's `www`/apex setting (decision 7): its host only redirects, to the other one.
    if let Some(to) = &r.host_redirect {
        let location = format!("https://{to}{{http.request.uri}}");
        routes.push(json!({
            "handle": [static_response(308, &[("Location", &location)], "")],
            "terminal": true,
        }));
        return routes;
    }
    let public: Vec<Value> = r
        .public_paths
        .iter()
        .flat_map(|p| {
            let p = p.trim_end_matches('/');
            [json!(p), json!(format!("{p}/*"))]
        })
        .collect();
    if !r.ip_allow.is_empty() {
        routes.push(json!({
            "match": [{ "not": [{ "remote_ip": { "ranges": r.ip_allow } }] }],
            "handle": [static_response(403, &[], "forbidden")],
            "terminal": true,
        }));
    }
    if let Some(limit) = &r.rate_limit {
        routes.push(rate_limit(&r.id, limit));
    }
    if let (true, Some(socket)) = (r.auth.is_gate(), gate) {
        routes.push(drop_forged_account());
        // The browser back from signing in: the agent sets the host's cookie (decision 4a).
        routes.push(json!({
            "match": [{ "path": [GATE_CALLBACK] }],
            "handle": [{ "handler": "reverse_proxy",
                         "upstreams": [{ "dial": format!("unix/{socket}") }] }],
            "terminal": true,
        }));
    }
    if let Some(m) = &r.maintenance {
        let mut maintenance = json!({
            "handle": [static_response(503, &[("Retry-After", &m.retry_after_s.to_string()),
                                            ("Content-Type", "text/html; charset=utf-8")], &m.page)],
            "terminal": true,
        });
        if !public.is_empty() {
            maintenance["match"] = json!([{ "not": [{ "path": public }] }]);
        }
        routes.push(maintenance);
    }
    if let Auth::Basic { users } = &r.auth {
        let accounts: Vec<Value> = users
            .iter()
            .map(|u| json!({ "username": u.name, "password": STANDARD.encode(&u.bcrypt) }))
            .collect();
        let mut gate = json!({
            "handle": [{ "handler": "authentication", "providers": { "http_basic": {
                "accounts": accounts, "hash": { "algorithm": "bcrypt" } } } }],
        });
        if !public.is_empty() {
            gate["match"] = json!([{ "not": [{ "path": public }] }]);
        }
        routes.push(gate);
    }
    if let (true, Some(socket)) = (r.auth.is_gate(), gate) {
        routes.push(gate_check(r, socket, &public));
        routes.extend(keep_gate_cookie());
    }
    for redirect in &r.redirects {
        routes.push(json!({
            "match": [{ "path": [redirect.from_path] }],
            "handle": [static_response(redirect.status, &[("Location", &redirect.to)], "")],
            "terminal": true,
        }));
    }
    // What the proxy keeps (certificates, the HTTPS redirect, the route's redirects, the
    // maintenance flag, addresses and rate limits) came first; the gateway decides the rest, and
    // what it lets in comes back through the inner listener (spec 088 decision 8).
    if r.auth.is_app() {
        let handle = match options.apps_socket.as_deref() {
            Some(socket) => vec![
                json!({ "handler": "request_body", "max_size": r.body_limit }),
                to_gateway(r, socket),
            ],
            // Between the node's gateways, or before the first: closed, never the app.
            None => vec![static_response(
                503,
                &[("Retry-After", GATEWAY_AWAY_RETRY)],
                "the app gateway is starting",
            )],
        };
        routes.push(json!({ "handle": handle, "terminal": true }));
        return routes;
    }
    routes.push(json!({ "handle": to_app(r), "terminal": true }));
    routes
}

/// The hand-off to the node's app gateway: the request as it came, streamed both ways, and an open
/// stream kept while the gateway that checks it drains. Each request connects anew: a kept
/// connection would still reach the gateway before a switch, and one it closes while a request is
/// on its way loses that request.
fn to_gateway(r: &HttpRoute, socket: &str) -> Value {
    let mut proxy = json!({
        "handler": "reverse_proxy",
        "upstreams": [{ "dial": format!("unix/{socket}") }],
        "transport": {
            "protocol": "http",
            "keep_alive": { "enabled": false },
            "read_timeout": format!("{}s", if r.sse { 3600 } else { r.timeouts.read_s }),
            "write_timeout": format!("{}s", if r.sse { 3600 } else { r.timeouts.write_s }),
        },
        "stream_close_delay": GATEWAY_STREAMS_KEPT,
    });
    if r.sse {
        proxy["flush_interval"] = json!(-1);
    }
    proxy
}

/// The inner listener's routes (spec 088 decision 8): each `app` route by the app's id and its
/// hosts and path, served as compiled; anything else is no route.
fn inner_routes(routes: &[&HttpRoute]) -> Vec<Value> {
    let mut out: Vec<Value> = routes
        .iter()
        .filter_map(|r| {
            let Auth::App { app } = &r.auth else {
                return None;
            };
            let mut matcher = json!({ "host": r.hosts, "header": { ROUTE_FIELD: [app] } });
            if let Some(path) = path_matcher(&r.path) {
                matcher["path"] = path;
            }
            let mut handle =
                vec![json!({ "handler": "headers", "request": { "delete": [ROUTE_FIELD] } })];
            handle.extend(to_app(r));
            if let Some(proxy) = handle.last_mut() {
                // The gateway wrote the caller's address and how the request came; the proxy would
                // write its own peer, the gateway's socket, in their place.
                let set = &mut proxy["headers"]["request"]["set"];
                for name in ["X-Forwarded-For", "X-Forwarded-Proto", "X-Forwarded-Host"] {
                    set[name] = json!([format!("{{http.request.header.{name}}}")]);
                }
                proxy["stream_close_delay"] = json!(GATEWAY_STREAMS_KEPT);
            }
            Some(json!({ "match": [matcher], "handle": handle, "terminal": true }))
        })
        .collect();
    out.push(not_found());
    out
}

/// The route's own way to its upstreams: the body's limit, rewrites, compression, the proxy.
fn to_app(r: &HttpRoute) -> Vec<Value> {
    let mut handle = vec![json!({ "handler": "request_body", "max_size": r.body_limit })];
    if r.strip_prefix && !r.path.trim_end_matches('/').is_empty() {
        handle.push(
            json!({ "handler": "rewrite", "strip_path_prefix": r.path.trim_end_matches('/') }),
        );
    }
    if let Some(prefix) = r.add_prefix.as_deref().map(|p| p.trim_end_matches('/')) {
        handle
            .push(json!({ "handler": "rewrite", "uri": format!("{prefix}{{http.request.uri}}") }));
    }
    if r.compression && !r.sse {
        handle.push(
            json!({ "handler": "encode", "encodings": { "zstd": {}, "gzip": {} },
                            "prefer": ["zstd", "gzip"] }),
        );
    }
    handle.push(proxy(r));
    handle
}

/// A route's upstream list as Caddy takes it (`PATCH /id/<proxy_id>/upstreams`): the resolved
/// addresses; an upstream without one is not served.
#[must_use]
pub fn upstreams(upstreams: &[Upstream]) -> Value {
    Value::Array(
        upstreams
            .iter()
            .filter_map(|u| u.address.as_ref())
            .map(|a| json!({ "dial": a }))
            .collect(),
    )
}

fn proxy(r: &HttpRoute) -> Value {
    let upstreams = upstreams(&r.upstreams);
    let mut transport = json!({
        "protocol": "http",
        "read_timeout": format!("{}s", if r.sse { 3600 } else { r.timeouts.read_s }),
        "write_timeout": format!("{}s", if r.sse { 3600 } else { r.timeouts.write_s }),
    });
    if matches!(r.protocol, Protocol::H2c | Protocol::Grpc) {
        transport["versions"] = json!(["h2c", "2"]);
    }
    let mut proxy = json!({
        "handler": "reverse_proxy",
        "@id": proxy_id(&r.id),
        "upstreams": upstreams,
        "transport": transport,
        // Passive checks only (decision 3): a refused connection is retried once elsewhere.
        "load_balancing": { "retries": 1 },
    });
    if r.sse {
        proxy["flush_interval"] = json!(-1);
    }
    let pages = page_responses(r);
    if !pages.is_empty() {
        proxy["handle_response"] = Value::Array(pages);
    }
    if !r.headers.request_set.is_empty() {
        let set: Map<String, Value> = r
            .headers
            .request_set
            .iter()
            .map(|(k, v)| (k.clone(), json!([v])))
            .collect();
        proxy["headers"] = json!({ "request": { "set": set } });
    }
    proxy
}

/// Drops the account header a client sent to a gated route, on every path: the app trusts the one
/// it gets, also on a public path, where nobody is asked and none is set (spec 088, decision 20).
fn drop_forged_account() -> Value {
    json!({ "handle": [{ "handler": "headers",
                         "request": { "delete": GATE_ACCOUNT_SPELLINGS } }] })
}

/// Keeps the gate's cookie from the app, on every path of a gated route: whoever holds it is the
/// person, and the app has no use for it (spec 088, decision 20). It follows the check, which reads
/// the cookie. The app's own cookies stay; a `Cookie` header with nothing left is dropped.
fn keep_gate_cookie() -> [Value; 2] {
    [
        json!({ "handle": [{ "handler": "headers", "request": { "replace": { "Cookie": [
            { "search_regexp": r"(^|;)\s*ever_gate\s*=[^;]*", "replace": "" },
            { "search_regexp": r"^[;\s]+", "replace": "" },
        ] } } }] }),
        json!({
            "match": [{ "not": [{ "header_regexp": { "Cookie": { "pattern": r"\S" } } }] }],
            "handle": [{ "handler": "headers", "request": { "delete": ["Cookie"] } }],
        }),
    ]
}

/// The `platform` gate's check (decision 4a): the agent is asked first, as a forward-auth. A
/// `2xx` lets the request on, naming the account the agent named; any other answer (a redirect
/// to sign in, a page saying why not) is the browser's. `public` paths skip it.
fn gate_check(r: &HttpRoute, socket: &str, public: &[Value]) -> Value {
    let mut check = json!({
        "handle": [{
            "handler": "reverse_proxy",
            "upstreams": [{ "dial": format!("unix/{socket}") }],
            "rewrite": { "method": "GET", "uri": GATE_CHECK },
            "headers": { "request": { "set": {
                "X-Ever-Route": [r.id],
                "X-Forwarded-Host": ["{http.request.host}"],
                "X-Forwarded-Uri": ["{http.request.uri}"],
            } } },
            "handle_response": [{
                "match": { "status_code": [2] },
                "routes": [{ "handle": [{ "handler": "headers", "request": { "set": {
                    GATE_ACCOUNT: [format!("{{http.reverse_proxy.header.{GATE_ACCOUNT}}}")],
                } } }] }],
            }],
        }],
    });
    if !public.is_empty() {
        check["match"] = json!([{ "not": [{ "path": public }] }]);
    }
    check
}

fn route(r: &HttpRoute, options: &Options) -> Value {
    let mut matcher = json!({ "host": r.hosts });
    if let Some(path) = path_matcher(&r.path) {
        matcher["path"] = path;
    }
    json!({
        "match": [matcher],
        "handle": [{ "handler": "subroute", "routes": route_handlers(r, options) }],
        "terminal": true,
    })
}

fn not_found() -> Value {
    json!({ "handle": [static_response(404, &[], "no route")], "terminal": true })
}

/// The HTTP server's routes: TLS hosts redirected to HTTPS (decision 7; ACME's HTTP-01 is
/// answered before this), plain routes, upstream-terminated routes for their trusted edge only
/// (decision 11), and a final 404.
fn plain_routes(routes: &[&HttpRoute], secure_hosts: &[String], options: &Options) -> Vec<Value> {
    let mut out = Vec::new();
    if !secure_hosts.is_empty() {
        out.push(json!({
            "match": [{ "host": secure_hosts }],
            "handle": [static_response(308, &[("Location",
                "https://{http.request.host}{http.request.uri}")], "")],
            "terminal": true,
        }));
    }
    for r in routes {
        match &r.tls {
            Tls::None => out.push(route(r, options)),
            Tls::UpstreamTerminated { trusted } => {
                let mut only = route(r, options);
                if let Some(subroutes) = only["handle"][0]["routes"].as_array_mut() {
                    subroutes.insert(
                        0,
                        json!({
                            "match": [{ "not": [{ "remote_ip": { "ranges": trusted } }] }],
                            "handle": [static_response(403, &[], "forbidden")],
                            "terminal": true,
                        }),
                    );
                }
                out.push(only);
            }
            Tls::Acme | Tls::Certificate { .. } => {}
        }
    }
    out.push(not_found());
    out
}

/// The `tls` app: ACME issuance for `acme_hosts`, and the names of layer-4 routes that end TLS
/// without a certificate of One's, through the configured directory; and the certificates One
/// sent.
fn tls_app(state: &EdgeState, acme_hosts: &[String], options: &Options) -> Map<String, Value> {
    let mut tls = Map::new();
    let mut acme_hosts = acme_hosts.to_vec();
    acme_hosts.extend(
        state
            .l4_routes
            .iter()
            .filter(|r| matches!(r.tls, L4Tls::Terminate { certificate: None }))
            .flat_map(|r| r.hosts.iter().cloned()),
    );
    acme_hosts.sort();
    acme_hosts.dedup();
    if !acme_hosts.is_empty() {
        let acme = state.settings.acme.as_ref();
        let mut issuer = json!({
            "module": "acme",
            "ca": acme.map_or(crate::LETS_ENCRYPT, |a| a.directory.as_str()),
        });
        // HTTP-01 and TLS-ALPN-01 unless the node turns one off (decision 8).
        let mut challenges = Map::new();
        if acme.is_some_and(|a| !a.http_01) {
            challenges.insert("http".into(), json!({ "disabled": true }));
        }
        if acme.is_some_and(|a| !a.tls_alpn_01) {
            challenges.insert("tls-alpn".into(), json!({ "disabled": true }));
        }
        if !challenges.is_empty() {
            issuer["challenges"] = Value::Object(challenges);
        }
        if let Some(email) = acme.and_then(|a| a.email.as_deref()) {
            issuer["email"] = json!(email);
        }
        if let Some(file) = &options.directory_roots_file {
            issuer["trusted_roots_pem_files"] = json!([file]);
        }
        tls.insert(
            "automation".into(),
            json!({ "policies": [{ "subjects": acme_hosts, "issuers": [issuer] }] }),
        );
    }
    if !state.certificates.is_empty() {
        let load: Vec<Value> = state
            .certificates
            .iter()
            .map(|c| json!({ "certificate": c.chain_pem, "key": c.key_pem, "tags": [c.id] }))
            .collect();
        tls.insert("certificates".into(), json!({ "load_pem": load }));
    }
    tls
}

/// Caddy's whole configuration for `state`, or the first route option it cannot serve yet.
///
/// # Errors
/// A [`Refusal`] naming the route and the option.
pub fn compile(state: &EdgeState, options: &Options) -> Result<Value, Refusal> {
    if let (Some(l4), false) = (state.l4_routes.first(), options.layer4_module) {
        return Err(Refusal {
            route: l4.id.clone(),
            option: "layer-4 routes (this edge's image has no layer-4 module)".into(),
        });
    }
    let mut routes: Vec<&HttpRoute> = state.http_routes.iter().collect();
    for r in &routes {
        if let Some(option) = unsupported(r, options) {
            return Err(Refusal {
                route: r.id.clone(),
                option: option.into(),
            });
        }
    }
    // The longest prefix first: Caddy takes the first route that matches.
    routes.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.id.cmp(&b.id)));
    let tls_hosts = |pick: fn(&Tls) -> bool| -> Vec<String> {
        let mut hosts: Vec<String> = routes
            .iter()
            .filter(|r| pick(&r.tls))
            .flat_map(|r| r.hosts.iter().cloned())
            .collect();
        hosts.sort();
        hosts.dedup();
        hosts
    };
    let acme_hosts = tls_hosts(|t| matches!(t, Tls::Acme));
    let provided_hosts = tls_hosts(|t| matches!(t, Tls::Certificate { .. }));
    let secure_hosts = tls_hosts(|t| matches!(t, Tls::Acme | Tls::Certificate { .. }));

    let mut https_routes: Vec<Value> = routes
        .iter()
        .filter(|r| matches!(r.tls, Tls::Acme | Tls::Certificate { .. }))
        .map(|r| route(r, options))
        .collect();
    https_routes.push(not_found());
    let plain_routes = plain_routes(&routes, &secure_hosts, options);
    let settings = &state.settings;
    let mut servers = Map::new();
    let mut protocols = vec!["h1", "h2"];
    if settings.http3 {
        protocols.push("h3");
    }
    servers.insert(
        "https".into(),
        json!({
            "listen": [format!(":{}", settings.https_port)],
            "protocols": protocols,
            "routes": https_routes,
            "automatic_https": { "disable_redirects": true, "skip_certificates": provided_hosts },
        }),
    );
    servers.insert(
        "http".into(),
        json!({
            "listen": [format!(":{}", settings.http_port)],
            "routes": plain_routes,
            "automatic_https": { "disable_redirects": true },
        }),
    );

    with_error_routes(&mut servers, &routes);

    with_inner(&mut servers, &routes, options);

    if options.access_log_socket.is_some() {
        // One access line for each request: the public listener's.
        for server in ["https", "http"] {
            servers[server]["logs"] = json!({ "default_logger_name": ACCESS_LOGGER });
        }
    }

    let tls = tls_app(state, &acme_hosts, options);
    let mut apps = json!({
        "http": {
            "http_port": settings.http_port,
            "https_port": settings.https_port,
            "servers": servers,
        },
    });
    if !tls.is_empty() {
        apps["tls"] = Value::Object(tls);
    }
    if !state.l4_routes.is_empty() {
        apps["layer4"] = layer4_app(&state.l4_routes);
    }
    let mut config = json!({
        // A load replaces the admin endpoint too: it stays on the socket, never on TCP
        // (A-H06-6), and the configuration is never written to disk by Caddy (Q-H06-6).
        "admin": {
            "listen": format!("unix/{}", options.admin_socket),
            "config": { "persist": false },
        },
        "apps": apps,
    });
    if let Some(socket) = &options.access_log_socket {
        let access = format!("http.log.access.{ACCESS_LOGGER}");
        config["logging"] = json!({ "logs": {
            "default": { "exclude": [access] },
            ACCESS_LOGGER: {
                "writer": { "output": "net", "address": format!("unix/{socket}"), "soft_start": true },
                "encoder": { "format": "json" },
                "include": [access],
            },
        } });
    }
    Ok(config)
}

/// The access logger's name.
const ACCESS_LOGGER: &str = "edge";

/// The `layer4` app (decision 16): a server per node port and transport, and on it a route per
/// layer-4 route, matched by its SNI names and its allow-list (a connection no route matches is
/// closed), ending TLS for `terminate`, then proxied. A route without upstreams has no Caddy
/// route, so its connections are closed.
fn layer4_app(routes: &[L4Route]) -> Value {
    let mut ports: BTreeMap<(u16, L4Protocol), Vec<&L4Route>> = BTreeMap::new();
    for r in routes {
        ports.entry((r.node_port, r.protocol)).or_default().push(r);
    }
    let servers: Map<String, Value> = ports
        .into_iter()
        .map(|((port, protocol), on_port)| {
            let transport = protocol.as_str();
            let routes: Vec<Value> = on_port
                .iter()
                .filter(|r| !r.upstreams.is_empty())
                .map(|r| l4_route(r))
                .collect();
            (
                format!("l4-{transport}-{port}"),
                json!({ "listen": [format!("{transport}/:{port}")], "routes": routes }),
            )
        })
        .collect();
    json!({ "servers": servers })
}

/// One layer-4 route's Caddy route.
fn l4_route(r: &L4Route) -> Value {
    let mut matcher = Map::new();
    if !r.hosts.is_empty() {
        matcher.insert("tls".into(), json!({ "sni": r.hosts }));
    }
    if !r.ip_allow.is_empty() {
        matcher.insert("remote_ip".into(), json!({ "ranges": r.ip_allow }));
    }
    let mut handle = Vec::new();
    if let L4Tls::Terminate { certificate } = &r.tls {
        let mut tls = json!({ "handler": "tls" });
        // One's certificate by its tag; otherwise the one ACME got for the SNI name.
        if let Some(id) = certificate {
            tls["connection_policies"] = json!([{ "certificate_selection": { "any_tag": [id] } }]);
        }
        handle.push(tls);
    }
    let transport = r.protocol.as_str();
    let upstreams: Vec<Value> = r
        .upstreams
        .iter()
        .map(|u| {
            let address = u.address.as_deref().unwrap_or_default();
            json!({ "dial": [format!("{transport}/{address}")] })
        })
        .collect();
    let mut proxy = json!({
        "handler": "proxy",
        "@id": proxy_id(&r.id),
        "upstreams": upstreams,
    });
    match r.proxy_protocol {
        ProxyProtocol::None => {}
        ProxyProtocol::V1 => proxy["proxy_protocol"] = json!("v1"),
        ProxyProtocol::V2 => proxy["proxy_protocol"] = json!("v2"),
    }
    if let Some(h) = &r.health {
        let mut active = json!({
            "interval": format!("{}s", h.interval_s),
            "timeout": format!("{}s", h.timeout_s),
            "rise": h.healthy,
            "fall": h.unhealthy,
        });
        if let Some(path) = &h.http_path {
            active["uri"] = json!(path);
        }
        proxy["health_checks"] = json!({ "active": active });
    }
    handle.push(proxy);
    let mut route = json!({ "handle": handle });
    if !matcher.is_empty() {
        route["match"] = json!([matcher]);
    }
    route
}

#[cfg(test)]
mod tests {
    use ever_one_edge_api::{
        AcmeSettings, Auth, BasicUser, CertificateBundle, EdgeState, HttpRoute, L4Health,
        L4Protocol, L4Route, L4Tls, Maintenance, ProxyProtocol, RateLimit, Redirect, Tls, Upstream,
    };
    use serde_json::{Value, json};

    use super::{Options, compile, proxy_id};

    fn up(name: &str) -> Upstream {
        Upstream {
            process: name.into(),
            port: 8080,
            address: Some(format!("10.0.0.2:{}", 8080)),
        }
    }

    fn options() -> Options {
        Options {
            admin_socket: "/run/ever-edge/admin.sock".into(),
            directory_roots_file: Some("/data/ever/acme-roots.pem".into()),
            access_log_socket: Some("/run/ever-edge/access.sock".into()),
            gate_socket: Some("/run/ever-edge/gate.sock".into()),
            apps_socket: Some("/run/ever-edge/gateway/apps-1.sock".into()),
            inner_socket: Some("/run/ever-edge/inner/inner.sock".into()),
            rate_limit_module: false,
            layer4_module: false,
        }
    }

    fn server<'a>(config: &'a Value, name: &str) -> &'a Value {
        &config["apps"]["http"]["servers"][name]
    }

    /// Decision 3a: access logs go to the agent's socket and name the route and the upstream.
    #[test]
    fn access_logs_go_to_the_agents_socket() {
        let mut r = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        r.tls = Tls::None;
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let logs = &config["logging"]["logs"];
        assert_eq!(
            logs["edge"]["writer"]["address"],
            "unix//run/ever-edge/access.sock"
        );
        assert_eq!(logs["edge"]["include"], json!(["http.log.access.edge"]));
        assert_eq!(logs["default"]["exclude"], json!(["http.log.access.edge"]));
        assert_eq!(
            server(&config, "http")["logs"]["default_logger_name"],
            "edge"
        );
        let first = &server(&config, "http")["routes"][0]["handle"][0]["routes"][0]["handle"];
        assert_eq!(first[0]["key"], "route");
        assert_eq!(first[0]["value"], "web/http");
        let none = compile(
            &state,
            &Options {
                access_log_socket: None,
                ..options()
            },
        )
        .unwrap();
        assert!(none.get("logging").is_none());
    }

    /// Decision 1, A-H06-6: the admin API stays on the unix socket and nothing is persisted;
    /// HTTP/3 is on; an empty state answers 404 everywhere.
    #[test]
    fn the_admin_api_stays_on_its_socket() {
        let config = compile(&EdgeState::default(), &options()).unwrap();
        assert_eq!(config["admin"]["listen"], "unix//run/ever-edge/admin.sock");
        assert_eq!(config["admin"]["config"]["persist"], false);
        assert_eq!(
            server(&config, "https")["protocols"],
            json!(["h1", "h2", "h3"])
        );
        assert_eq!(server(&config, "https")["listen"], json!([":443"]));
        assert_eq!(server(&config, "http")["listen"], json!([":80"]));
        let last = server(&config, "http")["routes"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(last["handle"][0]["status_code"], 404);
        assert!(config["apps"].get("tls").is_none());
    }

    /// Longest prefix first; a prefix matches itself and below it; the proxy carries its `@id`,
    /// prefixes are stripped or added, SSE flushes at once and skips compression.
    #[test]
    fn routes_are_ordered_and_compiled() {
        let mut api = HttpRoute::new("web/api", &["app.test"], vec![up("api")]);
        api.path = "/api".into();
        api.strip_prefix = true;
        api.add_prefix = Some("/v2".into());
        api.sse = true;
        let site = HttpRoute::new("web/site", &["app.test"], vec![up("site")]);
        let state = EdgeState {
            generation: 3,
            http_routes: vec![site, api],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let routes = server(&config, "https")["routes"].as_array().unwrap();
        assert_eq!(routes[0]["match"][0]["path"], json!(["/api", "/api/*"]));
        assert!(
            routes[1]["match"][0].get("path").is_none(),
            "/ matches every path"
        );
        let api_handle = routes[0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["handle"]
            .as_array()
            .unwrap()
            .clone();
        assert!(api_handle.iter().any(|h| h["strip_path_prefix"] == "/api"));
        assert!(
            api_handle
                .iter()
                .any(|h| h["uri"] == "/v2{http.request.uri}")
        );
        assert!(
            api_handle.iter().all(|h| h["handler"] != "encode"),
            "SSE is not compressed"
        );
        let proxy = api_handle.last().unwrap();
        assert_eq!(proxy["@id"], proxy_id("web/api"));
        assert_eq!(proxy["flush_interval"], -1);
        assert_eq!(proxy["upstreams"], json!([{ "dial": "10.0.0.2:8080" }]));
        assert_eq!(proxy_id("web/api"), "proxy-web-api");
    }

    /// Decisions 7, 8: ACME hosts get one automation policy on the configured directory (its
    /// roots trusted), HTTP-01 only; plain HTTP redirects them to HTTPS; plain-HTTP hosts are
    /// served on port 80; an uploaded certificate is loaded and skipped by automation.
    #[test]
    fn certificates_and_redirects_follow_each_hosts_tls() {
        let mut plain = HttpRoute::new("svc/http", &["plain.test"], vec![up("svc")]);
        plain.tls = Tls::None;
        let acme = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        let mut own = HttpRoute::new("own/http", &["own.test"], vec![up("own")]);
        own.tls = Tls::Certificate { id: "crt_1".into() };
        let mut state = EdgeState {
            generation: 1,
            http_routes: vec![plain, acme, own],
            certificates: vec![CertificateBundle {
                id: "crt_1".into(),
                hosts: vec!["own.test".into()],
                chain_pem: "CHAIN".into(),
                key_pem: "KEY".into(),
                deliver_to: Vec::new(),
            }],
            ..EdgeState::default()
        };
        state.settings.acme = Some(AcmeSettings {
            email: Some("ops@example.test".into()),
            directory_roots_pem: Some("PEM".into()),
            http_01: false,
            ..AcmeSettings::at("https://pebble:14000/dir")
        });
        let config = compile(&state, &options()).unwrap();
        let policy = &config["apps"]["tls"]["automation"]["policies"][0];
        assert_eq!(policy["subjects"], json!(["web.test"]));
        assert_eq!(policy["issuers"][0]["ca"], "https://pebble:14000/dir");
        assert_eq!(
            policy["issuers"][0]["trusted_roots_pem_files"],
            json!(["/data/ever/acme-roots.pem"])
        );
        assert_eq!(
            policy["issuers"][0]["challenges"],
            json!({ "http": { "disabled": true } }),
            "TLS-ALPN-01 only when the node turns HTTP-01 off"
        );
        assert_eq!(
            config["apps"]["tls"]["certificates"]["load_pem"][0]["tags"],
            json!(["crt_1"])
        );
        assert_eq!(
            server(&config, "https")["automatic_https"]["skip_certificates"],
            json!(["own.test"])
        );
        let http = server(&config, "http")["routes"].as_array().unwrap();
        assert_eq!(http[0]["match"][0]["host"], json!(["own.test", "web.test"]));
        assert_eq!(http[0]["handle"][0]["status_code"], 308);
        assert_eq!(http[1]["match"][0]["host"], json!(["plain.test"]));
        let https = server(&config, "https")["routes"].as_array().unwrap();
        assert!(
            https
                .iter()
                .all(|r| r["match"][0]["host"] != json!(["plain.test"]))
        );
    }

    /// Maintenance answers 503 with `Retry-After` except on public paths; basic auth spares them
    /// too; redirects, response headers, `noindex` and HSTS apply; an IP allow-list refuses
    /// others.
    #[test]
    fn route_options_compile_in_order() {
        let mut r = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        r.maintenance = Some(Maintenance {
            page: "<p>soon</p>".into(),
            retry_after_s: 60,
        });
        r.public_paths = vec!["/hooks".into()];
        r.auth = Auth::Basic {
            users: vec![BasicUser {
                name: "ada".into(),
                bcrypt: "$2a$10$hash".into(),
            }],
        };
        r.redirects = vec![Redirect {
            from_path: "/old".into(),
            to: "/new".into(),
            status: 308,
        }];
        r.noindex = true;
        r.hsts = true;
        r.ip_allow = vec!["10.0.0.0/8".into()];
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let sub = server(&config, "https")["routes"][0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(
            sub[0]["handle"][0]["handler"], "log_append",
            "the access line's fields first"
        );
        assert_eq!(
            sub[1]["handle"][0]["response"]["set"]["X-Robots-Tag"],
            json!(["noindex"])
        );
        assert_eq!(
            sub[1]["handle"][0]["response"]["set"]["Strict-Transport-Security"],
            json!(["max-age=31536000"])
        );
        assert_eq!(sub[2]["handle"][0]["status_code"], 403);
        assert_eq!(sub[3]["handle"][0]["status_code"], 503);
        assert_eq!(sub[3]["handle"][0]["headers"]["Retry-After"], json!(["60"]));
        assert_eq!(
            sub[3]["match"][0]["not"][0]["path"],
            json!(["/hooks", "/hooks/*"])
        );
        assert_eq!(
            sub[4]["handle"][0]["providers"]["http_basic"]["hash"]["algorithm"],
            "bcrypt"
        );
        assert_eq!(sub[5]["handle"][0]["headers"]["Location"], json!(["/new"]));
    }

    /// Decision 7: a host redirected by its domain's `www`/apex setting answers a 308 to the other
    /// host with the same path and query, after its response headers, and nothing else.
    #[test]
    fn a_redirected_host_answers_308_to_the_other_host() {
        let mut r = HttpRoute::new("web/http~to-www", &["acme.test"], vec![up("web")]);
        r.host_redirect = Some("www.acme.test".into());
        r.hsts = true;
        r.auth = Auth::Basic {
            users: vec![BasicUser {
                name: "u".into(),
                bcrypt: "$2a$10$hash".into(),
            }],
        };
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let sub = server(&config, "https")["routes"][0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(sub.len(), 3, "{sub:?}");
        assert_eq!(
            sub[1]["handle"][0]["response"]["set"]["Strict-Transport-Security"],
            json!(["max-age=31536000"])
        );
        assert_eq!(sub[2]["handle"][0]["status_code"], 308);
        assert_eq!(
            sub[2]["handle"][0]["headers"]["Location"],
            json!(["https://www.acme.test{http.request.uri}"])
        );
        assert!(!config.to_string().contains("authentication"));
    }

    /// Decision 7a (H06): a route's error pages answer for its upstream's 502, 503 and
    /// 504 (`handle_response`) and for the edge's own (the server's `errors` routes, matched by
    /// the route's host and path), on the server that serves the route.
    #[test]
    fn error_pages_answer_for_the_upstream_and_for_the_edge() {
        let mut r = HttpRoute::new("web/api", &["app.test"], vec![up("web")]);
        r.path = "/api".into();
        r.error_pages.insert(502, "<p>down</p>".into());
        r.error_pages.insert(504, "<p>slow</p>".into());
        let mut plain = HttpRoute::new("svc/http", &["plain.test"], vec![up("svc")]);
        plain.tls = Tls::None;
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r, plain],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let https = server(&config, "https");
        let proxy = https["routes"][0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|s| {
                s["handle"]
                    .as_array()?
                    .iter()
                    .find(|h| h["handler"] == "reverse_proxy")
            })
            .unwrap()
            .clone();
        let pages = proxy["handle_response"].as_array().unwrap();
        assert_eq!(pages.len(), 2, "{pages:?}");
        assert_eq!(pages[0]["match"]["status_code"], json!([502]));
        let answer = &pages[0]["routes"][0]["handle"][0];
        assert_eq!(answer["status_code"], 502);
        assert_eq!(answer["body"], "<p>down</p>");
        assert_eq!(
            answer["headers"]["Content-Type"],
            json!(["text/html; charset=utf-8"])
        );
        let errors = https["errors"]["routes"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[1]["match"][0]["host"], json!(["app.test"]));
        assert_eq!(errors[1]["match"][0]["path"], json!(["/api", "/api/*"]));
        assert_eq!(
            errors[1]["match"][0]["expression"],
            "{http.error.status_code} == 504"
        );
        assert_eq!(errors[1]["handle"][0]["body"], "<p>slow</p>");
        assert!(
            server(&config, "http").get("errors").is_none(),
            "the plain route has no pages"
        );
    }

    /// Decision 4a (H06): a gated route sends the sign-in callback to the agent's gate
    /// socket and asks it first for every other request, as a forward-auth. The account header
    /// comes from the agent, never the client. Public paths skip the question, and only that: on
    /// every path the client's account header is dropped first and the gate's cookie last, after the
    /// check that reads it (spec 088, decision 20). Without the socket, or over plain HTTP, the route
    /// is refused.
    #[test]
    fn a_gated_route_asks_the_agents_gate_first() {
        let mut r = HttpRoute::new("env/res/web", &["app.test"], vec![up("web")]);
        r.auth = Auth::Platform {
            roles: vec!["admin".into()],
        };
        r.public_paths = vec!["/healthz".into()];
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r.clone()],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let subroutes = server(&config, "https")["routes"][0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .clone();
        let at = |pick: &dyn Fn(&Value) -> bool| subroutes.iter().position(pick).unwrap();
        let callback = at(&|s| s["match"][0]["path"] == json!(["/.ever/auth/callback"]));
        assert_eq!(
            subroutes[callback]["handle"][0]["upstreams"][0]["dial"],
            "unix//run/ever-edge/gate.sock"
        );
        let drop = at(&|s| {
            s["handle"][0]["request"]["delete"]
                == json!([
                    "X-Ever-Account",
                    "X_Ever-Account",
                    "X-Ever_Account",
                    "X_Ever_Account"
                ])
        });
        let cookie = at(&|s| s["handle"][0]["request"]["replace"]["Cookie"].is_array());
        for (step, what) in [(drop, "the account header"), (cookie, "the gate's cookie")] {
            assert!(
                subroutes[step].get("match").is_none(),
                "{what} is dropped on every path"
            );
        }
        let check = at(&|s| s["handle"][0]["rewrite"]["uri"] == "/.ever/gate");
        let gate = &subroutes[check];
        let ask = &gate["handle"][0];
        assert_eq!(ask["upstreams"][0]["dial"], "unix//run/ever-edge/gate.sock");
        assert_eq!(ask["rewrite"]["method"], "GET");
        assert_eq!(
            ask["headers"]["request"]["set"]["X-Ever-Route"],
            json!(["env/res/web"])
        );
        assert_eq!(
            ask["headers"]["request"]["set"]["X-Forwarded-Uri"],
            json!(["{http.request.uri}"])
        );
        assert_eq!(
            ask["handle_response"][0]["match"]["status_code"],
            json!([2])
        );
        assert_eq!(
            ask["handle_response"][0]["routes"][0]["handle"][0]["request"]["set"]["X-Ever-Account"],
            json!(["{http.reverse_proxy.header.X-Ever-Account}"])
        );
        assert_eq!(
            gate["match"][0]["not"][0]["path"],
            json!(["/healthz", "/healthz/*"]),
            "public paths skip it"
        );
        let app = subroutes.len() - 1;
        assert!(
            drop < callback && callback < check && check < cookie && cookie < app,
            "the forged header, the callback, the check, the gate's cookie, then the app"
        );
        // Without the agent's socket, or over plain HTTP (the cookie is `Secure`): refused.
        let no_socket = compile(
            &state,
            &Options {
                gate_socket: None,
                ..options()
            },
        )
        .unwrap_err();
        assert!(no_socket.option.contains("gate socket"), "{no_socket:?}");
        let mut plain = r;
        plain.tls = Tls::None;
        let refused = compile(
            &EdgeState {
                generation: 1,
                http_routes: vec![plain],
                ..EdgeState::default()
            },
            &options(),
        )
        .unwrap_err();
        assert!(refused.option.contains("without HTTPS"), "{refused:?}");
    }

    /// What Caddy cannot serve yet is refused by name, never dropped silently.
    #[test]
    fn unsupported_options_are_refused_by_name() {
        let mut r = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        r.rate_limit = Some(RateLimit {
            requests_per_minute: 60,
            burst: 10,
            key: "ip".into(),
        });
        let state = EdgeState {
            generation: 1,
            http_routes: vec![r],
            ..EdgeState::default()
        };
        let refused = compile(&state, &options()).unwrap_err();
        assert_eq!(refused.route, "web/http");
        assert!(refused.option.contains("rate limits"));
    }

    /// With the module in the edge's image, a route's rate limit is two windows per caller, after
    /// the IP allow-list and before the app; by a header's value when asked.
    #[test]
    fn a_rate_limit_is_two_windows_per_caller_with_the_module() {
        let mut r = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        r.tls = Tls::None;
        r.ip_allow = vec!["10.0.0.0/8".into()];
        r.rate_limit = Some(RateLimit {
            requests_per_minute: 90,
            burst: 5,
            key: "ip".into(),
        });
        let state = |r: HttpRoute| EdgeState {
            generation: 1,
            http_routes: vec![r],
            ..EdgeState::default()
        };
        let with = Options {
            rate_limit_module: true,
            layer4_module: true,
            ..options()
        };
        let config = compile(&state(r.clone()), &with).unwrap();
        let subroutes = server(&config, "http")["routes"][0]["handle"][0]["routes"]
            .as_array()
            .unwrap()
            .clone();
        let at = |handler: &str| {
            subroutes
                .iter()
                .position(|s| s["handle"][0]["handler"] == handler)
                .unwrap()
        };
        let limited = &subroutes[at("rate_limit")]["handle"][0]["rate_limits"];
        assert_eq!(
            limited["web/http~minute"],
            json!({ "key": "{http.request.client_ip}", "window": "1m", "max_events": 90 })
        );
        assert_eq!(limited["web/http~second"]["window"], "1s");
        assert_eq!(limited["web/http~second"]["max_events"], 2 + 5);
        let allow = subroutes
            .iter()
            .position(|s| s.to_string().contains("remote_ip"))
            .unwrap();
        let app = subroutes.len() - 1;
        assert!(subroutes[app].to_string().contains("reverse_proxy"));
        assert!(allow < at("rate_limit") && at("rate_limit") < app);

        r.rate_limit = Some(RateLimit {
            requests_per_minute: 10,
            burst: 0,
            key: "header:X-Api-Key".into(),
        });
        let config = compile(&state(r), &with).unwrap();
        let text = config.to_string();
        assert!(text.contains("{http.request.header.X-Api-Key}"), "{text}");
        assert!(text.contains(r#""max_events":1"#), "{text}");
    }

    /// Decision 16's routes: a plain TCP route (allow-list, PROXY header, health checks), three
    /// TLS routes sharing a port (One's certificate, ACME's, passthrough), a UDP route and a
    /// route without upstreams.
    fn layer4_state() -> EdgeState {
        let route = |id: &str, port: u16, protocol: L4Protocol, upstreams: Vec<Upstream>| L4Route {
            id: id.into(),
            node_port: port,
            protocol,
            tls: L4Tls::None,
            hosts: Vec::new(),
            ip_allow: Vec::new(),
            proxy_protocol: ProxyProtocol::None,
            upstreams,
            health: None,
        };
        let tls = |id: &str, host: &str, tls: L4Tls| L4Route {
            tls,
            hosts: vec![host.into()],
            ..route(id, 16000, L4Protocol::Tcp, vec![up(id)])
        };
        let mut db = route("db/sql", 15432, L4Protocol::Tcp, vec![up("db"), up("db2")]);
        db.ip_allow = vec!["10.0.0.0/8".into()];
        db.proxy_protocol = ProxyProtocol::V2;
        db.health = Some(L4Health {
            http_path: Some("/health".into()),
            interval_s: 10,
            timeout_s: 2,
            healthy: 2,
            unhealthy: 3,
        });
        EdgeState {
            generation: 1,
            l4_routes: vec![
                db,
                tls(
                    "a/tls",
                    "a.test",
                    L4Tls::Terminate {
                        certificate: Some("c1".into()),
                    },
                ),
                tls("b/tls", "b.test", L4Tls::Terminate { certificate: None }),
                tls("p/tls", "p.test", L4Tls::Passthrough),
                route("dns/udp", 15353, L4Protocol::Udp, vec![up("dns")]),
                route("idle/sql", 17000, L4Protocol::Tcp, Vec::new()),
            ],
            certificates: vec![CertificateBundle {
                id: "c1".into(),
                hosts: vec!["a.test".into()],
                chain_pem: "chain".into(),
                key_pem: "key".into(),
                deliver_to: Vec::new(),
            }],
            ..EdgeState::default()
        }
    }

    /// The configuration for [`layer4_state`] on an image with the module.
    fn layer4_config() -> Value {
        let with = Options {
            layer4_module: true,
            ..options()
        };
        compile(&layer4_state(), &with).unwrap()
    }

    /// Decision 16: layer-4 routes become the `layer4` app, a server per node port and
    /// transport; allow-lists, the PROXY protocol and health checks go on each route, and a route
    /// without upstreams gets none. Without the module they are refused.
    #[test]
    fn layer4_routes_compile_to_the_layer4_app() {
        let refused = compile(&layer4_state(), &options()).unwrap_err();
        assert_eq!(refused.route, "db/sql");
        assert!(refused.option.contains("layer-4 module"), "{refused}");

        let config = layer4_config();
        let servers = &config["apps"]["layer4"]["servers"];
        let names: Vec<&String> = servers.as_object().unwrap().keys().collect();
        assert_eq!(
            names,
            [
                "l4-tcp-15432",
                "l4-tcp-16000",
                "l4-tcp-17000",
                "l4-udp-15353"
            ]
        );

        let sql = &servers["l4-tcp-15432"];
        assert_eq!(sql["listen"], json!(["tcp/:15432"]));
        assert_eq!(
            sql["routes"][0]["match"],
            json!([{ "remote_ip": { "ranges": ["10.0.0.0/8"] } }])
        );
        let proxy = &sql["routes"][0]["handle"][0];
        assert_eq!(proxy["handler"], "proxy");
        assert_eq!(proxy["@id"], proxy_id("db/sql"));
        assert_eq!(
            proxy["upstreams"],
            json!([{ "dial": ["tcp/10.0.0.2:8080"] }, { "dial": ["tcp/10.0.0.2:8080"] }])
        );
        assert_eq!(proxy["proxy_protocol"], "v2");
        assert_eq!(
            proxy["health_checks"],
            json!({ "active": {
                "interval": "10s", "timeout": "2s", "rise": 2, "fall": 3, "uri": "/health",
            } })
        );

        assert_eq!(servers["l4-udp-15353"]["listen"], json!(["udp/:15353"]));
        assert_eq!(
            servers["l4-udp-15353"]["routes"][0]["handle"][0]["upstreams"],
            json!([{ "dial": ["udp/10.0.0.2:8080"] }])
        );
        assert!(servers["l4-udp-15353"]["routes"][0].get("match").is_none());
        assert_eq!(servers["l4-tcp-17000"]["routes"], json!([]));
    }

    /// Decision 16: TLS routes on one port are told apart by SNI name; `terminate` ends TLS with
    /// One's certificate (by its tag) or ACME's, and `passthrough` only proxies.
    #[test]
    fn tls_routes_share_a_layer4_port_by_sni() {
        let config = layer4_config();
        let servers = &config["apps"]["layer4"]["servers"];
        let shared = servers["l4-tcp-16000"]["routes"].as_array().unwrap();
        assert_eq!(shared.len(), 3);
        let sni = |i: usize| shared[i]["match"][0]["tls"]["sni"].clone();
        assert_eq!(
            [sni(0), sni(1), sni(2)],
            [json!(["a.test"]), json!(["b.test"]), json!(["p.test"])]
        );
        assert_eq!(
            shared[0]["handle"][0],
            json!({ "handler": "tls", "connection_policies": [
                { "certificate_selection": { "any_tag": ["c1"] } },
            ] })
        );
        assert_eq!(shared[1]["handle"][0], json!({ "handler": "tls" }));
        assert_eq!(shared[1]["handle"][1]["handler"], "proxy");
        assert_eq!(shared[2]["handle"].as_array().unwrap().len(), 1);
        assert_eq!(shared[2]["handle"][0]["handler"], "proxy");

        // ACME for the name that ends TLS without One's certificate, and only for it.
        assert_eq!(
            config["apps"]["tls"]["automation"]["policies"][0]["subjects"],
            json!(["b.test"])
        );
        assert_eq!(
            config["apps"]["tls"]["certificates"]["load_pem"][0]["tags"],
            json!(["c1"])
        );
    }

    fn app_route() -> HttpRoute {
        let mut r = HttpRoute::new("notes/web", &["notes.example.com"], vec![up("notes")]);
        r.auth = Auth::App {
            app: "app_notes".into(),
        };
        r.redirects = vec![Redirect {
            from_path: "/old".into(),
            to: "/new".into(),
            status: 308,
        }];
        r.maintenance = Some(Maintenance {
            page: "<p>back soon</p>".into(),
            retry_after_s: 60,
        });
        r
    }

    /// Spec 088 decision 8: the public listener keeps what the proxy keeps (the route's redirects,
    /// the maintenance flag) and then hands the request to the gateway's socket; the app's
    /// upstreams are only behind the inner listener, which picks the route by the app's id, its
    /// host and path, takes the field off, and keeps the address the gateway wrote.
    #[test]
    fn an_app_route_goes_through_the_gateway_and_back_by_the_inner_listener() {
        let state = EdgeState {
            generation: 1,
            http_routes: vec![app_route()],
            ..EdgeState::default()
        };
        let config = compile(&state, &options()).unwrap();
        let public = &server(&config, "https")["routes"][0]["handle"][0]["routes"];
        let public = public.as_array().unwrap();
        let text = serde_json::to_string(public).unwrap();
        assert!(
            !text.contains("10.0.0.2"),
            "no app upstream on the public side: {text}"
        );
        let at = |needle: &str| {
            public
                .iter()
                .position(|r| serde_json::to_string(r).unwrap().contains(needle))
                .unwrap_or_else(|| panic!("{needle}"))
        };
        let (redirect, maintenance) = (at("/old"), at("back soon"));
        let gateway = at("apps-1.sock");
        assert!(maintenance < redirect && redirect < gateway, "{text}");
        let hand_off = &public[gateway]["handle"];
        assert_eq!(hand_off[0]["handler"], "request_body");
        assert_eq!(
            hand_off[1]["upstreams"][0]["dial"],
            "unix//run/ever-edge/gateway/apps-1.sock"
        );
        assert_eq!(
            hand_off[1]["stream_close_delay"],
            super::GATEWAY_STREAMS_KEPT
        );
        assert_eq!(hand_off[1]["transport"]["keep_alive"]["enabled"], false);
        assert!(!text.contains("X-Ever-Route"), "{text}");

        let inner = server(&config, "inner");
        assert_eq!(
            inner["listen"],
            json!(["unix//run/ever-edge/inner/inner.sock|0660"])
        );
        assert_eq!(inner["automatic_https"]["disable"], true);
        assert!(
            inner.get("logs").is_none(),
            "one access line, the public one"
        );
        let routes = inner["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2, "the route, then no route");
        assert_eq!(
            routes[0]["match"][0],
            json!({ "host": ["notes.example.com"], "header": { "X-Ever-Route": ["app_notes"] } })
        );
        let handle = routes[0]["handle"].as_array().unwrap();
        assert_eq!(handle[0]["request"]["delete"], json!(["X-Ever-Route"]));
        let proxy = handle.last().unwrap();
        assert_eq!(proxy["@id"], proxy_id("notes/web"));
        assert_eq!(proxy["upstreams"][0]["dial"], "10.0.0.2:8080");
        assert_eq!(
            proxy["headers"]["request"]["set"]["X-Forwarded-For"],
            json!(["{http.request.header.X-Forwarded-For}"])
        );
        assert_eq!(routes[1]["handle"][0]["status_code"], 404);
    }

    /// An `app` route needs an edge with an inner listener, and its public paths are the gateway's
    /// to say; while no gateway serves, the route answers 503 itself and there is no inner
    /// listener; a state without such a route has none either.
    #[test]
    fn an_app_route_needs_the_gateway() {
        let state = EdgeState {
            generation: 1,
            http_routes: vec![app_route()],
            ..EdgeState::default()
        };
        let no_inner = Options {
            inner_socket: None,
            ..options()
        };
        let refused = compile(&state, &no_inner).unwrap_err();
        assert!(refused.option.contains("inner listener"), "{refused:?}");
        let away = Options {
            apps_socket: None,
            ..options()
        };
        let config = compile(&state, &away).unwrap();
        let text = serde_json::to_string(&config).unwrap();
        assert!(text.contains("\"status_code\":503"), "{text}");
        assert!(!text.contains("10.0.0.2"), "never the app: {text}");
        assert!(server(&config, "inner").is_null());
        let mut public = app_route();
        public.public_paths = vec!["/share".into()];
        let refused = compile(
            &EdgeState {
                generation: 1,
                http_routes: vec![public],
                ..EdgeState::default()
            },
            &options(),
        )
        .unwrap_err();
        assert!(refused.option.contains("public paths"), "{refused:?}");
        let plain = HttpRoute::new("web/http", &["web.test"], vec![up("web")]);
        let config = compile(
            &EdgeState {
                generation: 1,
                http_routes: vec![plain],
                ..EdgeState::default()
            },
            &options(),
        )
        .unwrap();
        assert!(server(&config, "inner").is_null());
    }
}
