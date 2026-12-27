//! `telegram`: a bot posting to a chat (decision 6). HTML parse mode (values escaped), link
//! previews off, the links as inline buttons; a forum chat's topic is chosen per category
//! (`topics`, `message_thread_id`). The bot token is the credential; `api_url` points at a
//! self-hosted Bot API server instead of the public one.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RateLimit, RenderCx, ResolvedConfig, Sent,
    render::{self, escape_html},
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// The public Bot API.
const API_URL: &str = "https://api.telegram.org";

/// Telegram's limit on a message.
const TEXT_MAX: usize = 4096;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Telegram {
    pub(crate) reach: Reach,
}

/// A value as HTML: escaped, and `@` followed by a zero-width space so it cannot mention.
fn html(text: &str) -> String {
    escape_html(text).replace('@', "@\u{200b}")
}

fn text(notice: &Notice, cx: &RenderCx) -> String {
    let mut lines = vec![
        format!("<b>{}</b>", html(&notice.title)),
        format!(
            "<i>{} · {}</i>",
            notice.severity.as_str(),
            html(&notice.category)
        ),
    ];
    if !notice.summary.is_empty() {
        lines.push(html(&notice.summary));
    }
    for field in &notice.fields {
        lines.push(format!(
            "<b>{}:</b> {}",
            html(&field.label),
            html(&field.value)
        ));
    }
    lines.push(format!("<i>{}</i>", html(&send::footer(notice, cx))));
    render::truncate(&lines.join("\n"), TEXT_MAX)
}

/// A bot token: `<digits>:<35 or so of [A-Za-z0-9_-]>`.
fn valid_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
            && (20..=100).contains(&secret.len())
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// A chat: a numeric id (negative for groups) or `@channelusername`.
fn valid_chat(chat: &str) -> bool {
    let digits = chat.strip_prefix('-').unwrap_or(chat);
    (!digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit()))
        || chat.strip_prefix('@').is_some_and(|name| {
            (4..=32).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

#[async_trait]
impl NotifyChannel for Telegram {
    fn kind(&self) -> &'static str {
        "telegram"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "token": { "type": "string", "maxLength": 128, "description": "The bot's token (a secret)." },
                "chat_id": { "type": "string", "maxLength": 33, "description": "A chat id, or @channelusername." },
                "topics": {
                    "type": "object",
                    "additionalProperties": { "type": "integer", "minimum": 1 },
                    "description": "A forum topic per category."
                },
                "api_url": { "type": "string", "format": "uri", "maxLength": 2048, "description": "A self-hosted Bot API server." }
            },
            "required": ["token", "chat_id"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["token"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        if !config.secret("token").is_some_and(valid_token) {
            return Err("the bot token is missing or malformed".into());
        }
        if !config.text("chat_id").is_some_and(valid_chat) {
            return Err("the chat id is missing, or is not a number or @channelusername".into());
        }
        if let Some(topics) = config.config.get("topics") {
            let ok = topics
                .as_object()
                .is_some_and(|t| t.values().all(|v| v.as_u64().is_some_and(|id| id > 0)));
            if !ok {
                return Err("topics map a category to a topic id".into());
            }
        }
        self.reach
            .check(config.text("api_url").unwrap_or(API_URL))
            .map(|_| ())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let mut body = json!({
            "text": text(notice, cx),
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
            "category": notice.category,
        });
        if !notice.links.is_empty() {
            let row: Vec<Value> = notice
                .links
                .iter()
                .map(|l| json!({ "text": l.label, "url": l.url }))
                .collect();
            body["reply_markup"] = json!({ "inline_keyboard": [row] });
        }
        Payload {
            body,
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut lines = vec![format!(
            "<b>{}</b>",
            escape_html(&send::digest_title(notices.len(), cx))
        )];
        for n in notices.iter().take(send::DIGEST_LINES) {
            let title = html(&n.title);
            lines.push(match n.links.first() {
                Some(link) => format!(
                    "<b>{}</b> <a href=\"{}\">{title}</a>",
                    n.severity.as_str(),
                    escape_html(&link.url)
                ),
                None => format!("<b>{}</b> {title}", n.severity.as_str()),
            });
        }
        if notices.len() > send::DIGEST_LINES {
            lines.push(format!("and {} more", notices.len() - send::DIGEST_LINES));
        }
        Payload {
            body: json!({
                "text": render::truncate(&lines.join("\n"), TEXT_MAX),
                "parse_mode": "HTML",
                "link_preview_options": { "is_disabled": true },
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
        let token = config
            .secret("token")
            .filter(|t| valid_token(t))
            .ok_or_else(|| permanent("the bot token is malformed"))?;
        let mut url = self
            .reach
            .check(config.text("api_url").unwrap_or(API_URL))
            .map_err(|e| permanent(&e))?;
        url.path_segments_mut()
            .map_err(|()| permanent("the API URL cannot take a path"))?
            .pop_if_empty()
            .extend([format!("bot{token}").as_str(), "sendMessage"]);
        let mut body = payload.body.clone();
        let category = body
            .as_object_mut()
            .and_then(|b| b.remove("category"))
            .and_then(|c| c.as_str().map(str::to_owned));
        body["chat_id"] = config.text("chat_id").unwrap_or_default().into();
        if let Some(topic) = category.and_then(|c| config.config.get("topics")?.get(c)?.as_u64()) {
            body["message_thread_id"] = topic.into();
        }
        let mut answer = send::request(
            &self.reach,
            reqwest::Method::POST,
            url,
            send::Body::Json(body.to_string()),
            &[],
        )
        .await?;
        let reply = answer.json();
        if answer.status == 429 && answer.retry_after.is_none() {
            answer.retry_after = reply
                .pointer("/parameters/retry_after")
                .and_then(Value::as_u64)
                .map(|s| s.to_string());
        }
        let mut sent = answer.classify()?;
        sent.provider_ref = reply
            .pointer("/result/message_id")
            .and_then(Value::as_u64)
            .map(|id| id.to_string());
        Ok(sent)
    }

    fn limits(&self) -> RateLimit {
        // A chat takes about one message a second.
        RateLimit {
            sends: 1,
            per: Duration::from_secs(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{valid_chat, valid_token};

    #[test]
    fn tokens_and_chats_have_their_shapes() {
        assert!(valid_token("123456:ABCdefGHIjklMNOpqrSTUvwxYZ_0123456-78"));
        assert!(!valid_token("123456"));
        assert!(!valid_token("abc:ABCdefGHIjklMNOpqrSTUvwxYZ"));
        assert!(!valid_token("123:short"));
        assert!(valid_chat("-1001234567890"));
        assert!(valid_chat("42"));
        assert!(valid_chat("@ops_alerts"));
        assert!(!valid_chat("@a"));
        assert!(!valid_chat("ops"));
    }
}
