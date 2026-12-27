//! Sending an event to a paging service (spec 038 / H17 decision 4): through
//! `ever_one_outbound::public` (https, public addresses only, no redirects, no proxy, 10 s, a body
//! of at most 64 KiB), and the answer mapped the way every provider maps it
//! (`notify::http::classify`). A self-hosted server on the LAN is reached when the operator lists
//! its range in `notifications.private_hosts`.

use std::time::Duration;

use ever_one_notify_api::{NotifyError, PrivateHosts, Sent, http};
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

/// Sends the JSON `body` to `url` and returns the answer. A redirect is refused.
///
/// # Errors
/// [`NotifyError`] when nothing was answered, the body is too large, or the answer redirects.
pub(crate) async fn request(
    reach: &Reach,
    url: url::Url,
    body: String,
) -> Result<Answer, NotifyError> {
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
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .header("user-agent", "Ever-One-Notifications/1")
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
