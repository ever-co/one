//! `mail-resend` — delivers mail through the Resend HTTP API.
//!
//! Config `{"api_key", "from"}`, or `ONE_RESEND_API_KEY` / `ONE_MAIL_FROM`. Without a key the
//! installation does not send through it, but a team may send through its own Resend account
//! (`{api_key, from}`, spec 038 / H17 §3.2 item 7): the plugin registers its factory either way.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_mail_api::{
    MailTransport, MailTransports, Message, OverrideConfig, TransportFactory, check_headers,
};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("mail-resend"),
    name: "Mail via Resend",
    version: "0.1.0",
    description: "Delivers mail through the Resend API.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["api.resend.com"],
    env: &["ONE_RESEND_API_KEY", "ONE_MAIL_FROM"],
    storage: &[],
};

/// The default sender.
pub const DEFAULT_FROM: &str = "Ever One <no-reply@one.ever.co>";

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    api_key: Option<String>,
    from: Option<String>,
    base_url: Option<String>,
}

fn settings(config: &serde_json::Value) -> PluginResult<Settings> {
    let mut s: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if s.api_key.is_none() {
        s.api_key = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_RESEND_API_KEY").ok();
    }
    if s.from.is_none() {
        s.from = ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_MAIL_FROM").ok();
    }
    Ok(s)
}

/// The plugin.
#[derive(Default)]
pub struct ResendPlugin;

impl ResendPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for ResendPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &serde_json::Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let s = settings(cx.config())?;
        // R14: only the hosts the manifest declares, and the configured endpoint.
        let http = ever_one_outbound::builder(&MANIFEST, s.base_url.iter())
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let base_url = s
            .base_url
            .unwrap_or_else(|| "https://api.resend.com".into());
        let transports = cx.resources().require::<MailTransports>(MANIFEST.id)?;
        // A team's own account reaches the installation's endpoint only, with its own key.
        transports.register_factory(Arc::new(TeamResend {
            http: http.clone(),
            base_url: base_url.clone(),
        }));
        let Some(api_key) = s.api_key.filter(|k| !k.is_empty()) else {
            tracing::info!("mail-resend: no API key; the installation does not send through it");
            return Ok(());
        };
        transports.register(Arc::new(Resend {
            http,
            api_key,
            from: s.from.unwrap_or_else(|| DEFAULT_FROM.into()),
            base_url,
        }));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

struct Resend {
    http: reqwest::Client,
    api_key: String,
    from: String,
    base_url: String,
}

/// The request body Resend expects.
fn body(from: &str, message: &Message) -> serde_json::Value {
    let mut body = serde_json::json!({
        "from": from,
        "to": [message.to],
        "subject": message.subject,
        "html": message.html,
        "text": message.text,
    });
    if let Some(tag) = &message.tag {
        body["tags"] = serde_json::json!([{ "name": "kind", "value": tag }]);
    }
    if !message.headers.is_empty() {
        body["headers"] = serde_json::json!(message.headers);
    }
    body
}

/// A team's own account: `{api_key, from}`.
fn account_of(config: &serde_json::Value) -> Result<(String, String), String> {
    let text = |field: &str| {
        config
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let api_key = text("api_key").ok_or("`api_key` is the team's Resend API key")?;
    let from = text("from").ok_or("`from` is a sender on the team's verified domain")?;
    Ok((api_key, from))
}

/// The factory of a team's own Resend account.
struct TeamResend {
    http: reqwest::Client,
    base_url: String,
}

#[async_trait]
impl TransportFactory for TeamResend {
    fn id(&self) -> &'static str {
        "resend"
    }

    fn check(&self, config: &serde_json::Value) -> Result<(), String> {
        account_of(config).map(|_| ())
    }

    async fn build(&self, config: &OverrideConfig) -> Result<Arc<dyn MailTransport>, OneError> {
        let (api_key, from) = account_of(&config.config).map_err(OneError::invalid)?;
        Ok(Arc::new(Resend {
            http: self.http.clone(),
            api_key,
            from,
            base_url: self.base_url.clone(),
        }))
    }
}

#[async_trait]
impl MailTransport for Resend {
    fn id(&self) -> &'static str {
        "resend"
    }

    async fn send(&self, message: &Message) -> Result<(), OneError> {
        check_headers(&message.headers)?;
        let response = self
            .http
            .post(format!("{}/emails", self.base_url))
            .bearer_auth(&self.api_key)
            .json(&body(&self.from, message))
            .send()
            .await
            .map_err(|e| OneError::Upstream {
                service: "resend".into(),
                message: e.to_string(),
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let detail = response.text().await.unwrap_or_default();
        if status.is_client_error() && status.as_u16() != 429 {
            Err(OneError::invalid(format!(
                "resend refused the message ({status}): {detail}"
            )))
        } else {
            Err(OneError::Upstream {
                service: "resend".into(),
                message: format!("{status}: {detail}"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use ever_one_mail_api::Message;

    #[test]
    fn the_body_carries_both_parts_and_the_tag() {
        let m = Message {
            to: "a@b.co".into(),
            subject: "s".into(),
            html: "<p>h</p>".into(),
            text: "t".into(),
            tag: Some("sign-in".into()),
            ..Message::default()
        };
        let b = super::body("Ever One <no-reply@one.ever.co>", &m);
        assert_eq!(b["to"][0], "a@b.co");
        assert_eq!(b["tags"][0]["value"], "sign-in");
        assert_eq!(b["text"], "t");
        assert!(b.get("headers").is_none(), "control: no extra field");
    }

    /// T-H65-3: the extra header fields go in the request's `headers`.
    #[test]
    fn extra_header_fields_are_sent() {
        let m = Message {
            to: "a@b.co".into(),
            headers: std::collections::BTreeMap::from([(
                "List-Unsubscribe-Post".to_owned(),
                "List-Unsubscribe=One-Click".to_owned(),
            )]),
            ..Message::default()
        };
        let b = super::body("Ever One <no-reply@one.ever.co>", &m);
        assert_eq!(
            b["headers"],
            serde_json::json!({ "List-Unsubscribe-Post": "List-Unsubscribe=One-Click" })
        );
    }

    #[test]
    fn a_team_account_needs_its_key_and_sender() {
        let ok = serde_json::json!({ "api_key": "re_x", "from": "Ops <ops@shop.example>" });
        assert_eq!(
            super::account_of(&ok).unwrap(),
            ("re_x".to_owned(), "Ops <ops@shop.example>".to_owned())
        );
        for bad in [
            serde_json::json!({ "api_key": "re_x" }),
            serde_json::json!({ "from": "ops@shop.example" }),
            serde_json::json!({ "api_key": " ", "from": "ops@shop.example" }),
        ] {
            assert!(super::account_of(&bad).is_err(), "{bad}");
        }
    }
}
