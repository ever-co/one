//! `pushover`: a message to a Pushover user or group (decision 6). A form `POST` to
//! `/1/messages.json` with the application token and the user key (both secrets): the title, the
//! text (plain, not HTML), a priority by severity, the console link as the supplementary URL and
//! the event's time. A critical notice is an emergency: Pushover repeats it every 60 s for an hour
//! until it is acknowledged. A warning is high priority, an info normal and a success quiet.
//! `sound` and `device` are the person's choice; `api_url` points at another server speaking the
//! same API.

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, Severity, render,
};
use serde_json::{Map, Value, json};

use crate::send::{self, Reach};

/// The public API.
const API_URL: &str = "https://api.pushover.net";

/// Pushover's limits on a message, a title, a URL and its title.
const MESSAGE_MAX: usize = 1024;
const TITLE_MAX: usize = 250;
const URL_MAX: usize = 512;
const URL_TITLE_MAX: usize = 100;

/// An emergency is repeated every 60 s for an hour (spec §3.2).
const EMERGENCY_RETRY_S: u32 = 60;
const EMERGENCY_EXPIRE_S: u32 = 3600;

/// The channel.
#[derive(Debug, Clone)]
pub(crate) struct Pushover {
    pub(crate) reach: Reach,
}

/// A severity's priority (-2 lowest … 2 emergency).
pub(crate) const fn priority(severity: Severity) -> i8 {
    match severity {
        Severity::Critical => 2,
        Severity::Warning => 1,
        Severity::Info => 0,
        Severity::Success => -1,
    }
}

/// A user, group or application key: 30 letters and digits.
fn valid_key(key: &str) -> bool {
    key.len() == 30 && key.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// A sound's or a device's name.
fn valid_name(name: &str, max: usize) -> bool {
    (1..=max).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The fields of one message, without the credentials.
fn fields(
    title: &str,
    message: &str,
    severity: Severity,
    link: Option<(&str, &str)>,
    at: Option<i64>,
) -> Value {
    let mut out = Map::new();
    out.insert("title".into(), render::truncate(title, TITLE_MAX).into());
    out.insert(
        "message".into(),
        render::truncate(message, MESSAGE_MAX).into(),
    );
    out.insert("priority".into(), priority(severity).into());
    if severity == Severity::Critical {
        out.insert("retry".into(), EMERGENCY_RETRY_S.into());
        out.insert("expire".into(), EMERGENCY_EXPIRE_S.into());
    }
    if let Some((label, url)) = link.filter(|(_, url)| url.len() <= URL_MAX) {
        out.insert("url".into(), url.into());
        out.insert(
            "url_title".into(),
            render::truncate(label, URL_TITLE_MAX).into(),
        );
    }
    if let Some(at) = at {
        out.insert("timestamp".into(), at.into());
    }
    Value::Object(out)
}

#[async_trait]
impl NotifyChannel for Pushover {
    fn kind(&self) -> &'static str {
        "pushover"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "user_key": { "type": "string", "minLength": 30, "maxLength": 30, "description": "The user's or the group's key (a secret)." },
                "app_token": { "type": "string", "minLength": 30, "maxLength": 30, "description": "The application's API token (a secret)." },
                "sound": { "type": "string", "maxLength": 32, "description": "A sound's name." },
                "device": { "type": "string", "maxLength": 25, "description": "Only this device of the user's." },
                "api_url": { "type": "string", "format": "uri", "maxLength": 2048, "description": "Another server speaking the same API." }
            },
            "required": ["user_key", "app_token"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["user_key", "app_token"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        if !config.secret("user_key").is_some_and(valid_key) {
            return Err("the user key is missing, or is not 30 letters and digits".into());
        }
        if !config.secret("app_token").is_some_and(valid_key) {
            return Err("the application token is missing, or is not 30 letters and digits".into());
        }
        if config.text("sound").is_some_and(|s| !valid_name(s, 32)) {
            return Err("the sound is not a sound's name".into());
        }
        if config.text("device").is_some_and(|d| !valid_name(d, 25)) {
            return Err("the device is not a device's name".into());
        }
        self.reach
            .check(config.text("api_url").unwrap_or(API_URL))
            .map(|_| ())
    }

    fn render(&self, notice: &Notice, cx: &RenderCx) -> Payload {
        let link = notice
            .links
            .first()
            .map(|l| (l.label.as_str(), l.url.as_str()));
        Payload {
            body: fields(
                &notice.title,
                &send::lines(notice, cx),
                notice.severity,
                link,
                Some(notice.occurred_at.unix_timestamp()),
            ),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], cx: &RenderCx) -> Payload {
        let all = format!("{}/notifications", cx.console_url);
        Payload {
            body: fields(
                &send::digest_title(notices.len(), cx),
                &send::digest_lines(notices),
                send::worst(notices),
                Some(("See them all", &all)),
                None,
            ),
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
        let (Some(user), Some(token)) = (
            config.secret("user_key").filter(|k| valid_key(k)),
            config.secret("app_token").filter(|k| valid_key(k)),
        ) else {
            return Err(permanent(
                "the user key or the application token is malformed",
            ));
        };
        let base = self
            .reach
            .check(config.text("api_url").unwrap_or(API_URL))
            .map_err(|e| permanent(&e))?;
        let url = send::join(base, &["1", "messages.json"])?;
        // Built before the send: the serializer is not `Send`, so it must not live across it.
        let form = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("token", token).append_pair("user", user);
            if let Some(object) = payload.body.as_object() {
                for (key, value) in object {
                    let value = match value {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    form.append_pair(key, &value);
                }
            }
            for key in ["sound", "device"] {
                if let Some(value) = config.text(key) {
                    form.append_pair(key, value);
                }
            }
            form.finish()
        };
        let answer = send::request(&self.reach, url, send::Body::Form(form), &[]).await?;
        // A key Pushover does not know is a 400 naming it: the channel's credentials are wrong.
        let reply = answer.json();
        if answer.status == 400
            && ["user", "token"]
                .iter()
                .any(|k| reply.get(*k).and_then(Value::as_str) == Some("invalid"))
        {
            return Err(NotifyError::Unauthorized);
        }
        let mut sent = answer.classify(Some("/request"))?;
        if let Some(receipt) = reply.get("receipt").and_then(Value::as_str) {
            sent.provider_ref = Some(receipt.to_owned());
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::{valid_key, valid_name};

    #[test]
    fn keys_and_names_have_their_shapes() {
        assert!(valid_key("abcdefghijklmnopqrstuvwxyz0123"));
        assert!(!valid_key("abcdefghijklmnopqrstuvwxyz012"));
        assert!(!valid_key("abcdefghijklmnopqrstuvwxyz012!"));
        assert!(valid_name("cosmic", 32));
        assert!(valid_name("my-phone_2", 25));
        assert!(!valid_name("a b", 25));
    }
}
