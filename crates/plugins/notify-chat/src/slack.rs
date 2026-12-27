//! `slack`: an incoming webhook (decision 6). Block Kit inside one attachment, so the message
//! carries the severity's colour: a header, the summary, the fields, a context line and the links
//! as buttons. Every value is escaped for mrkdwn, so none becomes a mention or a link.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RateLimit, RenderCx, ResolvedConfig, Sent, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// Slack's limits on a header and a button's text.
const HEADER_MAX: usize = 150;
const BUTTON_MAX: usize = 75;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Slack {
    pub(crate) reach: Reach,
}

fn plain(text: &str, max: usize) -> Value {
    json!({ "type": "plain_text", "text": render::truncate(text, max), "emoji": false })
}

fn mrkdwn(text: &str) -> Value {
    json!({ "type": "mrkdwn", "text": render::to_slack_mrkdwn(text) })
}

/// The blocks of one notice.
fn blocks(notice: &Notice, cx: &RenderCx) -> Vec<Value> {
    let mut blocks = vec![json!({ "type": "header", "text": plain(&notice.title, HEADER_MAX) })];
    if !notice.summary.is_empty() {
        blocks.push(json!({ "type": "section", "text": mrkdwn(&notice.summary) }));
    }
    if !notice.fields.is_empty() {
        let fields: Vec<Value> = notice
            .fields
            .iter()
            .map(|f| {
                json!({
                    "type": "mrkdwn",
                    "text": format!(
                        "*{}*\n{}",
                        render::to_slack_mrkdwn(&f.label),
                        render::to_slack_mrkdwn(&f.value)
                    ),
                })
            })
            .collect();
        blocks.push(json!({ "type": "section", "fields": fields }));
    }
    blocks.push(json!({
        "type": "context",
        "elements": [mrkdwn(&send::footer(notice, cx))],
    }));
    if !notice.links.is_empty() {
        let buttons: Vec<Value> = notice
            .links
            .iter()
            .enumerate()
            .map(|(i, l)| {
                json!({
                    "type": "button",
                    "action_id": format!("link_{i}"),
                    "text": plain(&l.label, BUTTON_MAX),
                    "url": l.url,
                })
            })
            .collect();
        blocks.push(json!({ "type": "actions", "elements": buttons }));
    }
    blocks
}

#[async_trait]
impl NotifyChannel for Slack {
    fn kind(&self) -> &'static str {
        "slack"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The incoming webhook URL (a secret: it is the credential)."
                }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["url"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::destination(&self.reach, config, "url").map(|_| ())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "text": render::to_slack_mrkdwn(&notice.title),
                "attachments": [{
                    "color": send::colour(notice.severity),
                    "blocks": blocks(notice, cx),
                }],
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let title = send::digest_title(notices.len(), cx);
        let mut lines: Vec<String> = notices
            .iter()
            .take(send::DIGEST_LINES)
            .map(|n| {
                let title = render::to_slack_mrkdwn(&n.title);
                match n.links.first() {
                    Some(link) => format!(
                        "*{}* <{}|{title}>",
                        n.severity.as_str(),
                        render::to_slack_mrkdwn(&link.url)
                    ),
                    None => format!("*{}* {title}", n.severity.as_str()),
                }
            })
            .collect();
        if notices.len() > send::DIGEST_LINES {
            lines.push(format!("and {} more", notices.len() - send::DIGEST_LINES));
        }
        Payload {
            body: json!({
                "text": render::to_slack_mrkdwn(&title),
                "attachments": [{
                    "color": send::colour(send::worst(notices)),
                    "blocks": [
                        { "type": "header", "text": plain(&title, HEADER_MAX) },
                        { "type": "section", "text": { "type": "mrkdwn", "text": lines.join("\n") } },
                    ],
                }],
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
        let url = send::destination(&self.reach, config, "url").map_err(NotifyError::Permanent)?;
        send::json(&self.reach, reqwest::Method::POST, url, &payload.body, &[]).await
    }

    fn limits(&self) -> RateLimit {
        // An incoming webhook takes about one message a second.
        RateLimit {
            sends: 1,
            per: std::time::Duration::from_secs(1),
        }
    }
}
