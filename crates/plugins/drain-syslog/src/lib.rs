//! The syslog log drain (spec 037 / H16 decision 11): each record is one RFC 5424
//! message, framed by octet counting (RFC 6587: `<length> <message>`), sent over TLS (RFC 5425)
//! on one connection per batch.
//!
//! A message is `<PRI>1 TIMESTAMP HOSTNAME APP-NAME PROCID MSGID [ever@32473 …] MSG`: the
//! facility is `user` (1), the severity follows the level, HOSTNAME is the node (else `-`),
//! APP-NAME the resource (else the project), PROCID the process, and the labels go in one
//! structured-data element.
//!
//! `config`: `{ "host": "logs.example.com", "port": 6514, "tls": true }`. The host must resolve to
//! a public address, unless the plugin's `allow_private` (or `ONE_DRAIN_ALLOW_PRIVATE=1`) allows a
//! private one; only then may `tls` be `false` (an operator's own relay, or a test), checked when
//! the drain is kept and again before each send. Never a link-local or cloud metadata address,
//! even then: an address literal is refused when the drain is kept, and every address a name
//! resolves to before anything connects. An IPv6 receiver is written in one pair of brackets
//! (`[2001:db8::1]`), a name or an IPv4 address without; anything else is refused when the drain
//! is kept, and before a send, with how to write it. A host is kept only if a send can go to it:
//! an address, or a name a certificate can carry (ASCII labels of up to 63 bytes), over TLS or
//! not.
//!
//! A failure to connect or write is transient.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain, LogDrains};
use ever_one_plugin_api::{Capability, PluginId};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("drain-syslog"),
    name: "Syslog log drain",
    version: "0.1.0",
    description: "Sends a workspace's log lines to a syslog receiver (RFC 5424 over TLS).",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["ONE_DRAIN_ALLOW_PRIVATE"],
    storage: &[],
};

/// How long connecting, or writing a batch, may take.
const TIMEOUT: Duration = Duration::from_secs(15);

/// Why plain text is refused without the operator's `allow_private`.
const PLAIN_TEXT: &str = "a syslog drain sends over TLS";

/// The private enterprise number of the structured-data element (an example number from the
/// IANA registry's documentation range; the element's name is what receivers key on).
const SD_ID: &str = "ever@32473";

/// `user` facility (1) × 8 + the level's severity.
fn priority(level: &str) -> u8 {
    8 + match level {
        "error" => 3,
        "warn" => 4,
        "debug" => 7,
        _ => 6,
    }
}

/// A header field: printable US-ASCII without spaces, at most `max`, else `-`.
fn field(value: Option<&str>, max: usize) -> String {
    let cleaned: String = value
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_graphic)
        .take(max)
        .collect();
    if cleaned.is_empty() {
        "-".to_owned()
    } else {
        cleaned
    }
}

/// A structured-data parameter value with `"`, `\` and `]` escaped.
fn sd_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if matches!(c, '"' | '\\' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// One RFC 5424 message for `r`.
#[must_use]
pub fn message(r: &DrainRecord) -> String {
    let label = |k: &str| r.labels.get(k).map(String::as_str);
    let timestamp = r
        .timestamp
        .format(&Rfc3339)
        .unwrap_or_else(|_| "-".to_owned());
    let mut sd = format!(
        "[{SD_ID} id=\"{}\" source=\"{}\"",
        sd_value(&r.id),
        sd_value(&r.source)
    );
    for (k, v) in &r.labels {
        let _ = write!(sd, " {k}=\"{}\"", sd_value(v));
    }
    sd.push(']');
    let body = r.message.as_deref().unwrap_or("").replace('\n', " ");
    format!(
        "<{}>1 {timestamp} {} {} {} {} {sd} {body}",
        priority(&r.level),
        field(label("node"), 255),
        field(label("resource").or_else(|| label("project")), 48),
        field(label("process"), 128),
        field(Some(r.source.as_str()), 32),
    )
}

/// The octet-counted frames of `records`.
fn frames(records: &[DrainRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records {
        let m = message(r);
        out.extend_from_slice(format!("{} ", m.len()).as_bytes());
        out.extend_from_slice(m.as_bytes());
    }
    out
}

/// The syslog drain.
pub struct SyslogDrain {
    allow_private: bool,
    tls: Arc<rustls::ClientConfig>,
}

impl std::fmt::Debug for SyslogDrain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyslogDrain")
            .field("allow_private", &self.allow_private)
            .finish_non_exhaustive()
    }
}

fn transient(e: impl std::fmt::Display) -> DrainError {
    DrainError::Transient(e.to_string())
}

impl SyslogDrain {
    /// A drain that verifies receivers against the web's public roots.
    ///
    /// # Errors
    /// When the TLS configuration cannot be built.
    pub fn new(allow_private: bool) -> Result<Self, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            allow_private,
            tls: Arc::new(tls),
        })
    }

    /// The receiver's address: every address the host resolves to is public unless private ones
    /// are allowed, and never link-local or a cloud metadata address, even then (as for the SSH
    /// dial).
    async fn address(&self, host: &str, port: u16) -> Result<SocketAddr, DrainError> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(transient)?
            .collect();
        let addr = addrs
            .first()
            .copied()
            .ok_or_else(|| DrainError::Transient(format!("{host} does not resolve")))?;
        if addrs
            .iter()
            .any(|a| ever_one_outbound::public::is_barred(a.ip(), self.allow_private))
        {
            return Err(DrainError::Permanent(format!(
                "{host} resolves to a private address"
            )));
        }
        Ok(addr)
    }

    async fn deliver(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        let host = config.get("host").and_then(Value::as_str).unwrap_or("");
        let port = config
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(6514);
        let tls = config.get("tls").and_then(Value::as_bool).unwrap_or(true);
        // `validate`'s plain-text rule, again before each send: a drain kept before the check,
        // or kept by another path.
        if !tls && !self.allow_private {
            return Err(DrainError::Permanent(PLAIN_TEXT.into()));
        }
        let (host, name) = target(host, tls)?;
        let addr = self.address(host, port).await?;
        let body = frames(records);
        let send = async {
            let tcp = TcpStream::connect(addr).await.map_err(transient)?;
            if let Some(name) = name {
                let stream = tokio_rustls::TlsConnector::from(self.tls.clone())
                    .connect(name, tcp)
                    .await
                    .map_err(transient)?;
                write_all(stream, &body).await
            } else {
                write_all(tcp, &body).await
            }
        };
        tokio::time::timeout(TIMEOUT, send).await.map_err(|_| {
            DrainError::Transient("the receiver did not take the batch in time".into())
        })?
    }
}

/// The receiver's host as a lookup and a TLS name take it: an IPv6 literal
/// without the one pair of brackets `validate` asks for (a TLS name refuses them, and most
/// systems' resolvers too), anything else as written. `None` for brackets around anything but an
/// IPv6 literal, or more than one pair.
fn unbracketed(host: &str) -> Option<&str> {
    if host.starts_with('[') || host.ends_with(']') {
        host.strip_prefix('[')?
            .strip_suffix(']')
            .filter(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
    } else {
        Some(host)
    }
}

/// The refusal of a host in brackets that `unbracketed` refuses, at `validate` and before a send,
/// with how to write it: a drain an older version kept with `[203.0.113.9]` or
/// `[logs.example.com]` pauses on it.
fn bracket_refusal(host: &str) -> String {
    format!(
        "host {host}: only an IPv6 address is written in brackets, one pair; write an IPv6 \
         address in brackets, and a name or an IPv4 address without"
    )
}

/// Where a send goes: the host the lookup takes and, over TLS, the name
/// the receiver's certificate must carry, both from the same unbracketed host. `validate` asks
/// it too, so a kept host is one a send can go to. The host is checked as
/// such a name whatever the TLS setting, so a drain over plain text keeps
/// no host one over TLS would refuse: a tab, a non-ASCII name, an empty label, a label over 63
/// bytes, a hyphen at a label's end, a last label of digits only (`10.0.1`, `relay.10`), or IPv4
/// in short, octal or hex form. The refusal names both shapes a host may take.
fn target(
    host: &str,
    tls: bool,
) -> Result<(&str, Option<rustls::pki_types::ServerName<'static>>), DrainError> {
    let lookup = unbracketed(host).ok_or_else(|| DrainError::Permanent(bracket_refusal(host)))?;
    let name = rustls::pki_types::ServerName::try_from(lookup.to_owned()).map_err(|_| {
        DrainError::Permanent(format!(
            "host {host} is not a name a send can go to: write an IPv4 address in four plain \
             decimal parts, or a name in ASCII: labels of letters, digits and hyphens (not at \
             either end) of up to 63 bytes, the last not all digits"
        ))
    })?;
    Ok((lookup, tls.then_some(name)))
}

async fn write_all(mut stream: impl AsyncWrite + Unpin, body: &[u8]) -> Result<(), DrainError> {
    stream.write_all(body).await.map_err(transient)?;
    stream.flush().await.map_err(transient)?;
    stream.shutdown().await.map_err(transient)
}

#[async_trait]
impl LogDrain for SyslogDrain {
    fn kind(&self) -> &'static str {
        "syslog"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["host"],
            "properties": {
                "host": { "type": "string", "minLength": 1 },
                "port": { "type": "integer", "minimum": 1, "maximum": 65535, "default": 6514 },
                "tls": { "type": "boolean", "default": true }
            },
            "additionalProperties": false
        })
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        let Some(object) = config.as_object() else {
            return Err("the config is an object".into());
        };
        if let Some(key) = object
            .keys()
            .find(|k| !matches!(k.as_str(), "host" | "port" | "tls"))
        {
            return Err(format!("unknown field {key:?}"));
        }
        let host = object.get("host").and_then(Value::as_str).unwrap_or("");
        let Some(literal) = unbracketed(host) else {
            return Err(bracket_refusal(host));
        };
        if literal.is_empty() || (literal.contains(['/', ' ', ':']) && !host.starts_with('[')) {
            return Err("host is a name or an address".into());
        }
        // Kept only if a send can go to it, over TLS or not.
        let tls = object.get("tls").and_then(Value::as_bool).unwrap_or(true);
        target(host, tls).map_err(|refused| match refused {
            DrainError::Permanent(why) | DrainError::Transient(why) => why,
        })?;
        // An address literal is checked when the drain is kept; a name, when it resolves.
        if let Ok(ip) = literal.parse::<std::net::IpAddr>()
            && ever_one_outbound::public::is_barred(ip, self.allow_private)
        {
            return Err(format!("host {host} is a private address"));
        }
        if let Some(port) = object.get("port")
            && !port.as_u64().is_some_and(|p| (1..=65_535).contains(&p))
        {
            return Err("port is 1 to 65535".into());
        }
        match object.get("tls") {
            None | Some(Value::Bool(true)) => Ok(()),
            Some(Value::Bool(false)) if self.allow_private => Ok(()),
            Some(Value::Bool(false)) => Err(PLAIN_TEXT.into()),
            Some(_) => Err("tls is true or false".into()),
        }
    }

    async fn send(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        if records.is_empty() {
            return Ok(());
        }
        self.deliver(config, records).await
    }

    async fn test(&self, config: &Value) -> Result<(), DrainError> {
        let record = DrainRecord {
            id: format!("test_{}", OffsetDateTime::now_utc().unix_timestamp_nanos()),
            timestamp: OffsetDateTime::now_utc(),
            level: "info".into(),
            source: "system".into(),
            message: Some("A test line from your log drain.".into()),
            labels: std::collections::BTreeMap::new(),
            attributes: None,
        };
        self.deliver(config, &[record]).await
    }
}

/// The plugin: registers the `syslog` drain kind.
#[derive(Debug, Default)]
pub struct SyslogDrainPlugin;

impl SyslogDrainPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for SyslogDrainPlugin {
    fn manifest(&self) -> &'static ever_one_plugin_api::PluginManifest {
        &MANIFEST
    }

    fn register(
        &self,
        _registrar: &mut ever_one_plugin_api::Registrar<'_>,
    ) -> ever_one_plugin_api::PluginResult<Vec<ever_one_plugin_api::Registration>> {
        Ok(Vec::new())
    }

    async fn init(
        &self,
        cx: &ever_one_plugin_api::PluginContext,
    ) -> ever_one_plugin_api::PluginResult<()> {
        let allow_private = cx
            .config()
            .get("allow_private")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DRAIN_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1");
        if let Some(drains) = cx.resources().get::<LogDrains>() {
            let drain = SyslogDrain::new(allow_private)
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
            drains.register(Arc::new(drain));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain};
    use serde_json::json;
    use time::OffsetDateTime;
    use tokio::io::AsyncReadExt as _;

    use super::{SyslogDrain, message};

    fn record(id: &str, level: &str, text: &str) -> DrainRecord {
        DrainRecord {
            id: id.into(),
            timestamp: OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap(),
            level: level.into(),
            source: "runtime".into(),
            message: Some(text.into()),
            labels: BTreeMap::from([
                ("node".to_owned(), "srv_1".to_owned()),
                ("resource".to_owned(), "res_web".to_owned()),
                ("process".to_owned(), "web".to_owned()),
                ("project".to_owned(), "prj_\"x\"]".to_owned()),
            ]),
            attributes: None,
        }
    }

    #[test]
    fn a_record_is_an_rfc5424_message() {
        assert_eq!(
            message(&record("1", "error", "boom\n  at x")),
            "<11>1 2023-11-14T22:13:20Z srv_1 res_web web runtime \
             [ever@32473 id=\"1\" source=\"runtime\" node=\"srv_1\" process=\"web\" \
             project=\"prj_\\\"x\\\"\\]\" resource=\"res_web\"] boom   at x"
        );
        let mut bare = record("2", "info", "hi");
        bare.labels.clear();
        assert!(message(&bare).starts_with("<14>1 2023-11-14T22:13:20Z - - - runtime "));
    }

    #[tokio::test]
    async fn a_batch_arrives_octet_counted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut all = String::new();
            socket.read_to_string(&mut all).await.unwrap();
            all
        });
        let drain = SyslogDrain::new(true).unwrap();
        let config = json!({ "host": "127.0.0.1", "port": port, "tls": false });
        assert!(drain.validate(&config).is_ok());
        drain
            .send(
                &config,
                &[record("1", "info", "one"), record("2", "warn", "two")],
            )
            .await
            .unwrap();
        let all = received.await.unwrap();
        let first = message(&record("1", "info", "one"));
        let second = message(&record("2", "warn", "two"));
        assert_eq!(
            all,
            format!("{} {first}{} {second}", first.len(), second.len())
        );
    }

    /// As for the SSH dial: with private receivers allowed, a link-local or cloud metadata address
    /// is still refused, however it is written, when the drain is kept (an address literal) and
    /// before anything connects (a send or a test). Controls: allowed, a private relay is kept; not
    /// allowed, it is refused.
    #[tokio::test]
    async fn a_receiver_is_never_a_metadata_address() {
        let open = SyslogDrain::new(true).unwrap();
        let closed = SyslogDrain::new(false).unwrap();
        for host in ["169.254.169.254", "[fd00:ec2::254]", "100.100.100.200"] {
            for drain in [&open, &closed] {
                let refused = drain
                    .validate(&json!({ "host": host, "tls": true }))
                    .unwrap_err();
                assert!(refused.contains("private address"), "{host}: {refused}");
            }
        }
        for host in [
            "169.254.169.254",
            "fd00:ec2::254",
            "100.100.100.200",
            "::ffff:169.254.169.254",
            "fe80::1",
        ] {
            let config = json!({ "host": host, "port": 6514, "tls": false });
            for sent in [
                open.send(&config, &[record("1", "info", "x")]).await,
                open.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("private address")),
                    "{host}: {sent:?}"
                );
            }
        }
        let relay = json!({ "host": "10.0.0.5", "tls": false });
        assert!(open.validate(&relay).is_ok());
        assert!(
            closed
                .validate(&json!({ "host": "10.0.0.5" }))
                .unwrap_err()
                .contains("private address")
        );
    }

    /// Plain text needs `allow_private` on every send, not only when the
    /// drain is kept. A drain kept by another path is refused for good before anything resolves.
    /// Control: with `allow_private` the same drain goes to the network, and fails there for now
    /// (nothing answers a name under `.invalid`).
    #[tokio::test]
    async fn plain_text_needs_the_operator_on_every_send() {
        let config = json!({ "host": "receiver.invalid", "port": 6514, "tls": false });
        let closed = SyslogDrain::new(false).unwrap();
        for sent in [
            closed.send(&config, &[record("1", "info", "x")]).await,
            closed.test(&config).await,
        ] {
            assert!(
                matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("over TLS")),
                "{sent:?}"
            );
        }
        let open = SyslogDrain::new(true).unwrap();
        let sent = open.send(&config, &[record("1", "info", "x")]).await;
        assert!(matches!(&sent, Err(DrainError::Transient(_))), "{sent:?}");
    }

    /// An IPv6 receiver, kept in brackets as `validate` asks, goes to the
    /// lookup and the TLS name without them (`target`, the next test). As written, a TLS name
    /// refuses it on every system, and most resolvers do too: the failed lookup was retried
    /// forever. Its address is then checked as any other: here a private one is refused for good.
    #[tokio::test]
    async fn an_ipv6_receiver_in_brackets_is_checked_as_any_address() {
        let closed = SyslogDrain::new(false).unwrap();
        let config = json!({ "host": "[fd00::5]", "port": 6514, "tls": true });
        let sent = closed.send(&config, &[record("1", "info", "x")]).await;
        assert!(
            matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("private address")),
            "{sent:?}"
        );
    }

    /// A send's lookup host and its TLS name come from one function,
    /// `target`, so they are the same host: an IPv6 literal without its brackets, anything else as
    /// written (a send also takes a bare IPv6 literal, which `validate` refuses). Without TLS there
    /// is no name. Brackets around anything but one IPv6 literal are refused for good.
    #[test]
    fn a_send_looks_up_and_verifies_the_same_unbracketed_host() {
        use rustls::pki_types::ServerName;
        for (kept, host) in [
            ("[fd00::5]", "fd00::5"),
            ("logs.example.com", "logs.example.com"),
            ("203.0.113.9", "203.0.113.9"),
            ("fd00::5", "fd00::5"),
        ] {
            let name = ServerName::try_from(host).unwrap();
            assert_eq!(
                super::target(kept, true).unwrap(),
                (host, Some(name)),
                "{kept}"
            );
            assert_eq!(super::target(kept, false).unwrap(), (host, None), "{kept}");
        }
        for kept in [
            "[[fd00::5]]",
            "[203.0.113.9]",
            "[logs.example.com]",
            "[fd00::5",
            "fd00::5]",
        ] {
            for tls in [true, false] {
                let refused = super::target(kept, tls);
                assert!(
                    matches!(&refused, Err(DrainError::Permanent(_))),
                    "{kept}: {refused:?}"
                );
            }
        }
    }

    /// `validate` takes one pair of brackets, around an IPv6 literal
    /// only. `[[fd00::5]]` kept would be looked up as `[fd00::5]` and retried forever, so a drain
    /// an older version kept so is refused for good on its next send. Control: `[fd00::5]` is
    /// kept.
    #[tokio::test]
    async fn a_receiver_takes_one_pair_of_brackets_around_an_ipv6_address() {
        let open = SyslogDrain::new(true).unwrap();
        assert!(open.validate(&json!({ "host": "[fd00::5]" })).is_ok());
        for host in [
            "[[fd00::5]]",
            "[203.0.113.9]",
            "[logs.example.com]",
            "[fd00::5",
            "fd00::5]",
            "fd00::5",
        ] {
            assert!(
                open.validate(&json!({ "host": host })).is_err(),
                "{host} was kept"
            );
        }
        // The refusal says how to write the host, when the drain is kept and
        // before a send of a drain kept before.
        let how = "write an IPv6 address in brackets, and a name or an IPv4 address without";
        let kept = open
            .validate(&json!({ "host": "[203.0.113.9]" }))
            .unwrap_err();
        assert!(kept.contains(how), "{kept}");
        for host in ["[[fd00::5]]", "[203.0.113.9]", "[logs.example.com]"] {
            let config = json!({ "host": host, "port": 6514, "tls": true });
            for sent in [
                open.send(&config, &[record("1", "info", "x")]).await,
                open.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains(how)),
                    "{host}: {sent:?}"
                );
            }
        }
    }

    /// `validate` keeps a host only if a send can go to it. A send refuses a
    /// host no certificate name can carry, so `validate` refuses it too: a tab, a non-ASCII name,
    /// an empty label, a label over 63 bytes. Over plain text as over TLS:
    /// `tls: false` kept such a host, and its sends were looked up as written. Control: a name, an
    /// IPv4 address and an IPv6 address in brackets are kept, with TLS and without.
    #[tokio::test]
    async fn a_receiver_is_kept_only_if_a_send_can_go_to_it() {
        let open = SyslogDrain::new(true).unwrap();
        for tls in [true, false] {
            for host in ["logs.example.com", "203.0.113.9", "[2001:db8::1]"] {
                let config = json!({ "host": host, "tls": tls });
                assert!(open.validate(&config).is_ok(), "{host}, tls {tls}");
                assert!(super::target(host, tls).is_ok(), "{host}, tls {tls}");
            }
        }
        let how = "is not a name a send can go to: write an IPv4 address in four plain decimal";
        let long = format!("{}.example.com", "a".repeat(64));
        for host in [
            "logs\texample.com",
            "b\u{fc}cher.example",
            "a..b",
            long.as_str(),
            // Delivered over plain text by an older version: the one such form a test names.
            "10.0.1",
        ] {
            for tls in [true, false] {
                let config = json!({ "host": host, "port": 6514, "tls": tls });
                let refused = open.validate(&config).unwrap_err();
                assert!(refused.contains(how), "{host}, tls {tls}: {refused}");
                assert!(
                    matches!(super::target(host, tls), Err(DrainError::Permanent(_))),
                    "{host}, tls {tls}"
                );
                // A drain kept so before is refused for good, before anything is looked up.
                for sent in [
                    open.send(&config, &[record("1", "info", "x")]).await,
                    open.test(&config).await,
                ] {
                    assert!(
                        matches!(&sent, Err(DrainError::Permanent(why)) if why.contains(how)),
                        "{host}, tls {tls}: {sent:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn private_receivers_and_plain_text_need_the_operator() {
        let drain = SyslogDrain::new(false).unwrap();
        assert!(
            drain
                .validate(&json!({ "host": "logs.example.com" }))
                .is_ok()
        );
        for bad in [
            json!({ "host": "logs.example.com", "tls": false }),
            json!({ "host": "logs.example.com", "port": 0 }),
            json!({ "host": "" }),
            json!({ "host": "logs.example.com", "facility": 3 }),
        ] {
            assert!(drain.validate(&bad).is_err(), "{bad}");
        }
        let refused = drain
            .send(
                &json!({ "host": "127.0.0.1", "port": 6514 }),
                &[record("1", "info", "x")],
            )
            .await
            .unwrap_err();
        assert!(matches!(refused, DrainError::Permanent(_)), "{refused}");
    }
}
