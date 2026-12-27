//! `teams`: a workflow webhook that posts to a channel (decision 6). An Adaptive Card 1.5 in a
//! `message` envelope: the title in the severity's colour, the summary, the fields as a fact set, a
//! subtle footer and the links as `Action.OpenUrl`. Values are escaped for the card's markdown.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach, markdown};

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Teams {
    pub(crate) reach: Reach,
}

/// The card colour a severity takes.
const fn colour(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "Attention",
        Severity::Warning => "Warning",
        Severity::Success => "Good",
        Severity::Info => "Accent",
    }
}

/// An Adaptive Card in the envelope a workflow webhook takes.
fn envelope(body: &[Value], actions: &[Value]) -> Value {
    json!({
        "type": "message",
        "attachments": [{
            "contentType": "application/vnd.microsoft.card.adaptive",
            "contentUrl": null,
            "content": {
                "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                "type": "AdaptiveCard",
                "version": "1.5",
                "body": body,
                "actions": actions,
                "msteams": { "width": "Full" },
            },
        }],
    })
}

fn card(notice: &Notice, cx: &RenderCx) -> Value {
    let mut body = vec![json!({
        "type": "TextBlock",
        "text": markdown(&notice.title),
        "weight": "Bolder",
        "size": "Medium",
        "color": colour(notice.severity),
        "wrap": true,
    })];
    if !notice.summary.is_empty() {
        body.push(json!({ "type": "TextBlock", "text": markdown(&notice.summary), "wrap": true }));
    }
    if !notice.fields.is_empty() {
        let facts: Vec<Value> = notice
            .fields
            .iter()
            .map(|f| json!({ "title": markdown(&f.label), "value": markdown(&f.value) }))
            .collect();
        body.push(json!({ "type": "FactSet", "facts": facts }));
    }
    body.push(json!({
        "type": "TextBlock",
        "text": markdown(&send::footer(notice, cx)),
        "isSubtle": true,
        "size": "Small",
        "wrap": true,
    }));
    let actions: Vec<Value> = notice
        .links
        .iter()
        .map(|l| json!({ "type": "Action.OpenUrl", "title": l.label, "url": l.url }))
        .collect();
    envelope(&body, &actions)
}

#[async_trait]
impl NotifyChannel for Teams {
    fn kind(&self) -> &'static str {
        "teams"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The workflow's webhook URL (a secret: it is the credential)."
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
            body: card(notice, cx),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let worst = send::worst(notices);
        let mut body = vec![json!({
            "type": "TextBlock",
            "text": markdown(&send::digest_title(notices.len(), cx)),
            "weight": "Bolder",
            "size": "Medium",
            "color": colour(worst),
            "wrap": true,
        })];
        for n in notices.iter().take(send::DIGEST_LINES) {
            let title = markdown(&n.title);
            let text = match n.links.first() {
                Some(link) => format!("**{}** [{title}]({})", n.severity.as_str(), link.url),
                None => format!("**{}** {title}", n.severity.as_str()),
            };
            body.push(
                json!({ "type": "TextBlock", "text": text, "wrap": true, "spacing": "Small" }),
            );
        }
        if notices.len() > send::DIGEST_LINES {
            body.push(json!({
                "type": "TextBlock",
                "text": format!("and {} more", notices.len() - send::DIGEST_LINES),
                "isSubtle": true,
                "wrap": true,
            }));
        }
        Payload {
            body: envelope(&body, &[]),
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
}
