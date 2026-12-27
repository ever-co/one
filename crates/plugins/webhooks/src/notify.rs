//! The `webhook` notification channel (spec 038 / H17 decision 6): a notice as JSON
//! `ever.notice.v1`, signed the Standard Webhooks way with the channel's own `whsec_` secret, sent
//! to an `https` URL that resolves only to public addresses (this plugin's checks, decision 4).
//! The notification's delivery log and retries are the `notifications` plugin's.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_notify_api::{
    Notice, NotifyChannel, NotifyError, Payload, RenderCx, ResolvedConfig, Sent, http, render,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::{check_resolution, check_url, pinned, sign};

/// The notice schema's name, in every body's `type`.
pub(crate) const NOTICE_TYPE: &str = "ever.notice.v1";

/// Header names a channel may not set: the signature's and the transport's.
const RESERVED: [&str; 6] = [
    "content-type",
    "content-length",
    "host",
    "webhook-id",
    "webhook-timestamp",
    "webhook-signature",
];

/// The channel.
#[derive(Clone)]
pub(crate) struct WebhookChannel {
    /// The installation answers on loopback: `http://localhost` endpoints are allowed.
    pub(crate) loopback: bool,
    /// Private addresses are allowed (an operator setting, or a loopback installation).
    pub(crate) open: bool,
}

impl WebhookChannel {
    fn headers(config: &ResolvedConfig) -> Result<BTreeMap<String, String>, String> {
        let Some(raw) = config.secret("headers") else {
            return Ok(BTreeMap::new());
        };
        let headers: BTreeMap<String, String> =
            serde_json::from_str(raw).map_err(|_| "headers are an object of strings".to_owned())?;
        for name in headers.keys() {
            let lower = name.to_ascii_lowercase();
            if RESERVED.contains(&lower.as_str())
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(format!("`{name}` is not a header a channel may set"));
            }
        }
        Ok(headers)
    }
}

#[async_trait]
impl NotifyChannel for WebhookChannel {
    fn kind(&self) -> &'static str {
        "webhook"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "format": "uri", "maxLength": 2048 },
                "secret": { "type": "string", "description": "A `whsec_` signing secret, shown once." },
                "headers": { "type": "string", "description": "Extra headers, as a JSON object." }
            },
            "required": ["url", "secret"],
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["secret", "headers"]
    }

    fn validate(&self, config: &ResolvedConfig) -> Result<(), String> {
        let url = config.text("url").ok_or("the URL is missing")?;
        check_url(url, self.loopback).map_err(|e| e.to_string())?;
        let secret = config
            .secret("secret")
            .ok_or("the signing secret is missing")?;
        sign::signature(secret, "msg_check", 0, "{}")?;
        Self::headers(config)?;
        Ok(())
    }

    fn render(&self, notice: &Notice, _cx: &RenderCx) -> Payload {
        Payload {
            body: json!({ "type": NOTICE_TYPE, "notice": notice }),
            text: render::to_plain(notice),
        }
    }

    fn render_digest(&self, notices: &[Notice], _cx: &RenderCx) -> Payload {
        Payload {
            body: json!({ "type": NOTICE_TYPE, "digest": notices }),
            text: notices
                .iter()
                .map(|n| n.title.clone())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    async fn send(
        &self,
        payload: &Payload,
        config: &ResolvedConfig,
        idempotency_key: &str,
    ) -> Result<Sent, NotifyError> {
        let permanent = |e: String| NotifyError::Permanent(e);
        let url = check_url(config.text("url").unwrap_or_default(), self.loopback)
            .map_err(|e| permanent(e.to_string()))?;
        let (name, addrs) = check_resolution(self.open, &url).await.map_err(permanent)?;
        let client =
            pinned(&name, &addrs, Duration::from_secs(10)).map_err(|e| NotifyError::Transient {
                reason: format!("client: {e}"),
                retry_after: None,
            })?;
        let secret = config
            .secret("secret")
            .ok_or_else(|| permanent("the signing secret is missing".into()))?;
        let body = payload.body.to_string();
        let ts = OffsetDateTime::now_utc().unix_timestamp();
        let signature = sign::signature(secret, idempotency_key, ts, &body).map_err(permanent)?;
        let mut request = client
            .post(url)
            .header("content-type", "application/json")
            .header("user-agent", "Ever-One-Notifications/1")
            .header("webhook-id", idempotency_key)
            .header("webhook-timestamp", ts.to_string())
            .header("webhook-signature", signature);
        for (name, value) in Self::headers(config).map_err(permanent)? {
            request = request.header(name, value);
        }
        let response = request
            .body(body)
            .send()
            .await
            .map_err(|e| NotifyError::Transient {
                reason: if e.is_timeout() {
                    "timed out".into()
                } else {
                    "could not connect".into()
                },
                retry_after: None,
            })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        http::classify(status, retry_after.as_deref())?;
        Ok(Sent {
            status: Some(status),
            provider_ref: None,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test")]

    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use ever_one_notify_api::conformance::{self, Fixture};
    use ever_one_notify_api::{NotifyChannel, ResolvedConfig};
    use serde_json::json;

    use super::WebhookChannel;

    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    #[derive(Default)]
    struct Shared {
        next: VecDeque<(u16, Option<String>)>,
        received: Vec<(HeaderMap, String)>,
    }

    struct Server {
        url: String,
        shared: Arc<Mutex<Shared>>,
    }

    async fn hook(
        State(shared): State<Arc<Mutex<Shared>>>,
        headers: HeaderMap,
        body: String,
    ) -> impl IntoResponse {
        let mut s = shared.lock().unwrap();
        s.received.push((headers, body));
        let (status, retry) = s.next.pop_front().unwrap_or((200, None));
        let mut out = HeaderMap::new();
        if let Some(r) = retry {
            out.insert("retry-after", r.parse().unwrap());
        }
        (StatusCode::from_u16(status).unwrap(), out)
    }

    async fn server() -> Server {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let app = axum::Router::new()
            .route("/hook", post(hook))
            .with_state(Arc::clone(&shared));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Server {
            url: format!("http://127.0.0.1:{}/hook", addr.port()),
            shared,
        }
    }

    impl Fixture for Server {
        fn config(&self) -> ResolvedConfig {
            ResolvedConfig {
                config: json!({ "url": self.url }),
                secrets: [
                    ("secret".to_owned(), SECRET.to_owned()),
                    ("headers".to_owned(), r#"{"X-Team":"payments"}"#.to_owned()),
                ]
                .into(),
            }
        }
        fn answer_next(&self, status: u16, retry_after: Option<&str>) {
            self.shared
                .lock()
                .unwrap()
                .next
                .push_back((status, retry_after.map(str::to_owned)));
        }
        fn received(&self) -> usize {
            self.shared.lock().unwrap().received.len()
        }
    }

    fn channel() -> WebhookChannel {
        WebhookChannel {
            loopback: true,
            open: true,
        }
    }

    #[tokio::test]
    async fn the_webhook_channel_passes_the_conformance_scenarios_and_signs() {
        let server = server().await;
        conformance::run(&channel(), &server).await.unwrap();
        let (headers, body) = server.shared.lock().unwrap().received[0].clone();
        let id = headers["webhook-id"].to_str().unwrap();
        let ts: i64 = headers["webhook-timestamp"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        // The signature verifies as a stock Standard Webhooks library would check it.
        assert_eq!(
            headers["webhook-signature"].to_str().unwrap(),
            crate::sign::signature(SECRET, id, ts, &body).unwrap()
        );
        assert_eq!(headers["x-team"], "payments");
        let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent["type"], "ever.notice.v1");
        assert_eq!(sent["notice"]["event_type"], "deployment.failed");
    }

    #[test]
    fn a_channel_may_not_set_the_signatures_headers() {
        let config = ResolvedConfig {
            config: json!({ "url": "https://hooks.example.test/x" }),
            secrets: [
                ("secret".to_owned(), SECRET.to_owned()),
                (
                    "headers".to_owned(),
                    r#"{"webhook-signature":"forged"}"#.to_owned(),
                ),
            ]
            .into(),
        };
        let channel = WebhookChannel {
            loopback: false,
            open: false,
        };
        assert!(channel.validate(&config).is_err());
        let plain_http = ResolvedConfig {
            config: json!({ "url": "http://hooks.example.test/x" }),
            secrets: [("secret".to_owned(), SECRET.to_owned())].into(),
        };
        assert!(channel.validate(&plain_http).is_err(), "https only");
    }
}
