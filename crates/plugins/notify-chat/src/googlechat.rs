//! `googlechat`: a space's incoming webhook (decision 6). A `cardsV2` card (header, summary, fields
//! as decorated text, link buttons, footer); `thread.threadKey` is the notice's `group_key`, so a
//! condition's notices reply in one thread. Values are escaped for the card's HTML subset.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RateLimit, RenderCx, ResolvedConfig, Sent,
    render::{self, escape_html},
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct GoogleChat {
    pub(crate) reach: Reach,
}

/// A plain-text part with `<` followed by a zero-width space, so `<users/all>` cannot mention.
fn unlinked(text: &str) -> String {
    text.replace('<', "<\u{200b}")
}

fn widgets(notice: &Notice, cx: &RenderCx) -> Vec<Value> {
    let mut widgets = Vec::new();
    if !notice.summary.is_empty() {
        widgets.push(json!({ "textParagraph": { "text": escape_html(&notice.summary) } }));
    }
    for field in &notice.fields {
        widgets.push(json!({
            "decoratedText": { "topLabel": escape_html(&field.label), "text": escape_html(&field.value) }
        }));
    }
    if !notice.links.is_empty() {
        let buttons: Vec<Value> = notice
            .links
            .iter()
            .map(|l| json!({ "text": l.label, "onClick": { "openLink": { "url": l.url } } }))
            .collect();
        widgets.push(json!({ "buttonList": { "buttons": buttons } }));
    }
    widgets.push(json!({
        "textParagraph": { "text": format!("<font color=\"#667085\">{}</font>", escape_html(&send::footer(notice, cx))) }
    }));
    widgets
}

#[async_trait]
impl NotifyChannel for GoogleChat {
    fn kind(&self) -> &'static str {
        "googlechat"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The space's webhook URL (a secret: it carries the key and token)."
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
                "text": unlinked(&notice.title),
                "cardsV2": [{
                    "cardId": notice.id,
                    "card": {
                        "header": {
                            "title": render::truncate(&unlinked(&notice.title), 200),
                            "subtitle": format!(
                                "{} · {}",
                                notice.severity.as_str(),
                                notice.category
                            ),
                        },
                        "sections": [{ "widgets": widgets(notice, cx) }],
                    },
                }],
                "thread": { "threadKey": notice.group_key },
            }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut widgets: Vec<Value> = notices
            .iter()
            .take(send::DIGEST_LINES)
            .map(|n| {
                let title = escape_html(&n.title);
                let text = match n.links.first() {
                    Some(link) => format!(
                        "<b>{}</b> <a href=\"{}\">{title}</a>",
                        n.severity.as_str(),
                        escape_html(&link.url)
                    ),
                    None => format!("<b>{}</b> {title}", n.severity.as_str()),
                };
                json!({ "textParagraph": { "text": text } })
            })
            .collect();
        if notices.len() > send::DIGEST_LINES {
            widgets.push(json!({
                "textParagraph": { "text": format!("and {} more", notices.len() - send::DIGEST_LINES) }
            }));
        }
        let title = send::digest_title(notices.len(), cx);
        Payload {
            body: json!({
                "text": unlinked(&title),
                "cardsV2": [{
                    "cardId": "digest",
                    "card": {
                        "header": { "title": unlinked(&title) },
                        "sections": [{ "widgets": widgets }],
                    },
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
        let mut url =
            send::destination(&self.reach, config, "url").map_err(NotifyError::Permanent)?;
        if payload.body.get("thread").is_some() {
            url.query_pairs_mut()
                .append_pair("messageReplyOption", "REPLY_MESSAGE_FALLBACK_TO_NEW_THREAD");
        }
        send::json(&self.reach, reqwest::Method::POST, url, &payload.body, &[]).await
    }

    fn limits(&self) -> RateLimit {
        // A space takes about one message a second.
        RateLimit {
            sends: 1,
            per: Duration::from_secs(1),
        }
    }
}
