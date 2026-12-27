//! Sending a rendered body to a chat service (spec 038 / H17 decision 4): through
//! `ever_one_outbound::public` (https, public addresses only, no redirects, no proxy, 10 s, a body
//! of at most 64 KiB), and the answer mapped the way every provider maps it
//! (`notify::http::classify`).

use std::time::Duration;

use ever_one_notify_api::{NotifyError, PrivateHosts, Sent, Severity, http};
use ever_one_outbound::public::{self, Cidr};
use serde_json::Value;

/// How long one send may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// The largest body a provider sends.
pub(crate) const BODY_MAX: usize = 64 * 1024;

/// Which addresses a channel may reach.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reach {
    /// The installation answers on loopback: `http://localhost` destinations are allowed.
    pub(crate) loopback: bool,
    /// Every private address may be reached (a loopback installation, or a test).
    pub(crate) open: bool,
    /// The operator's private ranges (`notifications.private_hosts`, decision 4), read on every
    /// check so a change at the `notifications` plugin's start is seen.
    pub(crate) hosts: PrivateHosts,
}

impl Reach {
    /// The operator's ranges, parsed (`notifications` refuses a malformed one when it starts).
    fn ranges(&self) -> Vec<Cidr> {
        self.hosts
            .get()
            .iter()
            .filter_map(|h| h.parse().ok())
            .collect()
    }

    /// Checks a destination URL's shape (`ever_one_outbound::public::check_url`): `https` on a
    /// public address, or an address inside the operator's ranges.
    ///
    /// # Errors
    /// What is wrong, for the person.
    pub(crate) fn check(&self, raw: &str) -> Result<url::Url, String> {
        if self.open {
            public::check_url(raw, self.loopback, true)
        } else {
            public::check_url_allowing(raw, self.loopback, &self.ranges())
        }
        .map_err(|e| e.to_string())
    }

    /// A client whose resolver admits public addresses and the operator's ranges.
    fn client(&self) -> Result<reqwest::Client, reqwest::Error> {
        if self.open {
            public::client(true, TIMEOUT)
        } else {
            public::client_allowing(&self.ranges(), TIMEOUT)
        }
    }
}

/// The destination secret `field` of a configuration, checked.
///
/// # Errors
/// What is missing or wrong, for the person.
pub(crate) fn destination(
    reach: &Reach,
    config: &ever_one_notify_api::ResolvedConfig,
    field: &str,
) -> Result<url::Url, String> {
    let raw = config
        .secret(field)
        .ok_or_else(|| format!("the {} is missing", field.replace('_', " ")))?;
    reach.check(raw)
}

/// A request's body.
pub(crate) enum Body {
    /// JSON.
    Json(String),
    /// `application/x-www-form-urlencoded`.
    Form(String),
}

/// What a service answered.
#[derive(Debug)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) retry_after: Option<String>,
    /// The first 16 KiB of the body (empty when it could not be read).
    pub(crate) body: Vec<u8>,
}

impl Answer {
    /// The body as JSON (`Null` when it is not).
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The answer mapped the way every provider maps a status.
    ///
    /// # Errors
    /// [`NotifyError`].
    pub(crate) fn classify(&self) -> Result<Sent, NotifyError> {
        http::classify(self.status, self.retry_after.as_deref())?;
        Ok(Sent {
            status: Some(self.status),
            provider_ref: None,
        })
    }
}

/// Sends `body` with `method` to `url`, with `headers` (whose values may be credentials: they never
/// reach an error), and returns the answer. A redirect is refused.
///
/// # Errors
/// [`NotifyError`] when nothing was answered, the body is too large, or the answer redirects.
pub(crate) async fn request(
    reach: &Reach,
    method: reqwest::Method,
    url: url::Url,
    body: Body,
    headers: &[(&str, String)],
) -> Result<Answer, NotifyError> {
    let (content_type, body) = match body {
        Body::Json(body) => ("application/json", body),
        Body::Form(body) => ("application/x-www-form-urlencoded", body),
    };
    if body.len() > BODY_MAX {
        return Err(NotifyError::Permanent(format!(
            "the message is {} bytes, over the {BODY_MAX}-byte limit",
            body.len()
        )));
    }
    let client = reach.client().map_err(|e| NotifyError::Transient {
        reason: format!("client: {e}"),
        retry_after: None,
    })?;
    let mut request = client
        .request(method, url)
        .header("content-type", content_type)
        .header("user-agent", "Ever-One-Notifications/1");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let response = request
        .body(body)
        .send()
        .await
        .map_err(|e| NotifyError::Transient {
            reason: public::reason(&e).to_string(),
            retry_after: None,
        })?;
    if response.status().is_redirection() {
        return Err(NotifyError::Permanent(
            "the destination answered with a redirect".into(),
        ));
    }
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = ever_one_outbound::public::read_capped(response, ANSWER_MAX)
        .await
        .unwrap_or_default();
    Ok(Answer {
        status,
        retry_after,
        body,
    })
}

/// How much of an answer is read.
const ANSWER_MAX: usize = 16 * 1024;

/// Sends `body` as JSON with `method` to `url` and maps the answer by its status.
///
/// # Errors
/// [`NotifyError`].
pub(crate) async fn json(
    reach: &Reach,
    method: reqwest::Method,
    url: url::Url,
    body: &Value,
    headers: &[(&str, String)],
) -> Result<Sent, NotifyError> {
    request(reach, method, url, Body::Json(body.to_string()), headers)
        .await?
        .classify()
}

/// A severity's colour, as `#rrggbb`.
#[must_use]
pub(crate) const fn colour(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "#d92d20",
        Severity::Warning => "#f79009",
        Severity::Success => "#12b76a",
        Severity::Info => "#2e90fa",
    }
}

/// A severity's colour as a number (Discord).
#[must_use]
pub(crate) const fn colour_number(severity: Severity) -> u32 {
    match severity {
        Severity::Critical => 0x00d9_2d20,
        Severity::Warning => 0x00f7_9009,
        Severity::Success => 0x0012_b76a,
        Severity::Info => 0x002e_90fa,
    }
}

/// The most severe of `notices`' severities (a digest's colour).
#[must_use]
pub(crate) fn worst(notices: &[ever_one_notify_api::Notice]) -> Severity {
    let rank = |s: Severity| match s {
        Severity::Critical => 3,
        Severity::Warning => 2,
        Severity::Info => 1,
        Severity::Success => 0,
    };
    notices
        .iter()
        .map(|n| n.severity)
        .max_by_key(|s| rank(*s))
        .unwrap_or(Severity::Info)
}

/// `text` with markdown's special characters escaped (Mattermost, Rocket.Chat, Discord, Teams), and
/// `@` followed by a zero-width space, so a value never becomes a mention.
#[must_use]
pub(crate) fn markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' | '*' | '_' | '~' | '`' | '|' | '[' | ']' | '(' | ')' | '<' | '>' | '#' => {
                out.push('\\');
                out.push(c);
            }
            '@' => out.push_str("@\u{200b}"),
            _ => out.push(c),
        }
    }
    out
}

/// `text` with `@` followed by a zero-width space, so a plain-text part cannot mention.
#[must_use]
pub(crate) fn quiet(text: &str) -> String {
    text.replace('@', "@\u{200b}")
}

/// The line under a notice: the instance, the category and when it happened.
#[must_use]
pub(crate) fn footer(
    notice: &ever_one_notify_api::Notice,
    cx: &ever_one_notify_api::RenderCx,
) -> String {
    let when = notice
        .occurred_at
        .format(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default();
    format!("{} · {} · {when}", cx.instance_name, notice.category)
}

/// How many notices a digest lists before "and N more".
pub(crate) const DIGEST_LINES: usize = 20;

/// A digest's heading.
#[must_use]
pub(crate) fn digest_title(count: usize, cx: &ever_one_notify_api::RenderCx) -> String {
    if count == 1 {
        format!("1 notification from {}", cx.instance_name)
    } else {
        format!("{count} notifications from {}", cx.instance_name)
    }
}

/// A digest as plain text, one notice per line.
#[must_use]
pub(crate) fn digest_text(
    notices: &[ever_one_notify_api::Notice],
    cx: &ever_one_notify_api::RenderCx,
) -> String {
    let mut out = digest_title(notices.len(), cx);
    for notice in notices.iter().take(DIGEST_LINES) {
        out.push_str("\n[");
        out.push_str(notice.severity.as_str());
        out.push_str("] ");
        out.push_str(&notice.title);
    }
    if notices.len() > DIGEST_LINES {
        out.push_str("\nand ");
        out.push_str(&(notices.len() - DIGEST_LINES).to_string());
        out.push_str(" more");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Reach, markdown};

    #[test]
    fn destinations_are_public_https_unless_the_installation_is_local() {
        let public = Reach::default();
        assert!(public.check("https://hooks.example.test/T1/B2/x").is_ok());
        assert!(public.check("http://hooks.example.test/x").is_err());
        assert!(
            public
                .check("https://user:pass@hooks.example.test/x")
                .is_err()
        );
        assert!(public.check("https://10.0.0.5/hooks/x").is_err());
        assert!(public.check("https://127.0.0.1/hooks/x").is_err());
        assert!(public.check("not a url").is_err());
        let local = Reach {
            loopback: true,
            open: true,
            ..Reach::default()
        };
        assert!(local.check("http://127.0.0.1:8065/hooks/x").is_ok());
        let lan = Reach::default();
        assert!(lan.hosts.set(vec!["10.0.0.0/24".into()]).is_ok());
        assert!(lan.check("http://10.0.0.5:8065/hooks/x").is_ok());
        assert!(lan.check("https://10.0.1.5/hooks/x").is_err());
    }

    #[test]
    fn markdown_values_never_format_or_mention() {
        assert_eq!(markdown("a*b_[x](y)"), "a\\*b\\_\\[x\\]\\(y\\)");
        assert_eq!(markdown("@here"), "@\u{200b}here");
    }
}
