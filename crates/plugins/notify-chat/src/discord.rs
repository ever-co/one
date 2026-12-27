//! `discord`: a channel webhook (decision 6). One embed per notice (title, link, summary, fields,
//! colour, timestamp, footer); mentions are switched off (`allowed_mentions.parse = []`). A thread
//! id posts into a thread of a forum or text channel.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RateLimit, RenderCx, ResolvedConfig, Sent, render,
};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

use crate::send::{self, Reach, markdown};

/// Discord's limits on an embed's title, a field's value and a description.
const TITLE_MAX: usize = 256;
const FIELD_MAX: usize = 1024;
const DESCRIPTION_MAX: usize = 4096;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Discord {
    pub(crate) reach: Reach,
}

fn embed(notice: &Notice, cx: &RenderCx) -> Value {
    let fields: Vec<Value> = notice
        .fields
        .iter()
        .map(|f| {
            json!({
                "name": render::truncate(&f.label, TITLE_MAX),
                "value": render::truncate(&markdown(&f.value), FIELD_MAX),
                "inline": true,
            })
        })
        .collect();
    let mut embed = json!({
        "title": render::truncate(&notice.title, TITLE_MAX),
        "description": render::truncate(&markdown(&notice.summary), DESCRIPTION_MAX),
        "color": send::colour_number(notice.severity),
        "fields": fields,
        "timestamp": notice.occurred_at.format(&Rfc3339).unwrap_or_default(),
        "footer": { "text": format!("{} · {}", cx.instance_name, notice.category) },
    });
    if let Some(link) = notice.links.first() {
        embed["url"] = link.url.clone().into();
    }
    embed
}

/// A thread id is a snowflake: digits.
fn valid_thread(thread: &str) -> bool {
    !thread.is_empty() && thread.len() <= 20 && thread.bytes().all(|b| b.is_ascii_digit())
}

#[async_trait]
impl NotifyChannel for Discord {
    fn kind(&self) -> &'static str {
        "discord"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The channel webhook URL (a secret: it is the credential)."
                },
                "thread_id": { "type": "string", "pattern": "^[0-9]{1,20}$", "description": "Post into this thread." }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["url"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::destination(&self.reach, config, "url")?;
        match config.text("thread_id").filter(|t| !t.is_empty()) {
            Some(thread) if !valid_thread(thread) => Err(format!("`{thread}` is not a thread id")),
            _ => Ok(()),
        }
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "embeds": [embed(notice, cx)],
                "allowed_mentions": { "parse": [] },
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut lines: Vec<String> = notices
            .iter()
            .take(send::DIGEST_LINES)
            .map(|n| {
                let title = markdown(&n.title);
                match n.links.first() {
                    Some(link) => format!("**{}** [{title}]({})", n.severity.as_str(), link.url),
                    None => format!("**{}** {title}", n.severity.as_str()),
                }
            })
            .collect();
        if notices.len() > send::DIGEST_LINES {
            lines.push(format!("and {} more", notices.len() - send::DIGEST_LINES));
        }
        Payload {
            body: json!({
                "embeds": [{
                    "title": send::digest_title(notices.len(), cx),
                    "description": render::truncate(&lines.join("\n"), DESCRIPTION_MAX),
                    "color": send::colour_number(send::worst(notices)),
                }],
                "allowed_mentions": { "parse": [] },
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
        let mut url =
            send::destination(&self.reach, config, "url").map_err(NotifyError::Permanent)?;
        if let Some(thread) = config
            .text("thread_id")
            .filter(|t| !t.is_empty() && valid_thread(t))
        {
            url.query_pairs_mut().append_pair("thread_id", thread);
        }
        send::json(&self.reach, reqwest::Method::POST, url, &payload.body, &[]).await
    }

    fn limits(&self) -> RateLimit {
        // A webhook takes five messages per two seconds.
        RateLimit {
            sends: 5,
            per: Duration::from_secs(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::valid_thread;

    #[test]
    fn thread_ids_are_snowflakes() {
        assert!(valid_thread("1234567890123456789"));
        assert!(!valid_thread("12a"));
        assert!(!valid_thread(""));
        assert!(!valid_thread("123456789012345678901"));
    }
}
