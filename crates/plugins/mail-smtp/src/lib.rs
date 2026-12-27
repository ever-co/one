//! `mail-smtp` — delivers mail over SMTP (STARTTLS or implicit TLS) with lettre.
//!
//! Config `{"url", "from"}` or `ONE_SMTP_URL` / `ONE_MAIL_FROM`. The URL is lettre's form:
//! `smtps://user:pass@smtp.example.com:465` (implicit TLS) or
//! `smtp://user:pass@smtp.example.com:587?tls=required` (STARTTLS). Without a URL the plugin
//! starts dormant.
//!
//! Whatever the installation's own setting, it registers its factory for a team's own server
//! (spec 038 / H17 §3.2 item 7, [`TransportFactory`]): the same URL form, whose server's address
//! is checked as every customer-supplied destination is and dialled as checked.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_http_api::PublicUrl;
use ever_one_mail_api::{
    MailTransport, MailTransports, Message, OverrideConfig, TransportFactory, check_headers,
};
use ever_one_outbound::public::{Cidr, PublicError, resolve_allowing};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use lettre::message::header::{HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use serde::Deserialize;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("mail-smtp"),
    name: "Mail via SMTP",
    version: "0.1.0",
    description: "Delivers mail through any SMTP server.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["ONE_SMTP_URL", "ONE_MAIL_FROM"],
    storage: &[],
};

/// The default sender.
pub const DEFAULT_FROM: &str = "Ever One <no-reply@one.ever.co>";

/// How long a team's own server has to answer each step.
const TEAM_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    url: Option<String>,
    from: Option<String>,
}

fn settings(config: &serde_json::Value) -> PluginResult<Settings> {
    let mut s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if s.url.is_none() {
        s.url = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_SMTP_URL").ok();
    }
    if s.from.is_none() {
        s.from = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_MAIL_FROM").ok();
    }
    Ok(s)
}

/// The plugin.
#[derive(Default)]
pub struct SmtpPlugin;

impl SmtpPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for SmtpPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        let s = settings(config)?;
        if let Some(from) = &s.from {
            from.parse::<Mailbox>()
                .map_err(|e| PluginError::config(MANIFEST.id, format!("`from`: {e}")))?;
        }
        Ok(())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let transports = r.require::<MailTransports>(MANIFEST.id)?;
        // A team's own server: on an installation that answers on loopback (development, the
        // e2e suite), a server on loopback too.
        let loopback = on_loopback(r.get::<PublicUrl>().as_ref());
        transports.register_factory(Arc::new(TeamSmtp { loopback }));
        let s = settings(cx.config())?;
        let Some(url) = s.url.filter(|u| !u.is_empty()) else {
            tracing::info!("mail-smtp: no URL; dormant");
            return Ok(());
        };
        let transport = AsyncSmtpTransport::<Tokio1Executor>::from_url(&url)
            .map_err(|e| PluginError::config(MANIFEST.id, format!("`url`: {e}")))?
            .build();
        let from = s
            .from
            .unwrap_or_else(|| DEFAULT_FROM.into())
            .parse::<Mailbox>()
            .map_err(|e| PluginError::config(MANIFEST.id, format!("`from`: {e}")))?;
        transports.register(Arc::new(Smtp { transport, from }));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

struct Smtp {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
}

fn build(from: &Mailbox, message: &Message) -> Result<lettre::Message, OneError> {
    check_headers(&message.headers)?;
    let to: Mailbox = message
        .to
        .parse()
        .map_err(|e| OneError::invalid(format!("bad recipient `{}`: {e}", message.to)))?;
    let mut builder = lettre::Message::builder()
        .from(from.clone())
        .to(to)
        .subject(&message.subject);
    for (name, value) in &message.headers {
        let name = HeaderName::new_from_ascii(name.clone())
            .map_err(|e| OneError::invalid(format!("header `{name}`: {e}")))?;
        builder = builder.raw_header(HeaderValue::new(name, value.clone()));
    }
    builder
        .multipart(MultiPart::alternative_plain_html(
            message.text.clone(),
            message.html.clone(),
        ))
        .map_err(|e| OneError::invalid(format!("cannot build the message: {e}")))
}

#[async_trait]
impl MailTransport for Smtp {
    fn id(&self) -> &'static str {
        "smtp"
    }

    async fn send(&self, message: &Message) -> Result<(), OneError> {
        let email = build(&self.from, message)?;
        self.transport.send(email).await.map(|_| ()).map_err(|e| {
            if e.is_permanent() {
                OneError::invalid(format!("smtp refused the message: {e}"))
            } else {
                OneError::Upstream {
                    service: "smtp".into(),
                    message: e.to_string(),
                }
            }
        })
    }
}

/// How a team's server is reached: TLS from the first byte (`smtps`), `STARTTLS` required or
/// offered (`?tls=required|opportunistic`), or plain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Wrapper,
    Required,
    Opportunistic,
    Plain,
}

/// A team's server, as its URL says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    host: String,
    port: u16,
    mode: Mode,
    user: Option<(String, String)>,
    from: Mailbox,
}

/// Reads a team's configuration `{url, from}`: the URL in lettre's form, `from` the sender the
/// team's server accepts.
fn server_of(config: &serde_json::Value) -> Result<Server, String> {
    let raw = config
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or("`url` is the server's address, `smtps://user:password@host`")?;
    let from = config
        .get("from")
        .and_then(serde_json::Value::as_str)
        .ok_or("`from` is the sender the server accepts, `Ops <ops@example.com>`")?
        .parse::<Mailbox>()
        .map_err(|e| format!("`from`: {e}"))?;
    let url = url::Url::parse(raw).map_err(|_| "`url` is not a URL".to_owned())?;
    let tls = url
        .query_pairs()
        .find(|(k, _)| k == "tls")
        .map(|(_, v)| v.into_owned());
    let (mode, port) = match (url.scheme(), tls.as_deref()) {
        ("smtps", None) => (Mode::Wrapper, 465),
        ("smtp", Some("required")) => (Mode::Required, 587),
        ("smtp", Some("opportunistic")) => (Mode::Opportunistic, 587),
        ("smtp", None) => (Mode::Plain, 25),
        _ => {
            return Err(
                "`url` is `smtps://…`, or `smtp://…` with `?tls=required` or `?tls=opportunistic`"
                    .into(),
            );
        }
    };
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or("`url` names no server")?
        .to_owned();
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8()
            .map(std::borrow::Cow::into_owned)
            .map_err(|_| "`url`: the user or password is not UTF-8".to_owned())
    };
    let user = if url.username().is_empty() {
        None
    } else {
        Some((
            decode(url.username())?,
            decode(url.password().unwrap_or_default())?,
        ))
    };
    Ok(Server {
        host,
        port: url.port().unwrap_or(port),
        mode,
        user,
        from,
    })
}

/// The factory of a team's own SMTP server.
struct TeamSmtp {
    /// The installation answers on loopback: a server there may be reached too.
    loopback: bool,
}

#[async_trait]
impl TransportFactory for TeamSmtp {
    fn id(&self) -> &'static str {
        "smtp"
    }

    fn check(&self, config: &serde_json::Value) -> Result<(), String> {
        server_of(config).map(|_| ())
    }

    async fn build(&self, config: &OverrideConfig) -> Result<Arc<dyn MailTransport>, OneError> {
        let server = server_of(&config.config).map_err(OneError::invalid)?;
        let ranges: Vec<Cidr> = config
            .private_ranges
            .iter()
            .filter_map(|r| r.parse().ok())
            .collect();
        let addrs = resolve_allowing(&server.host, server.port, self.loopback, &ranges)
            .await
            .map_err(|e| match e {
                PublicError::Unreachable => OneError::Upstream {
                    service: "smtp".into(),
                    message: format!("{}: {e}", server.host),
                },
                e => OneError::invalid(format!("the team's mail server {}: {e}", server.host)),
            })?;
        let Some(addr) = addrs.first() else {
            return Err(OneError::invalid("the team's mail server has no address"));
        };
        // Credentials and mail cross the network only encrypted, unless the server is the
        // installation's own loopback or on the operator's LAN.
        let near = (self.loopback && addr.ip().is_loopback())
            || ranges.iter().any(|r| r.contains(addr.ip()));
        let tls = || {
            TlsParameters::new(server.host.clone())
                .map_err(|e| OneError::invalid(format!("TLS for {}: {e}", server.host)))
        };
        let tls = match server.mode {
            Mode::Wrapper => Tls::Wrapper(tls()?),
            Mode::Required => Tls::Required(tls()?),
            Mode::Opportunistic if near => Tls::Opportunistic(tls()?),
            Mode::Plain if near => Tls::None,
            Mode::Opportunistic | Mode::Plain => {
                return Err(OneError::invalid(
                    "a team's mail server is reached over TLS: `smtps://…` or `?tls=required`",
                ));
            }
        };
        let mut builder =
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(addr.ip().to_string())
                .port(addr.port())
                .tls(tls)
                .timeout(Some(TEAM_TIMEOUT));
        if let Some((user, password)) = server.user {
            builder = builder.credentials(Credentials::new(user, password));
        }
        Ok(Arc::new(Smtp {
            transport: builder.build(),
            from: server.from,
        }))
    }
}

/// Whether the installation answers on loopback, by its own rule of "this machine"
/// (`PublicUrl::is_loopback`): a user name in front of the host is not loopback, so
/// `http://localhost:80@evil.example.com` is not.
fn on_loopback(public_url: Option<&PublicUrl>) -> bool {
    public_url.is_some_and(PublicUrl::is_loopback)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use std::collections::BTreeMap;

    use ever_one_mail_api::{Message, OverrideConfig, TransportFactory};
    use serde_json::json;

    use super::{Mode, TeamSmtp, server_of};

    #[test]
    fn a_message_builds_with_both_parts() {
        let from = super::DEFAULT_FROM.parse().unwrap();
        let m = Message {
            to: "ana@example.com".into(),
            subject: "Hi".into(),
            html: "<p>hi</p>".into(),
            text: "hi".into(),
            tag: None,
            ..Message::default()
        };
        let built = super::build(&from, &m).unwrap();
        let raw = String::from_utf8(built.formatted()).unwrap();
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("To: ana@example.com"));
        assert!(!raw.contains("List-Unsubscribe"), "control: no extra field");
    }

    /// T-H65-3: the extra header fields go out as they are; one the transport writes is refused.
    #[test]
    fn extra_header_fields_are_sent() {
        let from = super::DEFAULT_FROM.parse().unwrap();
        let m = Message {
            to: "ana@example.com".into(),
            subject: "Hi".into(),
            headers: BTreeMap::from([
                (
                    "List-Unsubscribe".to_owned(),
                    "<https://status.example.com/u/t1>".to_owned(),
                ),
                (
                    "List-Unsubscribe-Post".to_owned(),
                    "List-Unsubscribe=One-Click".to_owned(),
                ),
            ]),
            ..Message::default()
        };
        let raw = String::from_utf8(super::build(&from, &m).unwrap().formatted()).unwrap();
        assert!(
            raw.contains("List-Unsubscribe: <https://status.example.com/u/t1>\r\n"),
            "{raw}"
        );
        assert!(
            raw.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"),
            "{raw}"
        );
        let bcc = Message {
            headers: BTreeMap::from([("Bcc".to_owned(), "all@example.com".to_owned())]),
            ..m
        };
        assert!(!super::build(&from, &bcc).unwrap_err().is_retryable());
    }

    #[test]
    fn a_bad_recipient_is_permanent() {
        let from = super::DEFAULT_FROM.parse().unwrap();
        let m = Message {
            to: "not an address".into(),
            subject: "Hi".into(),
            html: String::new(),
            text: String::new(),
            tag: None,
            ..Message::default()
        };
        assert!(!super::build(&from, &m).unwrap_err().is_retryable());
    }

    #[test]
    fn a_team_server_is_read_from_its_url() {
        let from = "Ops <ops@example.com>";
        let s =
            server_of(&json!({ "url": "smtps://ops%40x:p%2Fw@smtp.example.com", "from": from }))
                .unwrap();
        assert_eq!(
            (s.host.as_str(), s.port, s.mode),
            ("smtp.example.com", 465, Mode::Wrapper)
        );
        assert_eq!(s.user, Some(("ops@x".to_owned(), "p/w".to_owned())));
        let s =
            server_of(&json!({ "url": "smtp://smtp.example.com:2587?tls=required", "from": from }))
                .unwrap();
        assert_eq!((s.port, s.mode, s.user), (2587, Mode::Required, None));
        for bad in [
            json!({ "url": "https://smtp.example.com", "from": from }),
            json!({ "url": "smtp://smtp.example.com?tls=sometimes", "from": from }),
            json!({ "url": "smtps://smtp.example.com" }),
            json!({ "from": from }),
            json!({ "url": "smtps://smtp.example.com", "from": "not a mailbox" }),
        ] {
            assert!(server_of(&bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_team_server_is_reached_only_where_customer_destinations_may_be() {
        let team = |url: &str| OverrideConfig {
            config: json!({ "url": url, "from": "Ops <ops@example.com>" }),
            private_ranges: vec!["10.0.0.0/8".into()],
        };
        let at_home = TeamSmtp { loopback: true };
        let hosted = TeamSmtp { loopback: false };
        // Loopback only on an installation that answers there; plain only when near.
        assert!(at_home.build(&team("smtp://127.0.0.1:2525")).await.is_ok());
        assert!(hosted.build(&team("smtp://127.0.0.1:2525")).await.is_err());
        assert!(
            hosted.build(&team("smtp://10.1.2.3:25")).await.is_ok(),
            "the operator's LAN"
        );
        assert!(hosted.build(&team("smtp://192.168.1.2:25")).await.is_err());
        assert!(
            hosted
                .build(&team("smtp://169.254.169.254:25"))
                .await
                .is_err()
        );
        assert!(hosted.build(&team("smtps://93.184.215.14")).await.is_ok());
        assert!(
            hosted
                .build(&team("smtp://93.184.215.14:25"))
                .await
                .is_err(),
            "a public server over plain text"
        );
        assert!(
            hosted
                .check(&json!({ "url": "smtps://smtp.example.com" }))
                .is_err()
        );
    }

    /// The installation's own rule of "this machine" (`PublicUrl::is_loopback`)
    /// decides what this plugin's loopback branch unlocks. A user name in front of the host is not
    /// loopback (`http://localhost:80@evil.example.com` is `evil.example.com`); any `127/8`
    /// address and a `.localhost` name are.
    #[test]
    fn only_a_loopback_installation_is_on_loopback() {
        assert!(!super::on_loopback(None));
        for (public_url, loopback) in [
            ("http://localhost:80@evil.example.com", false),
            ("http://admin@localhost", false),
            ("http://localhost.evil.example.com", false),
            ("https://one.example.com", false),
            ("http://localhost:8970", true),
            ("http://127.0.0.2:8970", true),
            ("http://one.localhost:8970", true),
        ] {
            let url = ever_one_http_api::PublicUrl(public_url.into());
            assert_eq!(super::on_loopback(Some(&url)), loopback, "{public_url}");
        }
    }
}
