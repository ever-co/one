//! Sending a rendered body to a push service (spec 038 / H17 decision 4): through
//! `ever_one_outbound::public` (https, public addresses only, no redirects, no proxy, 10 s, a body
//! of at most 64 KiB), and the answer mapped the way every provider maps it
//! (`notify::http::classify`). A self-hosted server on the LAN is reached when the operator lists
//! its range in `notifications.private_hosts`.

use std::time::Duration;

use base64::Engine as _;
use ever_one_notify_api::{
    Notice, NotifyError, PrivateHosts, RenderCx, ResolvedConfig, Sent, Severity, http,
};
use ever_one_outbound::public::{self, Cidr};
use serde_json::Value;

/// How long one send may take.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

/// The largest body a provider sends.
pub(crate) const BODY_MAX: usize = 64 * 1024;

/// How much of an answer is read.
const ANSWER_MAX: usize = 16 * 1024;

/// Which addresses a channel may reach.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reach {
    /// The installation answers on loopback: `http://localhost` destinations are allowed.
    pub(crate) loopback: bool,
    /// Every private address may be reached (a loopback installation, or a test).
    pub(crate) open: bool,
    /// The operator's private ranges (`notifications.private_hosts`), read on every check.
    pub(crate) hosts: PrivateHosts,
}

impl Reach {
    fn ranges(&self) -> Vec<Cidr> {
        self.hosts
            .get()
            .iter()
            .filter_map(|h| h.parse().ok())
            .collect()
    }

    /// Checks a destination URL's shape: `https` on a public address, or an address inside the
    /// operator's ranges.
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

    fn client(&self) -> Result<reqwest::Client, reqwest::Error> {
        if self.open {
            public::client(true, TIMEOUT)
        } else {
            public::client_allowing(&self.ranges(), TIMEOUT)
        }
    }
}

/// A configuration's `server` URL, checked.
///
/// # Errors
/// What is missing or wrong, for the person.
pub(crate) fn server(reach: &Reach, config: &ResolvedConfig) -> Result<url::Url, String> {
    let raw = config
        .text("server")
        .ok_or_else(|| "the server URL is missing".to_owned())?;
    reach.check(raw)
}

/// `url` with `segments` appended to its path.
///
/// # Errors
/// A URL that cannot take a path.
pub(crate) fn join(mut url: url::Url, segments: &[&str]) -> Result<url::Url, NotifyError> {
    url.path_segments_mut()
        .map_err(|()| NotifyError::Permanent("the server URL cannot take a path".into()))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// `Authorization: Basic …` for `user` and `password`.
pub(crate) fn basic(user: &str, password: &str) -> String {
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    format!("Basic {pair}")
}

/// The optional basic credentials of a configuration (`username` and `password`, both or none).
///
/// # Errors
/// Only one of them is set.
pub(crate) fn basic_of(config: &ResolvedConfig) -> Result<Option<String>, String> {
    match (config.secret("username"), config.secret("password")) {
        (Some(user), Some(password)) if !user.is_empty() => Ok(Some(basic(user, password))),
        (None, None) => Ok(None),
        _ => Err("a user name needs its password, and a password its user name".into()),
    }
}

/// A request's body.
pub(crate) enum Body {
    /// JSON.
    Json(String),
    /// `application/x-www-form-urlencoded`.
    Form(String),
    /// `application/octet-stream` (an encrypted Web Push message).
    Bytes(Vec<u8>),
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

    /// The answer mapped the way every provider maps a status, with `provider_ref` the id the
    /// service gave at `pointer` in its JSON answer.
    ///
    /// # Errors
    /// [`NotifyError`].
    pub(crate) fn classify(&self, pointer: Option<&str>) -> Result<Sent, NotifyError> {
        http::classify(self.status, self.retry_after.as_deref())?;
        let reply = self.json();
        let provider_ref = pointer
            .and_then(|p| reply.pointer(p))
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            });
        Ok(Sent {
            status: Some(self.status),
            provider_ref,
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
    url: url::Url,
    body: Body,
    headers: &[(&str, String)],
) -> Result<Answer, NotifyError> {
    let (content_type, body) = match body {
        Body::Json(body) => ("application/json", body.into_bytes()),
        Body::Form(body) => ("application/x-www-form-urlencoded", body.into_bytes()),
        Body::Bytes(body) => ("application/octet-stream", body),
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
        .post(url)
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
    let body = public::read_capped(response, ANSWER_MAX)
        .await
        .unwrap_or_default();
    Ok(Answer {
        status,
        retry_after,
        body,
    })
}

/// The most severe of `notices`' severities (a digest's priority).
#[must_use]
pub(crate) fn worst(notices: &[Notice]) -> Severity {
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

/// The line under a notice: the instance, the category and when it happened.
#[must_use]
pub(crate) fn footer(notice: &Notice, cx: &RenderCx) -> String {
    let when = notice
        .occurred_at
        .format(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))
        .unwrap_or_default();
    format!("{} · {} · {when}", cx.instance_name, notice.category)
}

/// A notice's text under its title: the summary, the fields and the footer, one per line.
#[must_use]
pub(crate) fn lines(notice: &Notice, cx: &RenderCx) -> String {
    let mut out = Vec::new();
    if !notice.summary.is_empty() {
        out.push(notice.summary.clone());
    }
    for field in &notice.fields {
        out.push(format!("{}: {}", field.label, field.value));
    }
    out.push(footer(notice, cx));
    out.join("\n")
}

/// How many notices a digest lists before "and N more".
pub(crate) const DIGEST_LINES: usize = 20;

/// A digest's heading.
#[must_use]
pub(crate) fn digest_title(count: usize, cx: &RenderCx) -> String {
    if count == 1 {
        format!("1 notification from {}", cx.instance_name)
    } else {
        format!("{count} notifications from {}", cx.instance_name)
    }
}

/// A digest's lines under its heading, one notice per line.
#[must_use]
pub(crate) fn digest_lines(notices: &[Notice]) -> String {
    let mut out: Vec<String> = notices
        .iter()
        .take(DIGEST_LINES)
        .map(|n| format!("[{}] {}", n.severity.as_str(), n.title))
        .collect();
    if notices.len() > DIGEST_LINES {
        out.push(format!("and {} more", notices.len() - DIGEST_LINES));
    }
    out.join("\n")
}

/// A digest as plain text: its heading and its lines.
#[must_use]
pub(crate) fn digest_text(notices: &[Notice], cx: &RenderCx) -> String {
    format!(
        "{}\n{}",
        digest_title(notices.len(), cx),
        digest_lines(notices)
    )
}

#[cfg(test)]
mod tests {
    use ever_one_notify_api::ResolvedConfig;

    use super::{Reach, basic, basic_of};

    #[test]
    fn destinations_are_public_https_unless_the_installation_is_local() {
        let public = Reach::default();
        assert!(public.check("https://push.example.test").is_ok());
        assert!(public.check("http://push.example.test").is_err());
        assert!(public.check("https://user:pass@push.example.test").is_err());
        assert!(public.check("https://192.168.1.5").is_err());
        let lan = Reach::default();
        assert!(lan.hosts.set(vec!["192.168.1.0/24".into()]).is_ok());
        assert!(lan.check("http://192.168.1.5:8080").is_ok());
        assert!(lan.check("http://192.168.2.5:8080").is_err());
    }

    #[test]
    fn basic_credentials_come_in_pairs() {
        let with = |pairs: &[(&str, &str)]| ResolvedConfig {
            config: serde_json::Value::Null,
            secrets: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        };
        assert_eq!(basic_of(&with(&[])), Ok(None));
        assert_eq!(
            basic_of(&with(&[("username", "ops"), ("password", "pw")])),
            Ok(Some(basic("ops", "pw")))
        );
        assert!(basic_of(&with(&[("username", "ops")])).is_err());
        assert!(basic_of(&with(&[("password", "pw")])).is_err());
        assert_eq!(basic("a", "b"), "Basic YTpi");
    }
}
