//! `matrix`: a bot account posting to a room (decision 6). An `m.notice` with an HTML
//! `formatted_body`, sent with `PUT …/send/m.room.message/{txn}` where the transaction id is the
//! delivery's idempotency key, so a retry is not posted twice. `m.mentions` is empty, and `@` in
//! the plain body cannot mention.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent,
    render::{self, escape_html},
};
use serde_json::{Value, json};

use crate::send::{self, Reach, quiet};

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Matrix {
    pub(crate) reach: Reach,
}

fn html(notice: &Notice, cx: &RenderCx) -> String {
    let mut out = format!(
        "<p><font data-mx-color=\"{}\">●</font> <strong>{}</strong></p>",
        send::colour(notice.severity),
        escape_html(&notice.title)
    );
    if !notice.summary.is_empty() {
        out.push_str("<p>");
        out.push_str(&escape_html(&notice.summary));
        out.push_str("</p>");
    }
    if !notice.fields.is_empty() {
        out.push_str("<ul>");
        for field in &notice.fields {
            out.push_str("<li><strong>");
            out.push_str(&escape_html(&field.label));
            out.push_str(":</strong> ");
            out.push_str(&escape_html(&field.value));
            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }
    let links: Vec<String> = notice
        .links
        .iter()
        .map(|l| {
            format!(
                "<a href=\"{}\">{}</a>",
                escape_html(&l.url),
                escape_html(&l.label)
            )
        })
        .collect();
    if !links.is_empty() {
        out.push_str("<p>");
        out.push_str(&links.join(" · "));
        out.push_str("</p>");
    }
    out.push_str("<p><sub>");
    out.push_str(&escape_html(&send::footer(notice, cx)));
    out.push_str("</sub></p>");
    out
}

fn message(plain: &str, html: &str) -> Value {
    json!({
        "msgtype": "m.notice",
        "body": quiet(plain),
        "format": "org.matrix.custom.html",
        "formatted_body": html,
        "m.mentions": {},
    })
}

/// A room id: `!opaque:server`.
fn valid_room(room: &str) -> bool {
    room.len() <= 255
        && room.starts_with('!')
        && room.contains(':')
        && !room.chars().any(|c| c.is_whitespace() || c.is_control())
}

#[async_trait]
impl NotifyChannel for Matrix {
    fn kind(&self) -> &'static str {
        "matrix"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "homeserver": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The homeserver's client API URL." },
                "room_id": { "type": "string", "pattern": "^!.+:.+$", "maxLength": 255 },
                "access_token": { "type": "string", "maxLength": 1024, "description": "The bot account's access token (a secret)." }
            },
            "required": ["homeserver", "room_id", "access_token"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["access_token"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        self.reach.check(
            config
                .text("homeserver")
                .ok_or("the homeserver URL is missing")?,
        )?;
        if !config.text("room_id").is_some_and(valid_room) {
            return Err("the room id is missing or is not `!id:server`".into());
        }
        if config.secret("access_token").is_none_or(str::is_empty) {
            return Err("the access token is missing".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let text = render::to_plain(notice);
        Payload {
            body: message(&text, &html(notice, cx)),
            text,
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let mut out = format!(
            "<p><strong>{}</strong></p><ul>",
            escape_html(&send::digest_title(notices.len(), cx))
        );
        for n in notices.iter().take(send::DIGEST_LINES) {
            let title = escape_html(&n.title);
            out.push_str("<li><strong>");
            out.push_str(n.severity.as_str());
            out.push_str("</strong> ");
            match n.links.first() {
                Some(link) => {
                    out.push_str("<a href=\"");
                    out.push_str(&escape_html(&link.url));
                    out.push_str("\">");
                    out.push_str(&title);
                    out.push_str("</a>");
                }
                None => out.push_str(&title),
            }
            out.push_str("</li>");
        }
        out.push_str("</ul>");
        if notices.len() > send::DIGEST_LINES {
            out.push_str("<p>and ");
            out.push_str(&(notices.len() - send::DIGEST_LINES).to_string());
            out.push_str(" more</p>");
        }
        let text = send::digest_text(notices, cx);
        Payload {
            body: message(&text, &out),
            text,
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let permanent = |e: &str| NotifyError::Permanent(e.to_owned());
        let mut url = self
            .reach
            .check(config.text("homeserver").unwrap_or_default())
            .map_err(|e| permanent(&e))?;
        let room = config
            .text("room_id")
            .filter(|r| valid_room(r))
            .ok_or_else(|| permanent("the room id is not valid"))?;
        url.path_segments_mut()
            .map_err(|()| permanent("the homeserver URL cannot take a path"))?
            .pop_if_empty()
            .extend([
                "_matrix",
                "client",
                "v3",
                "rooms",
                room,
                "send",
                "m.room.message",
                idempotency_key,
            ]);
        let token = config
            .secret("access_token")
            .ok_or_else(|| permanent("the access token is missing"))?;
        let mut answer = send::request(
            &self.reach,
            reqwest::Method::PUT,
            url,
            send::Body::Json(payload.body.to_string()),
            &[("authorization", format!("Bearer {token}"))],
        )
        .await?;
        let reply = answer.json();
        if answer.status == 429 && answer.retry_after.is_none() {
            // Older homeservers give the wait only in the body, in milliseconds.
            answer.retry_after = reply
                .get("retry_after_ms")
                .and_then(Value::as_u64)
                .map(|ms| ms.div_ceil(1000).to_string());
        }
        let mut sent = answer.classify()?;
        sent.provider_ref = reply
            .get("event_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::valid_room;

    #[test]
    fn rooms_are_ids_not_aliases() {
        assert!(valid_room("!abcdef:example.test"));
        assert!(!valid_room("#ops:example.test"));
        assert!(!valid_room("!nohost"));
        assert!(!valid_room("!a b:example.test"));
    }
}
