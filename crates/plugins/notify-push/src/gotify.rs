//! `gotify`: an application on a Gotify server (decision 6). `POST /message` with the app token in
//! `X-Gotify-Key`: the title, the text as markdown (every value escaped, so none formats or links),
//! a priority by severity (critical 8, warning 5, info and success 2) and the console link as the
//! notification's click URL.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Value, json};

use crate::send::{self, Reach};

/// Kept well under what Gotify's clients show.
const MESSAGE_MAX: usize = 4000;
const TITLE_MAX: usize = 250;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Gotify {
    pub(crate) reach: Reach,
}

/// A severity's priority (0 silent … 10 most urgent).
pub(crate) const fn priority(severity: Severity) -> u8 {
    match severity {
        Severity::Critical => 8,
        Severity::Warning => 5,
        Severity::Info | Severity::Success => 2,
    }
}

/// `text` with markdown's special characters escaped, so a value never formats or links.
pub(crate) fn markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '(' | ')' | '<' | '>' | '#' | '!'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A link as markdown: its label escaped, its URL with the characters that would end it encoded.
fn link(label: &str, url: &str) -> String {
    let url = url
        .replace(' ', "%20")
        .replace('(', "%28")
        .replace(')', "%29");
    format!("[{}]({url})", markdown(label))
}

fn message(notice: &Notice, cx: &RenderCx) -> String {
    let mut lines = Vec::new();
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
    if !notice.links.is_empty() {
        let anchors: Vec<String> = notice
            .links
            .iter()
            .map(|l| link(&l.label, &l.url))
            .collect();
        lines.push(anchors.join(" · "));
    }
    lines.push(format!("_{}_", markdown(&send::footer(notice, cx))));
    // Two spaces end a markdown line without a paragraph.
    render::truncate(&lines.join("  \n"), MESSAGE_MAX)
}

/// The extras: markdown display, and the click URL when there is one.
fn extras(click: Option<&str>) -> Value {
    let mut extras = json!({ "client::display": { "contentType": "text/markdown" } });
    if let Some(url) = click {
        extras["client::notification"] = json!({ "click": { "url": url } });
    }
    extras
}

/// An app token: 15 of `[A-Za-z0-9._-]` (Gotify's own), allowing longer ones.
fn valid_token(token: &str) -> bool {
    (8..=128).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[async_trait]
impl NotifyChannel for Gotify {
    fn kind(&self) -> &'static str {
        "gotify"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "server": { "type": "string", "format": "uri", "maxLength": 2048, "description": "The Gotify server's URL." },
                "token": { "type": "string", "maxLength": 128, "description": "The application's token (a secret)." }
            },
            "required": ["server", "token"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["token"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        send::server(&self.reach, config)?;
        if !config.secret("token").is_some_and(valid_token) {
            return Err("the application token is missing or malformed".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "title": render::truncate(&notice.title, TITLE_MAX),
                "message": message(notice, cx),
                "priority": priority(notice.severity),
                "extras": extras(notice.links.first().map(|l| l.url.as_str())),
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
                    Some(l) => format!("**{}** {}", n.severity.as_str(), link(&n.title, &l.url)),
                    None => format!("**{}** {title}", n.severity.as_str()),
                }
            })
            .collect();
        if notices.len() > send::DIGEST_LINES {
            lines.push(format!("and {} more", notices.len() - send::DIGEST_LINES));
        }
        let all = format!("{}/notifications", cx.console_url);
        Payload {
            body: json!({
                "title": send::digest_title(notices.len(), cx),
                "message": render::truncate(&lines.join("  \n"), MESSAGE_MAX),
                "priority": priority(send::worst(notices)),
                "extras": extras(Some(&all)),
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
        let server = send::server(&self.reach, config).map_err(|e| permanent(&e))?;
        let token = config
            .secret("token")
            .filter(|t| valid_token(t))
            .ok_or_else(|| permanent("the application token is malformed"))?;
        let url = send::join(server, &["message"])?;
        send::request(
            &self.reach,
            url,
            send::Body::Json(payload.body.to_string()),
            &[("x-gotify-key", token.to_owned())],
        )
        .await?
        .classify(Some("/id"))
    }
}

#[cfg(test)]
mod tests {
    use super::{link, markdown, valid_token};

    #[test]
    fn values_never_format_and_links_stay_whole() {
        assert_eq!(markdown("*a* [b](c)"), "\\*a\\* \\[b\\]\\(c\\)");
        assert_eq!(
            link("Open (web)", "https://x.test/a (b)"),
            "[Open \\(web\\)](https://x.test/a%20%28b%29)"
        );
        assert!(valid_token("AbCdEf.GhIjKlMn"));
        assert!(!valid_token("short"));
        assert!(!valid_token("has space in it"));
    }
}
