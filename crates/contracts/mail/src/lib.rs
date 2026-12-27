//! `ever-one-mail-api` — the mail contract.
//!
//! Mail is **durable**: a plugin that wants to send mail enqueues a `mail.send` job with a
//! [`Message`] in the same transaction as the change that caused it (an invitation exists if and
//! only if its email is queued). The `mail` plugin handles that job and delivers through the
//! configured [`MailTransport`] — SMTP, Resend, or the development log transport — chosen from the
//! [`MailTransports`] registry that transport plugins register into.
//!
//! A message may name a team's own server or account instead ([`Message::via`], spec 038 / H17
//! §3.2 item 7). Its configuration stays with the plugin that owns it, which resolves the
//! reference at send time ([`OverrideConfigs`]), and the transport plugin builds a transport for
//! it ([`TransportFactory`]). A message may carry extra header fields ([`Message::headers`]:
//! one-click unsubscribe, H65), which every transport sends.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, Sealing};
use serde::{Deserialize, Serialize};

/// The job kind every mail goes through.
pub const SEND_JOB: &str = "mail.send";

/// One email. Build it with `..Message::default()` after the fields you set, so that new optional
/// fields need no change where messages are made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Recipient address.
    pub to: String,
    /// Subject line.
    pub subject: String,
    /// HTML body.
    pub html: String,
    /// Plain-text body.
    pub text: String,
    /// A tag for logs and provider analytics (`sign-in`, `invitation`, …).
    #[serde(default)]
    pub tag: Option<String>,
    /// A team's own server or account to send it through, instead of the installation's
    /// transport. `None` for the installation's own mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<TransportOverride>,
    /// Extra header fields (`List-Unsubscribe`), as [`check_headers`] allows them. Empty for most
    /// mail.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// A team's own transport for one message: the transport's id (`smtp`, `resend`) and a
/// reference to its configuration, which the plugin that stores it resolves when the message is
/// sent (`notify:<channel id>`). The configuration's credentials never travel with the message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportOverride {
    /// The transport's id.
    pub transport: String,
    /// What [`OverrideConfigs::resolve`] takes, its owner's prefix first.
    pub config_ref: String,
}

/// At most this many extra header fields on a message.
pub const HEADERS_MAX: usize = 20;

/// Header fields a message may not set: the transport writes them from the message itself.
const RESERVED_HEADERS: &[&str] = &[
    "bcc",
    "cc",
    "content-transfer-encoding",
    "content-type",
    "date",
    "from",
    "message-id",
    "mime-version",
    "received",
    "reply-to",
    "return-path",
    "sender",
    "subject",
    "to",
];

/// Checks a message's extra header fields: at most [`HEADERS_MAX`], each name 1 to 76 letters,
/// digits and hyphens and none of the fields the transport writes itself, each value at most
/// 998 bytes with no line break (no header injection).
///
/// # Errors
/// [`OneError::Invalid`] naming the first field refused: the message cannot be sent as it is.
pub fn check_headers(headers: &BTreeMap<String, String>) -> Result<(), OneError> {
    if headers.len() > HEADERS_MAX {
        return Err(OneError::invalid(format!(
            "at most {HEADERS_MAX} extra header fields"
        )));
    }
    for (name, value) in headers {
        let shaped = (1..=76).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !shaped || RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            return Err(OneError::invalid(format!(
                "`{name}` is not a header field a message may set"
            )));
        }
        if value.len() > 998 || value.contains(['\r', '\n', '\0']) {
            return Err(OneError::invalid(format!(
                "the `{name}` field's value is too long or breaks a line"
            )));
        }
    }
    Ok(())
}

/// What a queued message is sealed to: it opens only as a `mail.send` payload (`ever-one reseal`
/// re-seals waiting mail under it).
pub const SEAL_AAD: &str = "mail.send";

impl Message {
    /// The job that sends this message, in plain text.
    #[must_use]
    #[deprecated(
        note = "use `sealed_job`: a queued message carries sign-in and invitation links, which must not rest in plain text"
    )]
    pub fn job(&self) -> JobSpec {
        JobSpec::now(
            SEND_JOB,
            serde_json::to_value(self).unwrap_or(serde_json::Value::Null),
        )
    }

    /// The job that sends this message, sealed at rest. A message carries sign-in and invitation
    /// links that are as good as a session until used, so the queue holds only ciphertext while
    /// the message waits (and keeps only the tag once it is sent: [`Message::sent_payload`]).
    /// Only the tag stays readable, for operators.
    ///
    /// # Errors
    /// [`OneError::Internal`] if the message cannot be sealed.
    pub fn sealed_job(&self, sealer: &dyn Sealing) -> Result<JobSpec, OneError> {
        let plain = serde_json::to_string(self).map_err(OneError::internal)?;
        let ciphertext = sealer.seal_text(&plain, SEAL_AAD)?;
        Ok(JobSpec::now(
            SEND_JOB,
            serde_json::json!({ "sealed": ciphertext, "tag": self.tag }),
        ))
    }

    /// The message a `mail.send` payload carries: sealed by [`Message::sealed_job`], or plain
    /// (queued before sealing, or by an older build).
    ///
    /// # Errors
    /// - [`OneError::NotConfigured`] for a message sealed with a key id this process does not
    ///   hold. Another process may hold it (a rollout or a key rotation under way), so the job is
    ///   worth retrying.
    /// - [`OneError::Invalid`] for a payload that is not a message: plain or sealed, damaged, or
    ///   tampered with. No process can send it.
    pub fn from_job(payload: &serde_json::Value, sealer: &dyn Sealing) -> Result<Self, OneError> {
        if let Some(sealed) = payload.get("sealed").and_then(serde_json::Value::as_str) {
            let plain = sealer.open_text(sealed, SEAL_AAD).map_err(|e| match e {
                OneError::NotConfigured(why) => OneError::NotConfigured(format!(
                    "{why} (ONE_SEAL_KEYS must be the same for every process)"
                )),
                _ => OneError::invalid("the sealed message does not open: damaged or tampered"),
            })?;
            return serde_json::from_str(&plain)
                .map_err(|e| OneError::invalid(format!("not a mail message: {e}")));
        }
        serde_json::from_value(payload.clone())
            .map_err(|e| OneError::invalid(format!("not a mail message: {e}")))
    }

    /// What the queue keeps of a `mail.send` payload once the message is sent: its tag, for
    /// operators. The message itself, sealed or plain, goes.
    #[must_use]
    pub fn sent_payload(payload: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "tag": payload.get("tag").cloned().unwrap_or_default() })
    }
}

/// Delivers mail.
#[async_trait]
pub trait MailTransport: Send + Sync {
    /// Stable id (`smtp`, `resend`, `log`).
    fn id(&self) -> &str;

    /// Sends one message, with its extra header fields.
    ///
    /// # Errors
    /// [`OneError::Upstream`] (retryable) or [`OneError::Invalid`] (permanent).
    async fn send(&self, message: &Message) -> Result<(), OneError>;
}

/// A team's own transport configuration, as its owner resolves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideConfig {
    /// The transport's settings, credentials included (`{url, from}` for `smtp`, `{api_key,
    /// from}` for `resend`).
    pub config: serde_json::Value,
    /// Address ranges besides public addresses the server may be on (the operator's allow-list,
    /// `10.0.0.0/8`): a LAN mail server of a self-hosted installation.
    pub private_ranges: Vec<String>,
}

/// Resolves the configuration references of one owner (the `notifications` plugin's
/// `notify:<channel id>`).
#[async_trait]
pub trait OverrideConfigs: Send + Sync {
    /// The prefix of the references it owns (`notify:`).
    fn prefix(&self) -> &str;

    /// The configuration `config_ref` names.
    ///
    /// # Errors
    /// [`OneError::Invalid`] when it names nothing that can send (removed, disabled, or not a
    /// team's own transport); [`OneError::Upstream`] when it cannot be read now.
    async fn resolve(&self, config_ref: &str) -> Result<OverrideConfig, OneError>;
}

/// Builds a transport from a team's own configuration. A transport plugin registers its factory
/// whether or not the installation itself sends through it.
#[async_trait]
pub trait TransportFactory: Send + Sync {
    /// The transport's id (`smtp`).
    fn id(&self) -> &str;

    /// Checks a configuration's shape without reaching the server (the channel actions' check).
    ///
    /// # Errors
    /// What is wrong, in words a person can act on.
    fn check(&self, config: &serde_json::Value) -> Result<(), String>;

    /// A transport for `config`, its server's address checked as every customer-supplied
    /// destination is.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for a configuration or address that cannot be used;
    /// [`OneError::Upstream`] when the server's name does not resolve now.
    async fn build(&self, config: &OverrideConfig) -> Result<Arc<dyn MailTransport>, OneError>;
}

/// The registry of configured transports, of the factories that build a team's own, and of the
/// owners that resolve their configurations.
#[derive(Clone, Default)]
pub struct MailTransports {
    inner: Arc<RwLock<Vec<Arc<dyn MailTransport>>>>,
    factories: Arc<RwLock<Vec<Arc<dyn TransportFactory>>>>,
    configs: Arc<RwLock<Vec<Arc<dyn OverrideConfigs>>>>,
}

impl std::fmt::Debug for MailTransports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailTransports").finish_non_exhaustive()
    }
}

impl MailTransports {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a transport (replacing one with the same id).
    pub fn register(&self, transport: Arc<dyn MailTransport>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|t| t.id() != transport.id());
        list.push(transport);
    }

    /// The transport with exactly this id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn MailTransport>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|t| t.id() == id)
            .cloned()
    }

    /// The transport to use: `preferred` when registered, else the first real one, else `log`.
    #[must_use]
    pub fn pick(&self, preferred: Option<&str>) -> Option<Arc<dyn MailTransport>> {
        let list = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = preferred
            && let Some(t) = list.iter().find(|t| t.id() == id)
        {
            return Some(Arc::clone(t));
        }
        list.iter()
            .find(|t| t.id() != "log")
            .or_else(|| list.iter().find(|t| t.id() == "log"))
            .cloned()
    }

    /// Adds a factory (replacing one with the same id).
    pub fn register_factory(&self, factory: Arc<dyn TransportFactory>) {
        let mut list = self
            .factories
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        list.retain(|f| f.id() != factory.id());
        list.push(factory);
    }

    /// The factory of `id`.
    #[must_use]
    pub fn factory(&self, id: &str) -> Option<Arc<dyn TransportFactory>> {
        self.factories
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|f| f.id() == id)
            .cloned()
    }

    /// Adds an owner of configuration references (replacing one with the same prefix).
    pub fn register_configs(&self, configs: Arc<dyn OverrideConfigs>) {
        let mut list = self.configs.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|c| c.prefix() != configs.prefix());
        list.push(configs);
    }

    /// The transport a message's `via` names: its configuration resolved by its owner, built by
    /// its transport's factory.
    ///
    /// # Errors
    /// [`OneError::Invalid`] when no factory or owner answers for it (this installation cannot
    /// send it), else as the owner and the factory answer.
    pub async fn via(&self, via: &TransportOverride) -> Result<Arc<dyn MailTransport>, OneError> {
        let factory = self.factory(&via.transport).ok_or_else(|| {
            OneError::invalid(format!(
                "this installation has no `{}` transport for a team's own server",
                via.transport
            ))
        })?;
        let owner = self
            .configs
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|c| via.config_ref.starts_with(c.prefix()))
            .cloned()
            .ok_or_else(|| {
                OneError::invalid(format!(
                    "nothing on this installation resolves `{}`",
                    via.config_ref
                ))
            })?;
        let config = owner.resolve(&via.config_ref).await?;
        factory.build(&config).await
    }
}

/// The service id transport plugins declare.
pub const SERVICE: &str = "mail-transport";

/// Builds a sample of one message for the development preview (inventory §1: the dev preview
/// route that replaces `apps/email`).
pub type PreviewFn = Arc<dyn Fn() -> Message + Send + Sync>;

/// Every plugin's mail, rendered with sample data at `/v1/mail/previews` on development
/// installations only.
#[derive(Clone, Default)]
pub struct MailPreviews {
    inner: Arc<RwLock<Vec<(String, PreviewFn)>>>,
}

impl std::fmt::Debug for MailPreviews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailPreviews").finish_non_exhaustive()
    }
}

impl MailPreviews {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a preview (`auth.sign-in`), replacing one with the same name.
    pub fn register(&self, name: &str, build: PreviewFn) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|(n, _)| n != name);
        list.push((name.to_owned(), build));
    }

    /// Every preview name, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(n, _)| n.clone())
            .collect();
        names.sort();
        names
    }

    /// The sample message for `name`.
    #[must_use]
    pub fn render(&self, name: &str) -> Option<Message> {
        let build = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, b)| Arc::clone(b))?;
        Some(build())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions in tests are the point"
)]
mod tests {
    use ever_one_core::{OneError, Sealing};

    use super::{Message, SEAL_AAD, SEND_JOB};

    /// A stand-in for the key ring (a contract may not depend on `ever-one-crypto`, which tests
    /// the real seal): the text reversed, behind the key id and the AAD. Like the real one, a key
    /// id it lacks is `NotConfigured` and anything else that does not open is `Invalid`.
    struct Ring(&'static str);

    impl Sealing for Ring {
        fn seal_text(&self, plaintext: &str, aad: &str) -> Result<String, OneError> {
            Ok(format!(
                "{}|{aad}|{}",
                self.0,
                plaintext.chars().rev().collect::<String>()
            ))
        }

        fn open_text(&self, sealed: &str, aad: &str) -> Result<String, OneError> {
            let (kid, rest) = sealed.split_once('|').unwrap_or_default();
            if kid != self.0 {
                return Err(OneError::NotConfigured(format!("key `{kid}`")));
            }
            rest.strip_prefix(&format!("{aad}|"))
                .map(|body| body.chars().rev().collect())
                .ok_or_else(|| OneError::invalid("does not open"))
        }
    }

    fn message() -> Message {
        Message {
            to: "ana@example.com".into(),
            subject: "Sign in".into(),
            html: "<a href=\"https://x/auth/verify?token=secret-link-token\">Sign in</a>".into(),
            text: "https://x/auth/verify?token=secret-link-token".into(),
            tag: Some("sign-in".into()),
            ..Message::default()
        }
    }

    #[test]
    fn extra_headers_are_checked_and_a_message_without_them_is_as_before() {
        use std::collections::BTreeMap;

        use super::check_headers;
        let ok: BTreeMap<String, String> = [
            (
                "List-Unsubscribe",
                "<https://x/u/1>, <mailto:u@x?subject=1>",
            ),
            ("List-Unsubscribe-Post", "List-Unsubscribe=One-Click"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert!(check_headers(&ok).is_ok());
        for (name, value) in [
            ("Bcc", "all@x"),
            ("subject", "again"),
            ("X Bad", "v"),
            ("X-Injected", "v\r\nBcc: all@x"),
            ("", "v"),
        ] {
            let one = BTreeMap::from([(name.to_owned(), value.to_owned())]);
            assert!(
                matches!(check_headers(&one), Err(OneError::Invalid(_))),
                "{name}: {value:?}"
            );
        }
        let many: BTreeMap<String, String> = (0..=super::HEADERS_MAX)
            .map(|i| (format!("X-N{i}"), "v".to_owned()))
            .collect();
        assert!(check_headers(&many).is_err());

        // A message without the new fields is written and read as before (queued mail of an older
        // build still sends).
        let plain = serde_json::to_value(message()).unwrap();
        assert!(
            plain.get("via").is_none() && plain.get("headers").is_none(),
            "{plain}"
        );
        let old = serde_json::json!({ "to": "a@x", "subject": "s", "html": "h", "text": "t" });
        let read: Message = serde_json::from_value(old).unwrap();
        assert!(read.via.is_none() && read.headers.is_empty());
    }

    struct Owner;

    #[async_trait::async_trait]
    impl super::OverrideConfigs for Owner {
        fn prefix(&self) -> &'static str {
            "notify:"
        }

        async fn resolve(&self, config_ref: &str) -> Result<super::OverrideConfig, OneError> {
            match config_ref {
                "notify:nch_1" => Ok(super::OverrideConfig {
                    config: serde_json::json!({ "url": "smtps://u:p@smtp.example.com" }),
                    private_ranges: Vec::new(),
                }),
                _ => Err(OneError::invalid("the channel is gone")),
            }
        }
    }

    struct Named(String);

    #[async_trait::async_trait]
    impl super::MailTransport for Named {
        fn id(&self) -> &str {
            &self.0
        }

        async fn send(&self, _message: &Message) -> Result<(), OneError> {
            Ok(())
        }
    }

    struct Factory;

    #[async_trait::async_trait]
    impl super::TransportFactory for Factory {
        fn id(&self) -> &'static str {
            "smtp"
        }

        fn check(&self, _config: &serde_json::Value) -> Result<(), String> {
            Ok(())
        }

        async fn build(
            &self,
            config: &super::OverrideConfig,
        ) -> Result<std::sync::Arc<dyn super::MailTransport>, OneError> {
            let url = config.config["url"].as_str().unwrap_or_default();
            Ok(std::sync::Arc::new(Named(format!("smtp {url}"))))
        }
    }

    #[tokio::test]
    async fn a_team_transport_is_resolved_by_its_owner_and_built_by_its_factory() {
        use std::sync::Arc;

        use super::{MailTransports, TransportOverride};
        let registry = MailTransports::new();
        let via = |transport: &str, config_ref: &str| TransportOverride {
            transport: transport.into(),
            config_ref: config_ref.into(),
        };
        // Neither a factory nor an owner yet: this installation cannot send it.
        assert!(matches!(
            registry.via(&via("smtp", "notify:nch_1")).await,
            Err(OneError::Invalid(_))
        ));
        registry.register_factory(Arc::new(Factory));
        assert!(matches!(
            registry.via(&via("smtp", "notify:nch_1")).await,
            Err(OneError::Invalid(_))
        ));
        registry.register_configs(Arc::new(Owner));
        let built = registry.via(&via("smtp", "notify:nch_1")).await.unwrap();
        assert_eq!(built.id(), "smtp smtps://u:p@smtp.example.com");
        // Another transport, or a reference its owner does not know.
        assert!(registry.via(&via("resend", "notify:nch_1")).await.is_err());
        assert!(registry.via(&via("smtp", "notify:nch_2")).await.is_err());
        assert!(registry.via(&via("smtp", "other:nch_1")).await.is_err());
        assert!(
            registry.pick(None).is_none(),
            "a factory is not a transport"
        );
    }

    #[test]
    fn a_queued_message_rests_sealed() {
        let sealer = Ring("k1");
        let job = message().sealed_job(&sealer).unwrap();
        assert_eq!(job.kind, SEND_JOB);
        let stored = job.payload.to_string();
        assert!(!stored.contains("secret-link-token"), "{stored}");
        assert!(!stored.contains("ana@example.com"), "{stored}");
        assert_eq!(job.payload["tag"], "sign-in");
        assert_eq!(Message::from_job(&job.payload, &sealer).unwrap(), message());
    }

    #[test]
    fn another_key_cannot_open_it_and_plain_payloads_still_send() {
        let sealer = Ring("k1");
        let job = message().sealed_job(&sealer).unwrap();
        let other = Ring("k2");
        // Another process may hold the key: worth retrying, not parking.
        assert!(matches!(
            Message::from_job(&job.payload, &other),
            Err(OneError::NotConfigured(_))
        ));
        // Queued before sealing (or by an older build): still delivered.
        let plain = serde_json::to_value(message()).unwrap();
        assert_eq!(Message::from_job(&plain, &sealer).unwrap(), message());
        // Not a message, sealed or not: no process can send it.
        assert!(matches!(
            Message::from_job(&serde_json::json!({ "to": 1 }), &sealer),
            Err(OneError::Invalid(_))
        ));
        let sealed_junk = sealer.seal_text("{\"to\":1}", SEAL_AAD).unwrap();
        assert!(matches!(
            Message::from_job(&serde_json::json!({ "sealed": sealed_junk }), &sealer),
            Err(OneError::Invalid(_))
        ));
        // Under a key this process holds, but it does not open (damaged, or sealed for something
        // else): parked at once, not retried.
        let tampered = sealer.seal_text("{}", "not-mail").unwrap();
        assert!(matches!(
            Message::from_job(&serde_json::json!({ "sealed": tampered }), &sealer),
            Err(OneError::Invalid(_))
        ));
    }

    #[test]
    fn a_sent_message_leaves_only_its_tag() {
        let sealer = Ring("k1");
        let ciphertext = message().sealed_job(&sealer).unwrap().payload;
        let plain = serde_json::to_value(message()).unwrap();
        for payload in [ciphertext, plain] {
            assert_eq!(
                Message::sent_payload(&payload),
                serde_json::json!({ "tag": "sign-in" })
            );
        }
        assert_eq!(
            Message::sent_payload(&serde_json::json!({ "sealed": "x" })),
            serde_json::json!({ "tag": null })
        );
    }
}
