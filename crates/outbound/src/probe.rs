//! Uptime probes (spec 037 / H16 decisions 29-30): one run of an http, tcp, tls or dns check, for
//! One's probe role and for a node's `probe.run` alike. Where a run may go is its [`Reach`]:
//!
//! - [`Reach::Public`] is One's: `https` to public addresses only (names resolved once and refused
//!   when any answer is reserved), and on a loopback installation `http` to `localhost`.
//! - [`Reach::Private`] is a node's, inside the workspace's own network: `http` or `https` to any
//!   address but link-local and metadata ones.
//!
//! A run never follows a name to a barred address, follows at most [`MAX_REDIRECTS`] redirects
//! (each checked like the first URL), reads at most [`MAX_BODY`] of an answer, and tells an error
//! by its coarse reason only (never an address or a body).

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::public::{self, PublicError};

/// The most redirects an http check follows.
pub const MAX_REDIRECTS: usize = 5;
/// The part of an answer an http check reads.
pub const MAX_BODY: usize = 1 << 20;
/// How long before a certificate ends a tls check warns, in seconds (14 days).
pub const WARN_SECONDS: i64 = 14 * 86_400;
/// The longest text an http check looks for.
pub const MAX_NEEDLE: usize = 200;

/// An http check's method.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    /// `GET`.
    #[default]
    Get,
    /// `HEAD`.
    Head,
    /// `POST` (no body).
    Post,
}

/// An http check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// The URL.
    pub url: String,
    /// The method.
    #[serde(default)]
    pub method: Method,
    /// The statuses that pass: `200-399`, `200,204`, `200-299,301`.
    #[serde(default = "default_expect")]
    pub expect: String,
    /// Text the answer must hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contains: Option<String>,
    /// Text the answer must not hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_contains: Option<String>,
}

fn default_expect() -> String {
    "200-399".into()
}

/// A tcp check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tcp {
    /// The host: a name or an address.
    pub host: String,
    /// The port.
    pub port: u16,
}

/// A tls check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    /// The host name the certificate must be for.
    pub host: String,
    /// The port.
    #[serde(default = "https_port")]
    pub port: u16,
}

const fn https_port() -> u16 {
    443
}

/// A dns check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dns {
    /// The name.
    pub name: String,
    /// Addresses one of which it must resolve to; any when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expect: Vec<IpAddr>,
}

/// What a probe reaches: a kind and its config (`{ "kind": "http", "config": { … } }` on the
/// wire, as a node's `probe.run` takes it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "config", rename_all = "lowercase")]
pub enum Target {
    /// An http answer.
    Http(Http),
    /// A tcp connection.
    Tcp(Tcp),
    /// A tls certificate.
    Tls(Tls),
    /// A name resolving.
    Dns(Dns),
}

/// Where a run may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// One's probe role: public addresses only (`localhost` on a loopback installation).
    Public {
        /// The installation answers on loopback.
        loopback: bool,
    },
    /// A node's: the workspace's own network, every address but link-local and metadata ones.
    Private,
}

impl Reach {
    const fn private(self) -> bool {
        matches!(self, Self::Private)
    }
}

/// A run's result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Whether it passed.
    pub ok: bool,
    /// How long it took, in milliseconds.
    pub latency_ms: u64,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What passed but needs a look (a certificate ending soon).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// An http answer's status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl Outcome {
    /// A failed run that took since `started`.
    #[must_use]
    pub fn failed(started: Instant, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            latency_ms: elapsed(started),
            error: Some(error.into()),
            ..Self::default()
        }
    }

    /// A passing run that took since `started`.
    #[must_use]
    pub fn passed(started: Instant) -> Self {
        Self {
            ok: true,
            latency_ms: elapsed(started),
            ..Self::default()
        }
    }
}

fn elapsed(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The status ranges of `expect` (`200-399`, `200,204`).
///
/// # Errors
/// What is wrong with it.
pub fn statuses(expect: &str) -> Result<Vec<(u16, u16)>, String> {
    let bad = || format!("`expect` is status ranges like `200-399` or `200,204`, not {expect:?}");
    let mut out = Vec::new();
    for part in expect.split(',') {
        let part = part.trim();
        let (from, to) = part.split_once('-').unwrap_or((part, part));
        let (from, to): (u16, u16) = (
            from.trim().parse().map_err(|_| bad())?,
            to.trim().parse().map_err(|_| bad())?,
        );
        if !(100..=599).contains(&from) || !(100..=599).contains(&to) || from > to {
            return Err(bad());
        }
        out.push((from, to));
    }
    if out.is_empty() || out.len() > 10 {
        return Err(bad());
    }
    Ok(out)
}

/// `raw` as a URL `reach` may ask for.
///
/// # Errors
/// Why it may not.
pub fn check_url(raw: &str, reach: Reach) -> Result<url::Url, String> {
    match reach {
        Reach::Public { loopback } => {
            public::check_url(raw, loopback, false).map_err(|e| e.to_string())
        }
        Reach::Private => {
            let url = public::check_url(raw, false, true)
                .or_else(|e| {
                    // A node may ask its own network over plain http.
                    let mut https = url::Url::parse(raw).map_err(|_| e.clone())?;
                    if https.scheme() != "http" || https.set_scheme("https").is_err() {
                        return Err(e);
                    }
                    public::check_url(https.as_str(), false, true)?;
                    url::Url::parse(raw).map_err(|_| e)
                })
                .map_err(|e| e.to_string())?;
            Ok(url)
        }
    }
}

/// What is wrong with `target` for `reach`, before it runs.
///
/// # Errors
/// What is wrong with it, for the caller.
pub fn check(target: &Target, reach: Reach) -> Result<(), String> {
    match target {
        Target::Http(c) => {
            check_url(&c.url, reach).map_err(|e| format!("`url`: {e}"))?;
            statuses(&c.expect)?;
            for needle in [&c.contains, &c.not_contains].into_iter().flatten() {
                if needle.is_empty() || needle.len() > MAX_NEEDLE {
                    return Err(format!(
                        "`contains` and `not_contains` are 1 to {MAX_NEEDLE} characters"
                    ));
                }
            }
            if c.method == Method::Head && c.contains.is_some() {
                return Err("a HEAD answer has no body to look in".into());
            }
            Ok(())
        }
        Target::Tcp(Tcp { host, port }) | Target::Tls(Tls { host, port }) => {
            host_name(host, reach)?;
            if *port == 0 {
                return Err("a port is 1-65535".into());
            }
            Ok(())
        }
        Target::Dns(c) => {
            if c.name.parse::<IpAddr>().is_ok() {
                return Err("a dns check resolves a name, not an address".into());
            }
            host_name(&c.name, reach)?;
            if c.expect.len() > 10 {
                return Err("at most 10 expected addresses".into());
            }
            Ok(())
        }
    }
}

/// A host a check dials: a name of letters, digits, `-` and `.`, or an address `reach` allows.
fn host_name(host: &str, reach: Reach) -> Result<(), String> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match reach {
            Reach::Public { loopback } if loopback && ip.is_loopback() => Ok(()),
            _ if public::is_barred(ip, reach.private()) => Err(match reach {
                Reach::Public { .. } => "checks from One reach public addresses only".into(),
                Reach::Private => "a check never reaches a link-local or metadata address".into(),
            }),
            _ => Ok(()),
        };
    }
    let ok = (1..=253).contains(&bare.len())
        && bare.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
    if !ok {
        return Err(format!("{host:?} is not a host name"));
    }
    if bare.eq_ignore_ascii_case("localhost") && matches!(reach, Reach::Public { loopback: false })
    {
        return Err("checks from One reach public addresses only".into());
    }
    Ok(())
}

/// Runs `target` once within `timeout`, sending `headers` with an http check.
pub async fn run(
    target: &Target,
    headers: &BTreeMap<String, String>,
    reach: Reach,
    timeout: Duration,
) -> Outcome {
    let started = Instant::now();
    let go = async {
        match target {
            Target::Http(c) => http(c, headers, reach, timeout, started).await,
            Target::Tcp(c) => match connect(&c.host, c.port, reach).await {
                Ok(_) => Outcome::passed(started),
                Err(e) => Outcome::failed(started, e),
            },
            Target::Tls(c) => tls(c, reach, started).await,
            Target::Dns(c) => dns(c, reach, started).await,
        }
    };
    tokio::time::timeout(timeout, go).await.unwrap_or_else(|_| {
        Outcome::failed(started, format!("no answer within {} s", timeout.as_secs()))
    })
}

async fn http(
    c: &Http,
    headers: &BTreeMap<String, String>,
    reach: Reach,
    timeout: Duration,
    started: Instant,
) -> Outcome {
    let Ok(passing) = statuses(&c.expect) else {
        return Outcome::failed(started, "the expected statuses do not read");
    };
    let mut url = match check_url(&c.url, reach) {
        Ok(u) => u,
        Err(e) => return Outcome::failed(started, e),
    };
    let mut redirects = 0;
    let response = loop {
        let local = matches!(reach, Reach::Public { loopback: true })
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        let Ok(client) = public::client(local || reach.private(), timeout) else {
            return Outcome::failed(started, "no client");
        };
        let method = match c.method {
            Method::Get => reqwest::Method::GET,
            Method::Head => reqwest::Method::HEAD,
            Method::Post => reqwest::Method::POST,
        };
        let mut ask = client
            .request(method, url.clone())
            .header("user-agent", "ever-one-uptime/1");
        for (name, value) in headers {
            ask = ask.header(name.as_str(), value.as_str());
        }
        let response = match ask.send().await {
            Ok(r) => r,
            Err(e) => return Outcome::failed(started, public::reason(&e).to_string()),
        };
        if !response.status().is_redirection() {
            break response;
        }
        let Some(next) = response
            .headers()
            .get("location")
            .and_then(|l| l.to_str().ok())
            .and_then(|l| url.join(l).ok())
        else {
            break response;
        };
        redirects += 1;
        if redirects > MAX_REDIRECTS {
            return Outcome::failed(started, format!("more than {MAX_REDIRECTS} redirects"));
        }
        url = match check_url(next.as_str(), reach) {
            Ok(u) => u,
            Err(e) => return Outcome::failed(started, format!("a redirect: {e}")),
        };
    };
    let status = response.status().as_u16();
    if !passing
        .iter()
        .any(|(from, to)| (*from..=*to).contains(&status))
    {
        let mut out = Outcome::failed(started, format!("status {status}, not {}", c.expect));
        out.status = Some(status);
        return out;
    }
    if c.contains.is_some() || c.not_contains.is_some() {
        let body = match head_of(response).await {
            Ok(b) => b,
            Err(e) => return Outcome::failed(started, e.to_string()),
        };
        let text = String::from_utf8_lossy(&body);
        let failed = |why: &str| {
            let mut out = Outcome::failed(started, why);
            out.status = Some(status);
            out
        };
        if let Some(needle) = &c.contains
            && !text.contains(needle.as_str())
        {
            return failed("the answer does not hold the expected text");
        }
        if let Some(needle) = &c.not_contains
            && text.contains(needle.as_str())
        {
            return failed("the answer holds the text it must not");
        }
    }
    let mut out = Outcome::passed(started);
    out.status = Some(status);
    out
}

/// The addresses of `host` that `reach` may dial.
async fn addresses(host: &str, port: u16, reach: Reach) -> Result<Vec<SocketAddr>, String> {
    match reach {
        Reach::Public { loopback } => public::resolve_allowing(host, port, loopback, &[])
            .await
            .map_err(|e| e.to_string()),
        Reach::Private => {
            let bare = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            let addrs: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
                Ok(ip) => vec![SocketAddr::new(ip, port)],
                Err(_) => tokio::net::lookup_host((bare, port))
                    .await
                    .map_err(|_| PublicError::Unreachable.to_string())?
                    .collect(),
            };
            if addrs.is_empty() {
                return Err(PublicError::Unreachable.to_string());
            }
            if addrs.iter().any(|a| public::is_barred(a.ip(), true)) {
                return Err("it resolves to a link-local or metadata address".into());
            }
            Ok(addrs)
        }
    }
}

async fn connect(host: &str, port: u16, reach: Reach) -> Result<tokio::net::TcpStream, String> {
    let addrs = addresses(host, port, reach).await?;
    let mut last = "the connection was refused".to_owned();
    for addr in addrs {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(stream) => return Ok(stream),
            Err(e) => last = coarse(&e),
        }
    }
    Err(last)
}

async fn tls(c: &Tls, reach: Reach, started: Instant) -> Outcome {
    let stream = match connect(&c.host, c.port, reach).await {
        Ok(s) => s,
        Err(e) => return Outcome::failed(started, e),
    };
    let Ok(name) = rustls::pki_types::ServerName::try_from(c.host.clone()) else {
        return Outcome::failed(started, "the host is not a server name");
    };
    let Some(config) = tls_config() else {
        return Outcome::failed(started, "no TLS client");
    };
    let connector = tokio_rustls::TlsConnector::from(config);
    let tls = match connector.connect(name, stream).await {
        Ok(tls) => tls,
        Err(e) => return Outcome::failed(started, format!("the certificate: {}", coarse(&e))),
    };
    let leaf = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first().cloned());
    let Some(ends) = leaf.as_ref().and_then(|der| not_after(der.as_ref())) else {
        return Outcome::failed(started, "the certificate does not read");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let mut out = Outcome::passed(started);
    if ends - now < WARN_SECONDS {
        out.warning = Some(format!(
            "the certificate ends in {} days",
            ((ends - now) / 86_400).max(0)
        ));
    }
    out
}

async fn dns(c: &Dns, reach: Reach, started: Instant) -> Outcome {
    let answers: Vec<IpAddr> = match tokio::net::lookup_host((c.name.as_str(), 0)).await {
        Ok(addrs) => addrs.map(|a| a.ip()).collect(),
        Err(_) => return Outcome::failed(started, "the name does not resolve"),
    };
    if answers.is_empty() {
        return Outcome::failed(started, "the name does not resolve");
    }
    // One's own resolver answers One's runs: a reserved answer is not told (it would show the
    // installation's own network), only refused. A node's network is the workspace's own.
    let local = matches!(reach, Reach::Public { loopback: true })
        && c.name.eq_ignore_ascii_case("localhost");
    if !local
        && answers
            .iter()
            .any(|ip| public::is_barred(*ip, reach.private()))
    {
        return Outcome::failed(started, "the name resolves to a reserved address");
    }
    if !c.expect.is_empty() && !answers.iter().any(|ip| c.expect.contains(ip)) {
        return Outcome::failed(started, "the name does not resolve to an expected address");
    }
    Outcome::passed(started)
}

/// The first [`MAX_BODY`] bytes of an answer (the rest is not read).
async fn head_of(mut response: reqwest::Response) -> Result<Vec<u8>, PublicError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| public::reason(&e))? {
        let room = MAX_BODY - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() >= MAX_BODY {
            break;
        }
    }
    Ok(body)
}

/// A connection error by its kind, never its text (which may name addresses).
fn coarse(e: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::ConnectionRefused => "the connection was refused".into(),
        ErrorKind::TimedOut => "the connection timed out".into(),
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => {
            "the connection was reset".into()
        }
        ErrorKind::InvalidData => "the certificate is not valid for this host".into(),
        _ => "the connection failed".into(),
    }
}

/// The public web PKI's roots, over `ring`.
fn tls_config() -> Option<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .ok()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Some(Arc::new(config))
}

/// When a DER certificate ends, in Unix seconds.
fn not_after(der: &[u8]) -> Option<i64> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    Some(cert.validity().not_after.timestamp())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap IS the test failing")]
mod tests;
