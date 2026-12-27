//! The probes and calls of the core kinds, through `crates/outbound::public`: `https` only (or
//! `http` to this machine on a loopback installation), never a private, loopback or link-local
//! address unless the operator allows private addresses, no redirect, no proxy, bounded time.

use std::net::SocketAddr;
use std::time::Duration;

use ever_one_flow_api::step::CUT_MARGIN;
use ever_one_outbound::public::{self, PublicError};
use serde::Deserialize;
use time::OffsetDateTime;

/// The longest a probe may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most of an answer `http_request` keeps for the log: it reads [`CUT_MARGIN`] past it and
/// logs the answer cut to it once filtered, so a secret value across the cut is hidden whole.
pub const EXCERPT: usize = 4 * 1024;

/// Why a probe or a call did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Miss {
    /// The address may not be called (not `https`, a private address): no attempt will work.
    Refused(String),
    /// It answered, but not as expected, or not at all: another look may pass.
    Failed(String),
    /// The request may have reached it and been acted on, with no answer back (a call that is not
    /// `GET` or `HEAD`, cut off after it connected): sending it again could act twice.
    Unknown(String),
}

impl Miss {
    /// The reason, in words.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Refused(why) | Self::Failed(why) | Self::Unknown(why) => why,
        }
    }
}

fn public_miss(error: &PublicError) -> Miss {
    match error {
        PublicError::BadUrl(_) | PublicError::PrivateAddress => Miss::Refused(error.to_string()),
        _ => Miss::Failed(error.to_string()),
    }
}

/// Whether `host` names this machine.
fn local(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Whether the public URL names this machine, by the installation's own rule
/// (`PublicUrl::is_loopback`): `localhost` and `.localhost` names, `127/8` and `[::1]`. A user name
/// in front of the host does not count.
#[must_use]
pub fn is_loopback(public_url: &str) -> bool {
    ever_one_http_api::PublicUrl(public_url.to_owned()).is_loopback()
}

/// What an HTTP answer must be: `2xx` (the default), `3xx`, `4xx`, `5xx`, or one status.
#[must_use]
pub fn expected(expect: Option<&str>, status: u16) -> bool {
    match expect.unwrap_or("2xx") {
        "2xx" => (200..300).contains(&status),
        "3xx" => (300..400).contains(&status),
        "4xx" => (400..500).contains(&status),
        "5xx" => (500..600).contains(&status),
        exact => exact.parse::<u16>().is_ok_and(|want| want == status),
    }
}

/// The days from `now` to a certificate's end, from its DER.
///
/// # Errors
/// Not a certificate.
pub fn days_left(der: &[u8], now: OffsetDateTime) -> Result<(i64, OffsetDateTime), String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der)
        .map_err(|_| "the answer's certificate could not be read".to_owned())?;
    let end = OffsetDateTime::from_unix_timestamp(cert.validity().not_after.timestamp())
        .map_err(|_| "the certificate's end is out of range".to_owned())?;
    Ok(((end - now).whole_days(), end))
}

/// An HTTP probe: `GET url`, the status as expected.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpProbe {
    /// The address.
    pub url: String,
    /// `2xx` (default), `3xx`, `4xx`, `5xx` or one status.
    #[serde(default)]
    pub expect: Option<String>,
}

/// A TCP probe: a connection opens.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TcpProbe {
    /// The host name or address.
    pub host: String,
    /// The port.
    pub port: u16,
}

/// A certificate probe: a trusted TLS handshake whose certificate lasts at least `days` more.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateProbe {
    /// The host name.
    pub host: String,
    /// The port (443).
    #[serde(default)]
    pub port: Option<u16>,
    /// The fewest days left that pass (14).
    #[serde(default)]
    pub days: Option<i64>,
}

/// One probe, as `check` and `wait` take it: exactly one of `http`, `tcp`, `certificate`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Probe {
    /// An HTTP probe.
    #[serde(default)]
    pub http: Option<HttpProbe>,
    /// A TCP probe.
    #[serde(default)]
    pub tcp: Option<TcpProbe>,
    /// A certificate probe.
    #[serde(default)]
    pub certificate: Option<CertificateProbe>,
}

/// The rules for addresses: whether this installation is this machine (`http` to it is allowed
/// then), and whether the operator allows private addresses (an on-premises installation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Net {
    /// The installation's public URL names this machine.
    pub loopback: bool,
    /// Private addresses may be called.
    pub allow_private: bool,
}

impl Net {
    /// Checks a URL; answers it and whether its client may reach a private address (this
    /// machine on a loopback installation, or anything when the operator allows it).
    fn url(self, raw: &str) -> Result<(url::Url, bool), Miss> {
        let url = public::check_url(raw, self.loopback, self.allow_private)
            .map_err(|e| public_miss(&e))?;
        let here = self.loopback && url.host_str().is_some_and(local);
        Ok((url, self.allow_private || here))
    }

    fn client(private: bool, timeout: Duration, tls_info: bool) -> Result<reqwest::Client, Miss> {
        public::builder(private, timeout)
            .tls_info(tls_info)
            .build()
            .map_err(|e| Miss::Failed(format!("the HTTP client could not start: {e}")))
    }

    /// The addresses of `host:port`, refused when any is private (unless allowed), and with
    /// `allow_private` too when any is link-local or a cloud metadata address.
    async fn addresses(self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Miss> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| Miss::Failed(format!("`{host}` does not resolve")))?
            .collect();
        if addrs.is_empty() {
            return Err(Miss::Failed(format!("`{host}` does not resolve")));
        }
        let open = self.allow_private || self.loopback && local(host);
        if addrs.iter().any(|a| public::is_barred(a.ip(), open)) {
            return Err(Miss::Refused(PublicError::PrivateAddress.to_string()));
        }
        Ok(addrs)
    }

    /// Runs one probe at `now`; answers its outputs (`status`, `days_left`).
    ///
    /// # Errors
    /// [`Miss`].
    pub async fn probe(
        self,
        probe: &Probe,
        now: OffsetDateTime,
    ) -> Result<serde_json::Map<String, serde_json::Value>, Miss> {
        let mut out = serde_json::Map::new();
        match (&probe.http, &probe.tcp, &probe.certificate) {
            (Some(http), None, None) => {
                let status = self.get(http).await?;
                out.insert("status".into(), status.into());
            }
            (None, Some(tcp), None) => self.connect(tcp).await?,
            (None, None, Some(cert)) => {
                let (days, _) = self.certificate(cert, now).await?;
                out.insert("days_left".into(), days.into());
            }
            _ => {
                return Err(Miss::Refused(
                    "name exactly one of `http`, `tcp` or `certificate`".into(),
                ));
            }
        }
        Ok(out)
    }

    async fn get(self, probe: &HttpProbe) -> Result<u16, Miss> {
        let (url, private) = self.url(&probe.url)?;
        let client = Self::client(private, PROBE_TIMEOUT, false)?;
        let answer = client
            .get(url)
            .send()
            .await
            .map_err(|e| Miss::Failed(public::reason(&e).to_string()))?;
        let status = answer.status().as_u16();
        if expected(probe.expect.as_deref(), status) {
            Ok(status)
        } else {
            Err(Miss::Failed(format!(
                "it answered {status}, not {}",
                probe.expect.as_deref().unwrap_or("2xx")
            )))
        }
    }

    async fn connect(self, probe: &TcpProbe) -> Result<(), Miss> {
        let addrs = self.addresses(&probe.host, probe.port).await?;
        let mut last = String::from("nothing answered");
        for addr in addrs {
            match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect(addr))
                .await
            {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(e)) => last = e.kind().to_string(),
                Err(_) => last = "it timed out".into(),
            }
        }
        Err(Miss::Failed(format!(
            "{}:{} did not accept a connection ({last})",
            probe.host, probe.port
        )))
    }

    /// The certificate's days left and end, after a trusted handshake.
    async fn certificate(
        self,
        probe: &CertificateProbe,
        now: OffsetDateTime,
    ) -> Result<(i64, OffsetDateTime), Miss> {
        let port = probe.port.unwrap_or(443);
        let raw = format!("https://{}:{port}/", probe.host);
        let (url, private) = self.url(&raw)?;
        let client = Self::client(private, PROBE_TIMEOUT, true)?;
        let answer = client.head(url).send().await.map_err(|e| {
            Miss::Failed(format!(
                "no trusted TLS handshake with {}:{port} ({})",
                probe.host,
                public::reason(&e)
            ))
        })?;
        let der = answer
            .extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(reqwest::tls::TlsInfo::peer_certificate)
            .ok_or_else(|| Miss::Failed("the answer carried no certificate".into()))?;
        let (days, end) = days_left(der, now).map_err(Miss::Failed)?;
        let want = probe.days.unwrap_or(14);
        if days < want {
            return Err(Miss::Failed(format!(
                "the certificate ends in {days} days (want at least {want})"
            )));
        }
        Ok((days, end))
    }

    /// Calls `method url` with `headers`, `body` and the idempotency key; answers the status and
    /// at most [`EXCERPT`] and [`CUT_MARGIN`] bytes of the answer, for the caller to log cut to
    /// [`EXCERPT`] once it is filtered.
    ///
    /// # Errors
    /// [`Miss`].
    pub async fn call(
        self,
        method: &str,
        raw: &str,
        headers: &[(String, String)],
        body: Option<Vec<u8>>,
        key: &str,
    ) -> Result<(u16, String), Miss> {
        let (url, private) = self.url(raw)?;
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| Miss::Refused(format!("`{method}` is not an HTTP method")))?;
        let safe = matches!(method, reqwest::Method::GET | reqwest::Method::HEAD);
        let client = Self::client(private, Duration::from_secs(30), false)?;
        let mut request = client.request(method, url).header("idempotency-key", key);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(body) = body {
            request = request.body(body);
        }
        let mut answer = request.send().await.map_err(|e| {
            let why = public::reason(&e).to_string();
            // Never connected, or a call that changes nothing: another try is safe.
            if safe || e.is_connect() || e.is_builder() {
                Miss::Failed(why)
            } else {
                Miss::Unknown(format!(
                    "{why}; it may have been received, so it is not sent again"
                ))
            }
        })?;
        let status = answer.status().as_u16();
        let mut excerpt = Vec::new();
        while excerpt.len() < EXCERPT + CUT_MARGIN {
            match answer.chunk().await {
                Ok(Some(chunk)) => excerpt.extend_from_slice(&chunk),
                Ok(None) | Err(_) => break,
            }
        }
        excerpt.truncate(EXCERPT + CUT_MARGIN);
        Ok((status, String::from_utf8_lossy(&excerpt).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::{Miss, Net, TcpProbe, days_left, expected, is_loopback};
    use tokio::io::AsyncReadExt as _;

    /// A server on this machine that reads one request and closes without answering.
    async fn mute() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                drop(socket);
            }
        });
        port
    }

    /// A `POST` cut off after it was sent is not sent again (it may have acted); a `GET` cut
    /// off the same way, and a `POST` that never connected, may be tried again.
    #[tokio::test]
    async fn a_call_cut_off_after_it_was_sent_is_not_sent_again() {
        let net = Net {
            loopback: true,
            allow_private: false,
        };
        let mute_port = mute().await;
        let url = format!("http://127.0.0.1:{mute_port}/hook");
        let post = net
            .call("POST", &url, &[], Some(b"{}".to_vec()), "k1")
            .await;
        assert!(matches!(post, Err(Miss::Unknown(_))), "{post:?}");
        let get = net.call("GET", &url, &[], None, "k2").await;
        assert!(matches!(get, Err(Miss::Failed(_))), "control: {get:?}");
        // Control: nothing listens, so nothing was received.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let free = closed.local_addr().unwrap().port();
        drop(closed);
        let refused = net
            .call(
                "POST",
                &format!("http://127.0.0.1:{free}/hook"),
                &[],
                None,
                "k3",
            )
            .await;
        assert!(
            matches!(refused, Err(Miss::Failed(_))),
            "control: {refused:?}"
        );
    }

    /// The operator's `allow_private` lets a TCP probe reach a private or
    /// loopback address, never a link-local or cloud metadata one, however it is written; the
    /// probe is refused before it dials. Controls: a listener on loopback accepts with
    /// `allow_private`, and is refused without it.
    #[tokio::test]
    async fn a_tcp_probe_never_reaches_a_metadata_address() {
        let open = Net {
            loopback: false,
            allow_private: true,
        };
        for host in [
            "169.254.169.254",
            "fd00:ec2::254",
            "100.100.100.200",
            "::ffff:169.254.169.254",
            "fe80::1",
        ] {
            let probe = TcpProbe {
                host: host.into(),
                port: 80,
            };
            let refused = open.connect(&probe).await;
            assert!(
                matches!(refused, Err(Miss::Refused(_))),
                "{host}: {refused:?}"
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let here = TcpProbe {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        };
        let reached = open.connect(&here).await;
        assert!(reached.is_ok(), "control: {reached:?}");
        let closed = Net {
            loopback: false,
            allow_private: false,
        };
        let refused = closed.connect(&here).await;
        assert!(
            matches!(refused, Err(Miss::Refused(_))),
            "control: {refused:?}"
        );
    }

    #[test]
    fn statuses_match_a_class_or_one_value() {
        assert!(expected(None, 204));
        assert!(!expected(None, 301));
        assert!(expected(Some("5xx"), 503));
        assert!(expected(Some("404"), 404));
        assert!(!expected(Some("404"), 400));
        assert!(!expected(Some("nonsense"), 200));
    }

    #[test]
    fn days_left_reads_the_certificates_end() {
        let mut params = rcgen::CertificateParams::new(vec!["a.example".into()]).unwrap();
        params.not_before = time::OffsetDateTime::UNIX_EPOCH;
        params.not_after = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(30);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let now = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(10);
        let (days, _) = days_left(cert.der(), now).unwrap();
        assert_eq!(days, 20);
        assert!(days_left(b"not a certificate", now).is_err());
    }

    #[test]
    fn a_loopback_installation_is_this_machine_only() {
        assert!(is_loopback("http://127.0.0.1:8970"));
        assert!(is_loopback("http://localhost:8970"));
        assert!(!is_loopback("https://one.example.com"));
        assert!(!is_loopback("http://127.0.0.1@one.example.com"));
        // The installation's own rule takes a `.localhost` name too.
        assert!(!is_loopback("http://admin@localhost:8970"));
        assert!(!is_loopback("http://localhost:80@evil.example.com"));
        assert!(is_loopback("http://one.localhost:8970"));
    }
}
