//! `ntfy`: a topic on an ntfy server (decision 6). Published as JSON to the server's root: the
//! title, the text, a priority by severity (critical 5, warning 4, info 3, success 2), tags (an
//! emoji by severity, and the category), the console link as the click action and the links as
//! view actions. Markdown is off, so a value is shown as typed. On a public server the topic name
//! is all a reader needs, so it is a secret like the access token or the user name and password.
//! No server is offered by default (Q-H17-3): the person enters theirs.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// ntfy's limits on a message and a title (bytes; kept in characters to stay under).
const MESSAGE_MAX: usize = 4000;
const TITLE_MAX: usize = 250;

/// ntfy shows at most three actions.
const ACTIONS_MAX: usize = 3;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Ntfy {
    pub(crate) reach: Reach,
}

/// A severity's priority (1 min … 5 max).
pub(crate) const fn priority(severity: Severity) -> u8 {
    match severity {
        Severity::Critical => 5,
        Severity::Warning => 4,
        Severity::Info => 3,
        Severity::Success => 2,
    }
}

/// A severity's tag, which ntfy shows as an emoji.
const fn emoji(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "rotating_light",
        Severity::Warning => "warning",
        Severity::Info => "information_source",
        Severity::Success => "white_check_mark",
    }
}

/// A topic: 1 to 64 of `[-_A-Za-z0-9]`.
fn valid_topic(topic: &str) -> bool {
    (1..=64).contains(&topic.len())
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[async_trait]
impl NotifyChannel for Ntfy {
    fn kind(&self) -> &'static str {
        "ntfy"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The ntfy server's URL." },
                "topic": { "type": "string", "maxLength": 64, "description": "The topic (a secret: on a public server its name is all a reader needs)." },
                "token": { "type": "string", "maxLength": 256, "description": "An access token (a secret)." },
                "username": { "type": "string", "maxLength": 256, "description": "A user name, instead of a token (a secret)." },
                "password": { "type": "string", "maxLength": 256, "description": "Its password (a secret)." }
            },
            "required": ["server", "topic"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["topic", "token", "username", "password"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::server(&self.reach, config)?;
        if !config.secret("topic").is_some_and(valid_topic) {
            return Err("the topic is missing, or is not 1 to 64 letters, digits, - or _".into());
        }
        let basic = send::basic_of(config)?;
        if basic.is_some() && config.secret("token").is_some() {
            return Err("give a token or a user name and password, not both".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let mut tags = vec![emoji(notice.severity).to_owned()];
        if !notice.category.is_empty() {
            tags.push(notice.category.clone());
        }
        let mut body = json!({
            "title": render::truncate(&notice.title, TITLE_MAX),
            "message": render::truncate(&send::lines(notice, cx), MESSAGE_MAX),
            "priority": priority(notice.severity),
            "tags": tags,
            "markdown": false,
        });
        if let Some(first) = notice.links.first() {
            body["click"] = first.url.clone().into();
            let actions: Vec<Value> = notice
                .links
                .iter()
                .take(ACTIONS_MAX)
                .map(|l| json!({ "action": "view", "label": l.label, "url": l.url }))
                .collect();
            body["actions"] = actions.into();
        }
        Payload {
            body,
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut body = json!({
            "title": send::digest_title(notices.len(), cx),
            "message": render::truncate(&send::digest_lines(notices), MESSAGE_MAX),
            "priority": priority(send::worst(notices)),
            "tags": [emoji(send::worst(notices))],
            "markdown": false,
        });
        body["click"] = format!("{}/notifications", cx.console_url).into();
        Payload {
            body,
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
        let url = send::server(&self.reach, config).map_err(permanent)?;
        let topic = config
            .secret("topic")
            .filter(|t| valid_topic(t))
            .ok_or_else(|| permanent("the topic is malformed".into()))?;
        let mut body = payload.body.clone();
        body["topic"] = topic.into();
        let mut headers = Vec::new();
        if let Some(token) = config.secret("token") {
            headers.push(("authorization", format!("Bearer {token}")));
        } else if let Some(basic) = send::basic_of(config).map_err(permanent)? {
            headers.push(("authorization", basic));
        }
        send::request(
            &self.reach,
            url,
            send::Body::Json(body.to_string()),
            &headers,
        )
        .await?
        .classify(Some("/id"))
    }
}

#[cfg(test)]
mod tests {
    use super::valid_topic;

    #[test]
    fn topics_have_their_shape() {
        assert!(valid_topic("ever-one_alerts"));
        assert!(!valid_topic(""));
        assert!(!valid_topic("a/b"));
        assert!(!valid_topic(&"a".repeat(65)));
    }
}
