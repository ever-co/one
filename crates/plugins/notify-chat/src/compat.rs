//! `mattermost` and `rocketchat`: incoming webhooks that take the Slack-compatible shape
//! (decision 6): a `text` line and one attachment with the colour, title, link, summary, fields and
//! footer. A channel may override the destination channel and the name the message is posted as.
//! Values are escaped for markdown, and `@` cannot mention.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, render,
};
use serde_json::{Map, Value, json};

use crate::send::{self, Reach, markdown, quiet};

/// Which service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavour {
    Mattermost,
    RocketChat,
}

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct SlackCompatible {
    pub(crate) flavour: Flavour,
    pub(crate) reach: Reach,
}

impl SlackCompatible {
    /// The field that names who the message is posted as.
    const fn name_field(&self) -> &'static str {
        match self.flavour {
            Flavour::Mattermost => "username",
            Flavour::RocketChat => "alias",
        }
    }

    /// The overrides a configuration carries, as body fields.
    fn overrides(&self, config: &ResolvedConfig) -> Map<String, Value> {
        let mut out = Map::new();
        if let Some(channel) = config.text("channel").filter(|c| !c.is_empty()) {
            out.insert("channel".into(), channel.into());
        }
        if let Some(name) = config.text("username").filter(|n| !n.is_empty()) {
            out.insert(self.name_field().into(), name.into());
        }
        out
    }

    fn attachment(notice: &Notice, cx: &RenderCx) -> Value {
        let fields: Vec<Value> = notice
            .fields
            .iter()
            .map(|f| json!({ "short": true, "title": f.label, "value": markdown(&f.value) }))
            .collect();
        let mut attachment = json!({
            "fallback": quiet(&render::to_plain(notice)),
            "color": send::colour(notice.severity),
            "title": quiet(&notice.title),
            "text": markdown(&notice.summary),
            "fields": fields,
            "footer": send::footer(notice, cx),
            "ts": notice.occurred_at.unix_timestamp(),
        });
        if let Some(link) = notice.links.first() {
            attachment["title_link"] = link.url.clone().into();
        }
        attachment
    }
}

/// A destination channel: `#name`, `@user` or a bare name, at most 64 characters.
fn valid_channel(channel: &str) -> bool {
    let name = channel
        .strip_prefix('#')
        .or_else(|| channel.strip_prefix('@'))
        .unwrap_or(channel);
    !name.is_empty()
        && channel.chars().count() <= 64
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[async_trait]
impl NotifyChannel for SlackCompatible {
    fn kind(&self) -> &'static str {
        match self.flavour {
            Flavour::Mattermost => "mattermost",
            Flavour::RocketChat => "rocketchat",
        }
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string", "format": "uri", "maxLength": 2048,
                    "description": "The incoming webhook URL (a secret: it is the credential)."
                },
                "channel": { "type": "string", "maxLength": 64, "description": "Post to this channel instead of the webhook's." },
                "username": { "type": "string", "maxLength": 64, "description": "Post as this name." }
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
        if let Some(channel) = config.text("channel").filter(|c| !c.is_empty())
            && !valid_channel(channel)
        {
            return Err(format!("`{channel}` is not a channel name"));
        }
        if config
            .text("username")
            .is_some_and(|n| n.chars().count() > 64 || n.chars().any(char::is_control))
        {
            return Err("the name is too long or has control characters".into());
        }
        Ok(())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        Payload {
            body: json!({
                "text": markdown(&notice.title),
                "attachments": [Self::attachment(notice, cx)],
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
                "text": markdown(&title),
                "attachments": [{
                    "fallback": quiet(&send::digest_text(notices, cx)),
                    "color": send::colour(send::worst(notices)),
                    "title": quiet(&title),
                    "text": lines.join("\n"),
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
        let mut body = payload.body.clone();
        if let Some(object) = body.as_object_mut() {
            object.extend(self.overrides(config));
        }
        send::json(&self.reach, reqwest::Method::POST, url, &body, &[]).await
    }
}

#[cfg(test)]
mod tests {
    use super::valid_channel;

    #[test]
    fn channel_overrides_are_names() {
        assert!(valid_channel("#deploys"));
        assert!(valid_channel("ops-alerts"));
        assert!(valid_channel("@pat"));
        assert!(!valid_channel("#"));
        assert!(!valid_channel("a b"));
        assert!(!valid_channel("<!channel>"));
    }
}
