//! `zulip`: a bot posting to a stream (decision 6). The message is markdown (values escaped, `@`
//! cannot mention); its topic is the notice's category, or its `group_key` when the channel groups
//! by condition. Sent as a form to `{site}/api/v1/messages` with the bot's email and API key.

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach, markdown};

/// Zulip's limits on a topic and a message.
const TOPIC_MAX: usize = 60;
const CONTENT_MAX: usize = 10_000;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Zulip {
    pub(crate) reach: Reach,
}

fn content(notice: &Notice, cx: &RenderCx) -> String {
    let mut lines = vec![format!(
        "**{}** · {}",
        markdown(&notice.title),
        notice.severity.as_str()
    )];
    if !notice.summary.is_empty() {
        lines.push(markdown(&notice.summary));
    }
    for field in &notice.fields {
        lines.push(format!(
            "**{}:** {}",
            markdown(&field.label),
            markdown(&field.value)
        ));
    }
    let anchors: Vec<String> = notice
        .links
        .iter()
        .map(|l| format!("[{}]({})", markdown(&l.label), l.url))
        .collect();
    if !anchors.is_empty() {
        lines.push(anchors.join(" · "));
    }
    lines.push(format!("*{}*", markdown(&send::footer(notice, cx))));
    render::truncate(&lines.join("\n"), CONTENT_MAX)
}

/// A stream name: 1 to 60 characters, no control characters.
fn valid_stream(stream: &str) -> bool {
    let count = stream.chars().count();
    (1..=60).contains(&count) && !stream.chars().any(char::is_control)
}

#[async_trait]
impl NotifyChannel for Zulip {
    fn kind(&self) -> &'static str {
        "zulip"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "site": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The organisation's URL." },
                "bot_email": { "type": "string", "format": "email", "maxLength": 254 },
                "api_key": { "type": "string", "maxLength": 256, "description": "The bot's API key (a secret)." },
                "stream": { "type": "string", "maxLength": 60 },
                "topic": { "type": "string", "enum": ["category", "group"], "default": "category" }
            },
            "required": ["site", "bot_email", "api_key", "stream"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["api_key"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        self.reach
            .check(config.text("site").ok_or("the site URL is missing")?)?;
        let email = config
            .text("bot_email")
            .ok_or("the bot's email is missing")?;
        if !email.contains('@') || email.len() > 254 {
            return Err("the bot's email is not an address".into());
        }
        if config.secret("api_key").is_none_or(str::is_empty) {
            return Err("the API key is missing".into());
        }
        if !config.text("stream").is_some_and(valid_stream) {
            return Err("the stream name is missing or too long".into());
        }
        match config.text("topic") {
            None | Some("category" | "group") => Ok(()),
            Some(other) => Err(format!("`{other}` is not a topic choice")),
        }
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "content": content(notice, cx),
                "category": notice.category,
                "group_key": notice.group_key,
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut lines = vec![format!(
            "**{}**",
            markdown(&send::digest_title(notices.len(), cx))
        )];
        for n in notices.iter().take(send::DIGEST_LINES) {
            let title = markdown(&n.title);
            lines.push(match n.links.first() {
                Some(link) => format!("* **{}** [{title}]({})", n.severity.as_str(), link.url),
                None => format!("* **{}** {title}", n.severity.as_str()),
            });
        }
        if notices.len() > send::DIGEST_LINES {
            lines.push(format!("and {} more", notices.len() - send::DIGEST_LINES));
        }
        Payload {
            body: json!({
                "content": render::truncate(&lines.join("\n"), CONTENT_MAX),
                "category": "digest",
                "group_key": "digest",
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
        let permanent = |e: &str| NotifyError::Permanent(e.to_owned());
        let mut url = self
            .reach
            .check(config.text("site").unwrap_or_default())
            .map_err(|e| permanent(&e))?;
        url.path_segments_mut()
            .map_err(|()| permanent("the site URL cannot take a path"))?
            .pop_if_empty()
            .extend(["api", "v1", "messages"]);
        let email = config.text("bot_email").unwrap_or_default();
        let key = config
            .secret("api_key")
            .ok_or_else(|| permanent("the API key is missing"))?;
        let topic_field = if config.text("topic") == Some("group") {
            "group_key"
        } else {
            "category"
        };
        let topic = payload
            .body
            .get(topic_field)
            .and_then(Value::as_str)
            .unwrap_or("notifications");
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("type", "stream")
            .append_pair("to", config.text("stream").unwrap_or_default())
            .append_pair("topic", &render::truncate(topic, TOPIC_MAX))
            .append_pair(
                "content",
                payload
                    .body
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
            .finish();
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{key}"));
        send::request(
            &self.reach,
            reqwest::Method::POST,
            url,
            send::Body::Form(form),
            &[("authorization", format!("Basic {auth}"))],
        )
        .await?
        .classify()
    }
}

#[cfg(test)]
mod tests {
    use super::valid_stream;

    #[test]
    fn streams_are_short_names() {
        assert!(valid_stream("deploys"));
        assert!(valid_stream("ops alerts"));
        assert!(!valid_stream(""));
        assert!(!valid_stream(&"x".repeat(61)));
        assert!(!valid_stream("a\nb"));
    }
}
