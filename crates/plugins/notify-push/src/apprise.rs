//! `apprise`: an Apprise API server (decision 6, 9), which reaches the services not built in (SMS
//! gateways, Signal and many more). With a configuration `key`, `POST /notify/<key>` sends through
//! the URLs the server keeps under that key (optionally only those with `tag`); with `urls`, a
//! secret since Apprise URLs carry their services' credentials, `POST /notify` sends through
//! them. The title, the text (plain), and a type by severity (critical `failure`, warning
//! `warning`, success `success`, info `info`). `username` and `password` are for a server behind
//! basic authentication.
//!
//! A `424` means some of the server's services failed and others did not; a retry would send
//! again through those that succeeded, so it is permanent and the log shows the answer.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// Kept within what most services Apprise reaches take.
const BODY_MAX: usize = 4000;
const TITLE_MAX: usize = 250;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Apprise {
    pub(crate) reach: Reach,
}

/// A severity's notification type.
pub(crate) const fn kind_of(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "failure",
        Severity::Warning => "warning",
        Severity::Success => "success",
        Severity::Info => "info",
    }
}

/// A configuration key or a tag: 1 to 128 of `[A-Za-z0-9_-]`.
fn valid_word(word: &str) -> bool {
    (1..=128).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn text(notice: &Notice, cx: &RenderCx) -> String {
    let mut text = send::lines(notice, cx);
    for link in &notice.links {
        text.push('\n');
        text.push_str(&link.label);
        text.push_str(": ");
        text.push_str(&link.url);
    }
    render::truncate(&text, BODY_MAX)
}

#[async_trait]
impl NotifyChannel for Apprise {
    fn kind(&self) -> &'static str {
        "apprise"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The Apprise API server's URL." },
                "key": { "type": "string", "maxLength": 128, "description": "A configuration key the server keeps URLs under." },
                "tag": { "type": "string", "maxLength": 128, "description": "Only the key's URLs with this tag." },
                "urls": { "type": "string", "maxLength": 8192, "description": "Apprise URLs to send through, instead of a key (a secret)." },
                "username": { "type": "string", "maxLength": 256, "description": "For a server behind basic authentication (a secret)." },
                "password": { "type": "string", "maxLength": 256, "description": "Its password (a secret)." }
            },
            "required": ["server"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["urls", "username", "password"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::server(&self.reach, config)?;
        let key = config.text("key");
        let urls = config.secret("urls").map(str::trim).unwrap_or_default();
        match (key, urls.is_empty()) {
            (Some(key), true) if valid_word(key) => {}
            (Some(_), true) => {
                return Err("the key is not 1 to 128 letters, digits, - or _".into());
            }
            (None, false) => {}
            (Some(_), false) => return Err("give a key or URLs, not both".into()),
            (None, true) => return Err("give the server's key, or URLs to send through".into()),
        }
        if config.text("tag").is_some_and(|t| !valid_word(t)) {
            return Err("the tag is not 1 to 128 letters, digits, - or _".into());
        }
        send::basic_of(config).map(|_| ())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "title": render::truncate(&notice.title, TITLE_MAX),
                "body": text(notice, cx),
                "type": kind_of(notice.severity),
                "format": "text",
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let body = format!(
            "{}\n{}/notifications",
            send::digest_lines(notices),
            cx.console_url
        );
        Payload {
            body: json!({
                "title": send::digest_title(notices.len(), cx),
                "body": render::truncate(&body, BODY_MAX),
                "type": kind_of(send::worst(notices)),
                "format": "text",
            }),
            text: send::digest_text(notices, cx),
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        _idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let permanent = NotifyError::Permanent;
        self.validate(config).map_err(permanent)?;
        let server = send::server(&self.reach, config).map_err(permanent)?;
        let mut body = payload.body.clone();
        let url = if let Some(key) = config.text("key") {
            if let Some(tag) = config.text("tag") {
                body["tag"] = tag.into();
            }
            send::join(server, &["notify", key])?
        } else {
            body["urls"] = config.secret("urls").unwrap_or_default().trim().into();
            send::join(server, &["notify", ""])?
        };
        let headers: Vec<(&str, String)> = send::basic_of(config)
            .map_err(permanent)?
            .map(|b| ("authorization", b))
            .into_iter()
            .collect();
        let answer = send::request(
            &self.reach,
            url,
            send::Body::Json(body.to_string()),
            &headers,
        )
        .await?;
        if answer.status == 424 {
            return Err(NotifyError::Permanent(
                "the Apprise server could not send through some of its services (424)".into(),
            ));
        }
        answer.classify(None)
    }
}

#[cfg(test)]
mod tests {
    use super::valid_word;

    #[test]
    fn keys_and_tags_have_their_shape() {
        assert!(valid_word("ops-alerts_2"));
        assert!(!valid_word(""));
        assert!(!valid_word("a/b"));
    }
}
