//! `lark`: a custom bot's webhook (decision 6). An interactive card (a header in the severity's
//! colour, the summary, the fields, link buttons, a note), with values as `plain_text` so none can
//! mention or format. With a signing secret, every send carries `timestamp` and `sign`
//! (base64 of HMAC-SHA256 keyed with `"{timestamp}\n{secret}"` over nothing). The service answers
//! `200` with a `code` that says whether it took the message.

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use ring::hmac;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::send::{self, Reach};

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Lark {
    pub(crate) reach: Reach,
}

/// The header template a severity takes.
const fn template(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "red",
        Severity::Warning => "orange",
        Severity::Success => "green",
        Severity::Info => "blue",
    }
}

fn plain(text: &str) -> Value {
    json!({ "tag": "plain_text", "content": text })
}

/// The signature of a send at `timestamp` (seconds).
pub(crate) fn sign(secret: &str, timestamp: i64) -> String {
    let key = hmac::Key::new(
        hmac::HMAC_SHA256,
        format!("{timestamp}\n{secret}").as_bytes(),
    );
    base64::engine::general_purpose::STANDARD.encode(hmac::sign(&key, b"").as_ref())
}

fn card(title: &str, severity: Severity, elements: &[Value]) -> Value {
    json!({
        "msg_type": "interactive",
        "card": {
            "config": { "wide_screen_mode": true },
            "header": { "title": plain(&render::truncate(title, 200)), "template": template(severity) },
            "elements": elements,
        },
    })
}

/// What a `code` other than `0` means.
fn refused(code: i64, message: &str) -> NotifyError {
    match code {
        // The signature or the timestamp does not match.
        19021 => NotifyError::Unauthorized,
        // The webhook's token is no longer valid (the bot was removed).
        19001 => NotifyError::Gone,
        // Sent too often.
        11232 => NotifyError::Transient {
            reason: format!("rate limited ({code})"),
            retry_after: None,
        },
        _ => NotifyError::Permanent(format!(
            "refused: {code} {}",
            render::truncate(message, 120)
        )),
    }
}

#[async_trait]
impl NotifyChannel for Lark {
    fn kind(&self) -> &'static str {
        "lark"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The bot's webhook URL (a secret: it is the credential)."
                },
                "secret": { "type": "string", "maxLength": 256, "description": "The bot's signing secret, when signature verification is on." }
            },
            "required": ["url"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["url", "secret"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::destination(&self.reach, config, "url")?;
        if config.secret("secret").is_some_and(str::is_empty) {
            return Err("the signing secret is empty".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let mut elements = Vec::new();
        if !notice.summary.is_empty() {
            elements.push(json!({ "tag": "div", "text": plain(&notice.summary) }));
        }
        if !notice.fields.is_empty() {
            let fields: Vec<Value> = notice
                .fields
                .iter()
                .map(|f| json!({ "is_short": true, "text": plain(&format!("{}\n{}", f.label, f.value)) }))
                .collect();
            elements.push(json!({ "tag": "div", "fields": fields }));
        }
        if !notice.links.is_empty() {
            let actions: Vec<Value> = notice
                .links
                .iter()
                .map(|l| json!({ "tag": "button", "text": plain(&l.label), "url": l.url, "type": "default" }))
                .collect();
            elements.push(json!({ "tag": "action", "actions": actions }));
        }
        elements.push(json!({ "tag": "note", "elements": [plain(&send::footer(notice, cx))] }));
        Payload {
            body: card(&notice.title, notice.severity, &elements),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let text = send::digest_text(notices, cx);
        let lines = text.split_once('\n').map_or("", |(_, rest)| rest);
        Payload {
            body: card(
                &send::digest_title(notices.len(), cx),
                send::worst(notices),
                &[json!({ "tag": "div", "text": plain(lines) })],
            ),
            text,
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        _idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let url = send::destination(&self.reach, config, "url").map_err(NotifyError::Permanent)?;
        let mut body = payload.body.clone();
        if let Some(secret) = config.secret("secret") {
            let now = OffsetDateTime::now_utc().unix_timestamp();
            body["timestamp"] = now.to_string().into();
            body["sign"] = sign(secret, now).into();
        }
        let answer = send::request(
            &self.reach,
            reqwest::Method::POST,
            url,
            send::Body::Json(body.to_string()),
            &[],
        )
        .await?;
        let sent = answer.classify()?;
        let reply = answer.json();
        match reply
            .get("code")
            .or_else(|| reply.get("StatusCode"))
            .and_then(Value::as_i64)
        {
            Some(0) | None => Ok(sent),
            Some(code) => Err(refused(
                code,
                reply.get("msg").and_then(Value::as_str).unwrap_or_default(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sign;

    #[test]
    fn the_signature_is_the_documented_hmac() {
        // The documented construction, computed independently: HMAC-SHA256 keyed with
        // "1700000000\nsecret" over the empty message, base64.
        assert_eq!(
            sign("secret", 1_700_000_000),
            "fiWS2+gh28DOydAv7hzONH/mDn9+b1Y4Y5ivXWXy8vA="
        );
        assert_ne!(sign("secret", 1_700_000_001), sign("secret", 1_700_000_000));
    }
}
