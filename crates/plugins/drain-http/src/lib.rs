//! The HTTP log drain (spec 037 / H16 decision 11): each batch is one `POST` of
//! NDJSON (one [`DrainRecord`] a line), gzip-compressed unless the drain says not to, and
//! signed like the webhooks plugin's deliveries: `webhook-id` (the batch's first record),
//! `webhook-timestamp`, and `webhook-signature: v1,<base64(HMAC-SHA256(key, "{id}.{ts}.{body}"))>`
//! over the uncompressed body, so any Standard Webhooks library verifies it.
//!
//! `config`: `{ "url": "https://…", "secret": "whsec_…", "gzip": true }`. The secret is sealed
//! by the logs plugin ([`LogDrain::secret_fields`]). The URL is checked as every URL a customer
//! hands us is (`crates/outbound::public`), when the drain is kept and again before each send: a
//! public address only, an address literal included; `ONE_DRAIN_ALLOW_PRIVATE=1` (or the plugin's
//! `allow_private`) lets an operator, or a test, reach a private one, also over `http://`, but
//! never a link-local or cloud metadata address. A URL with credentials (`https://user:token@…`)
//! is refused: the receiver checks the drain's signature instead. A drain kept with them before
//! this check fails each send, and the error says so.
//!
//! A `2xx` answer delivers the batch. A timeout, a refused connection, `408`, `429` or a `5xx`
//! is transient (the caller retries); any other answer is permanent.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::io::Write as _;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain, LogDrains};
use ever_one_plugin_api::{Capability, PluginId};
use ring::hmac;
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("drain-http"),
    name: "HTTP log drain",
    version: "0.1.0",
    description: "Sends a workspace's log lines to an HTTPS endpoint as signed, compressed NDJSON.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["ONE_DRAIN_ALLOW_PRIVATE"],
    storage: &[],
};

/// The secret prefix of a Standard Webhooks secret.
const PREFIX: &str = "whsec_";

/// How long one delivery may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Why a URL with credentials (`https://user:token@…`) is refused, and what to do instead: the
/// receiver authenticates the drain by its signature.
const CREDENTIALS: &str = "url: credentials do not belong in the URL; remove them and have the \
                           receiver check the drain's signature (its secret) instead";

/// The `webhook-signature` value for `body`.
///
/// # Errors
/// When the secret is not a `whsec_` base64 secret.
pub fn signature(secret: &str, id: &str, timestamp: i64, body: &str) -> Result<String, String> {
    let key = STANDARD
        .decode(secret.strip_prefix(PREFIX).unwrap_or(secret))
        .map_err(|e| format!("the secret is not base64: {e}"))?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&key, format!("{id}.{timestamp}.{body}").as_bytes());
    Ok(format!("v1,{}", STANDARD.encode(tag.as_ref())))
}

/// The NDJSON body of `records`.
fn ndjson(records: &[DrainRecord]) -> String {
    let mut body = String::new();
    for r in records {
        body.push_str(&serde_json::to_string(r).unwrap_or_default());
        body.push('\n');
    }
    body
}

fn gzip(body: &str) -> Result<Vec<u8>, DrainError> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(body.as_bytes())
        .and_then(|()| encoder.finish())
        .map_err(|e| DrainError::Transient(format!("compressing: {e}")))
}

/// Whether `status` is worth a retry.
const fn retried(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// The HTTP drain.
#[derive(Debug)]
pub struct HttpDrain {
    client: reqwest::Client,
    allow_private: bool,
}

impl HttpDrain {
    /// A drain whose client reaches public addresses only (unless `allow_private`).
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub fn new(allow_private: bool) -> Result<Self, String> {
        let client =
            ever_one_outbound::public::client(allow_private, TIMEOUT).map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            allow_private,
        })
    }

    /// The drain's endpoint: `https`, or `http` when private addresses are allowed (the drain's
    /// own rule), and then checked as every customer URL is (`public::check_url`: no credentials
    /// or fragment, and no reserved address literal; with `allow_private`, no link-local or
    /// metadata one). A literal is never resolved, so the client's resolver would not see it; a
    /// name is checked when it resolves.
    fn endpoint(&self, raw: &str) -> Result<reqwest::Url, String> {
        let https = || "url is an https:// address".to_owned();
        let url = reqwest::Url::parse(raw).map_err(|_| https())?;
        if !(url.scheme() == "https" || url.scheme() == "http" && self.allow_private) {
            return Err(https());
        }
        // `check_url` refuses credentials too; a drain kept with them before the check fails every
        // send, so its error says what to do.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CREDENTIALS.into());
        }
        // `check_url` takes `http` only to this machine; the scheme is the drain's rule, above.
        let mut checked = url.clone();
        checked.set_scheme("https").map_err(|()| https())?;
        ever_one_outbound::public::check_url(checked.as_str(), false, self.allow_private)
            .map_err(|e| format!("url: {e}"))?;
        Ok(url)
    }

    async fn post(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        let raw = config.get("url").and_then(Value::as_str).unwrap_or("");
        // Again before each send: a drain kept before the check, or kept by another path.
        let url = self.endpoint(raw).map_err(DrainError::Permanent)?;
        let secret = config.get("secret").and_then(Value::as_str).unwrap_or("");
        let body = ndjson(records);
        let id = records
            .first()
            .map_or_else(|| "test".to_owned(), |r| format!("msg_{}", r.id));
        let timestamp = OffsetDateTime::now_utc().unix_timestamp();
        let signed = signature(secret, &id, timestamp, &body).map_err(DrainError::Permanent)?;
        let mut request = self
            .client
            .post(url)
            .header("content-type", "application/x-ndjson")
            .header("webhook-id", &id)
            .header("webhook-timestamp", timestamp.to_string())
            .header("webhook-signature", signed);
        request = if config.get("gzip").and_then(Value::as_bool).unwrap_or(true) {
            request
                .header("content-encoding", "gzip")
                .body(gzip(&body)?)
        } else {
            request.body(body)
        };
        let answer = request.send().await.map_err(|e| {
            DrainError::Transient(format!(
                "the endpoint did not answer ({:?})",
                ever_one_outbound::public::reason(&e)
            ))
        })?;
        let status = answer.status().as_u16();
        if answer.status().is_success() {
            Ok(())
        } else if retried(status) {
            Err(DrainError::Transient(format!(
                "the endpoint answered {status}"
            )))
        } else {
            Err(DrainError::Permanent(format!(
                "the endpoint answered {status}"
            )))
        }
    }
}

#[async_trait]
impl LogDrain for HttpDrain {
    fn kind(&self) -> &'static str {
        "http"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["url", "secret"],
            "properties": {
                "url": { "type": "string", "format": "uri", "pattern": "^https://" },
                "secret": { "type": "string", "pattern": "^whsec_", "writeOnly": true },
                "gzip": { "type": "boolean", "default": true }
            },
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["secret"]
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        let Some(object) = config.as_object() else {
            return Err("the config is an object".into());
        };
        if let Some(key) = object
            .keys()
            .find(|k| !matches!(k.as_str(), "url" | "secret" | "gzip"))
        {
            return Err(format!("unknown field {key:?}"));
        }
        self.endpoint(object.get("url").and_then(Value::as_str).unwrap_or(""))?;
        let secret = object.get("secret").and_then(Value::as_str).unwrap_or("");
        if !secret.starts_with(PREFIX) || signature(secret, "x", 0, "").is_err() {
            return Err("secret is a Standard Webhooks secret (whsec_…)".into());
        }
        if object.get("gzip").is_some_and(|g| !g.is_boolean()) {
            return Err("gzip is true or false".into());
        }
        Ok(())
    }

    async fn send(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        if records.is_empty() {
            return Ok(());
        }
        self.post(config, records).await
    }

    async fn test(&self, config: &Value) -> Result<(), DrainError> {
        let record = DrainRecord {
            id: format!("test_{}", OffsetDateTime::now_utc().unix_timestamp_nanos()),
            timestamp: OffsetDateTime::now_utc(),
            level: "info".into(),
            source: "system".into(),
            message: Some("A test line from your log drain.".into()),
            labels: std::collections::BTreeMap::new(),
            attributes: None,
        };
        self.post(config, &[record]).await
    }
}

/// The plugin: registers the `http` drain kind.
#[derive(Debug, Default)]
pub struct HttpDrainPlugin;

impl HttpDrainPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for HttpDrainPlugin {
    fn manifest(&self) -> &'static ever_one_plugin_api::PluginManifest {
        &MANIFEST
    }

    fn register(
        &self,
        _registrar: &mut ever_one_plugin_api::Registrar<'_>,
    ) -> ever_one_plugin_api::PluginResult<Vec<ever_one_plugin_api::Registration>> {
        Ok(Vec::new())
    }

    async fn init(
        &self,
        cx: &ever_one_plugin_api::PluginContext,
    ) -> ever_one_plugin_api::PluginResult<()> {
        let allow_private = cx
            .config()
            .get("allow_private")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DRAIN_ALLOW_PRIVATE")
                .is_ok_and(|v| v == "1");
        if let Some(drains) = cx.resources().get::<LogDrains>() {
            let drain = HttpDrain::new(allow_private)
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
            drains.register(std::sync::Arc::new(drain));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, StatusCode};
    use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{HttpDrain, signature};

    #[test]
    fn signatures_match_the_standard_webhooks_reference() {
        assert_eq!(
            signature(
                "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
                "msg_p5jXN8AQM9LWM0D4loKWxJek",
                1_614_265_330,
                r#"{"test": 2432232314}"#
            )
            .unwrap(),
            "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE="
        );
    }

    fn record(id: &str) -> DrainRecord {
        DrainRecord {
            id: id.into(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            level: "error".into(),
            source: "runtime".into(),
            message: Some(format!("line {id}")),
            labels: BTreeMap::from([("project".to_owned(), "prj_1".to_owned())]),
            attributes: None,
        }
    }

    type Seen = Arc<Mutex<Vec<(HeaderMap, Vec<u8>)>>>;

    /// A local receiver answering `status` and keeping what it got.
    async fn receiver(status: StatusCode) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let kept = seen.clone();
        let app = axum::Router::new().route(
            "/in",
            axum::routing::post(move |headers: HeaderMap, body: axum::body::Bytes| {
                let kept = kept.clone();
                async move {
                    kept.lock().unwrap().push((headers, body.to_vec()));
                    status
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/in", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

    #[tokio::test]
    async fn a_batch_arrives_signed_compressed_and_whole() {
        let (url, seen) = receiver(StatusCode::NO_CONTENT).await;
        let drain = HttpDrain::new(true).unwrap();
        let config = json!({ "url": url, "secret": SECRET });
        drain
            .send(&config, &[record("1"), record("2")])
            .await
            .unwrap();
        let (headers, body) = seen.lock().unwrap().remove(0);
        assert_eq!(headers["content-encoding"], "gzip");
        let mut text = String::new();
        flate2::read::GzDecoder::new(body.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["message"], "line 2");
        assert_eq!(lines[0]["labels"]["project"], "prj_1");
        let id = headers["webhook-id"].to_str().unwrap();
        let ts: i64 = headers["webhook-timestamp"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(id, "msg_1");
        assert_eq!(
            headers["webhook-signature"].to_str().unwrap(),
            signature(SECRET, id, ts, &text).unwrap(),
            "the signature covers the uncompressed body"
        );
    }

    #[tokio::test]
    async fn refusals_are_permanent_and_overload_is_transient() {
        let drain = HttpDrain::new(true).unwrap();
        for (status, transient) in [
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::TOO_MANY_REQUESTS, true),
            (StatusCode::UNAUTHORIZED, false),
            (StatusCode::BAD_REQUEST, false),
        ] {
            let (url, _) = receiver(status).await;
            let config = json!({ "url": url, "secret": SECRET, "gzip": false });
            let error = drain.send(&config, &[record("1")]).await.unwrap_err();
            assert_eq!(
                matches!(error, DrainError::Transient(_)),
                transient,
                "{status}: {error}"
            );
        }
        let gone = json!({ "url": "http://127.0.0.1:9/in", "secret": SECRET });
        assert!(matches!(
            drain.test(&gone).await,
            Err(DrainError::Transient(_))
        ));
    }

    /// A drain's address is checked as every customer URL is, when it is kept (`validate`) and
    /// again before each send and test (a drain kept before the check). Without `allow_private`,
    /// `https://10.0.0.5/` and `https://127.0.0.1:<port>/` are refused, address literals the client
    /// would dial without asking its resolver; with it, a link-local or metadata address still is.
    /// Nothing connects. Controls: a public name is kept, and with `allow_private` a receiver on
    /// this machine is (the tests above deliver to one).
    #[tokio::test]
    async fn a_drain_to_a_reserved_address_is_refused_before_it_connects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&connected);
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                seen.store(true, Ordering::SeqCst);
            }
        });
        let closed = HttpDrain::new(false).unwrap();
        let open = HttpDrain::new(true).unwrap();
        let here = format!("https://127.0.0.1:{port}/in");
        let cases = [
            (&closed, "https://10.0.0.5/in"),
            (&closed, here.as_str()),
            (&open, "http://169.254.169.254/latest/meta-data/"),
            (&open, "https://[fd00:ec2::254]/in"),
            (&open, "https://[::ffff:169.254.169.254]/in"),
        ];
        for (drain, url) in cases {
            let config = json!({ "url": url, "secret": SECRET });
            let refused = drain.validate(&config).unwrap_err();
            assert!(refused.contains("private address"), "{url}: {refused}");
            for sent in [
                drain.send(&config, &[record("a")]).await,
                drain.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("private address")),
                    "{url}: {sent:?}"
                );
            }
        }
        assert!(!connected.load(Ordering::SeqCst), "nothing connects");
        assert!(
            closed
                .validate(&json!({ "url": "https://logs.example.com/in", "secret": SECRET }))
                .is_ok()
        );
        let local = json!({ "url": format!("http://127.0.0.1:{port}/in"), "secret": SECRET });
        assert!(open.validate(&local).is_ok());
    }

    /// A URL with credentials is refused (`public::check_url`), so a drain
    /// kept with them before the check fails every send. `validate`, a send and a test each say
    /// what to do instead (the receiver checks the drain's signature), with or without
    /// `allow_private`.
    #[tokio::test]
    async fn a_url_with_credentials_is_refused_with_what_to_do_instead() {
        for drain in [
            HttpDrain::new(false).unwrap(),
            HttpDrain::new(true).unwrap(),
        ] {
            let config =
                json!({ "url": "https://user:token@logs.example.com/in", "secret": SECRET });
            let refused = drain.validate(&config).unwrap_err();
            assert!(refused.contains("the drain's signature"), "{refused}");
            for sent in [
                drain.send(&config, &[record("a")]).await,
                drain.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("the drain's signature")),
                    "{sent:?}"
                );
            }
        }
    }

    #[test]
    fn a_config_is_checked_before_it_is_kept() {
        let drain = HttpDrain::new(false).unwrap();
        assert!(
            drain
                .validate(&json!({ "url": "https://logs.example.com/in", "secret": SECRET }))
                .is_ok()
        );
        for bad in [
            json!({ "url": "ftp://x", "secret": SECRET }),
            json!({ "url": "https://logs.example.com", "secret": "plain" }),
            json!({ "url": "https://logs.example.com", "secret": SECRET, "gzip": "yes" }),
            json!({ "url": "https://logs.example.com", "secret": SECRET, "colour": 1 }),
            json!("https://logs.example.com"),
        ] {
            assert!(drain.validate(&bad).is_err(), "{bad}");
        }
    }
}
