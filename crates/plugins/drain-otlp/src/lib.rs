//! The OTLP log drain (spec 037 / H16 decision 11): each batch is one OTLP/HTTP
//! `POST {endpoint}/v1/logs` in the JSON encoding of `ExportLogsServiceRequest`, which every
//! OTLP backend and collector accepts. A record's labels become attributes (`ever.<label>`), its
//! level the severity, its body the log body; records are grouped by project into resources
//! (`service.name` = the resource label, else the project).
//!
//! `config`: `{ "endpoint": "https://otlp.example.com", "headers": { "authorization": "…" } }`.
//! `headers` is a secret (sealed by the logs plugin). The endpoint is checked as every URL a
//! customer hands us is (`crates/outbound::public`), when the drain is kept and again before each
//! export: a public address only, an address literal included. The plugin's `allow_private` (or
//! `ONE_DRAIN_ALLOW_PRIVATE=1`) lets an operator reach a private one, also over `http://`, but
//! never a link-local or cloud metadata address. Credentials go in `headers`, never in the endpoint
//! (`https://user:token@…` is refused; a drain an older version kept that way fails each export,
//! and the error says where they go). The protobuf encoding waits.
//!
//! A `2xx` answer delivers the batch; a timeout, a refused connection, `408`, `429`, `502`,
//! `503` or `504` is transient (as OTLP says to retry); any other answer is permanent.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain, LogDrains};
use ever_one_plugin_api::{Capability, PluginId};
use serde_json::{Value, json};
use time::OffsetDateTime;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("drain-otlp"),
    name: "OTLP log drain",
    version: "0.1.0",
    description: "Sends a workspace's log lines to an OTLP/HTTP logs endpoint.",
    capabilities: &[Capability::HttpOutbound],
    permissions: &[],
    outbound_hosts: &["*"],
    env: &["ONE_DRAIN_ALLOW_PRIVATE"],
    storage: &[],
};

/// How long one export may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Why an endpoint with credentials (`https://user:token@…`) is refused, and what to do instead.
const CREDENTIALS: &str = "endpoint: credentials do not belong in the URL; move them into the \
                           drain's headers (kept sealed), for example authorization";

/// OTLP's severity number and text for a level.
fn severity(level: &str) -> (u8, &'static str) {
    match level {
        "debug" => (5, "DEBUG"),
        "warn" => (13, "WARN"),
        "error" => (17, "ERROR"),
        _ => (9, "INFO"),
    }
}

fn string_attribute(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

/// The `ExportLogsServiceRequest` of `records`, one resource per service.
#[must_use]
pub fn export_request(records: &[DrainRecord]) -> Value {
    let mut by_service: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for r in records {
        let service = r
            .labels
            .get("resource")
            .or_else(|| r.labels.get("project"))
            .cloned()
            .unwrap_or_else(|| "ever-one".to_owned());
        let (number, text) = severity(&r.level);
        let mut attributes: Vec<Value> = r
            .labels
            .iter()
            .map(|(k, v)| string_attribute(&format!("ever.{k}"), v))
            .collect();
        attributes.push(string_attribute("ever.source", &r.source));
        attributes.push(string_attribute("ever.id", &r.id));
        let nanos = r.timestamp.unix_timestamp_nanos().max(0).to_string();
        by_service.entry(service).or_default().push(json!({
            "timeUnixNano": nanos,
            "observedTimeUnixNano": nanos,
            "severityNumber": number,
            "severityText": text,
            "body": { "stringValue": r.message.clone().unwrap_or_default() },
            "attributes": attributes,
        }));
    }
    let resource_logs: Vec<Value> = by_service
        .into_iter()
        .map(|(service, log_records)| {
            json!({
                "resource": { "attributes": [string_attribute("service.name", &service)] },
                "scopeLogs": [{
                    "scope": { "name": "ever-one.logs" },
                    "logRecords": log_records,
                }],
            })
        })
        .collect();
    json!({ "resourceLogs": resource_logs })
}

/// Whether `status` is worth a retry (OTLP/HTTP's retryable answers).
const fn retried(status: u16) -> bool {
    matches!(status, 408 | 429 | 502 | 503 | 504)
}

/// The OTLP drain.
#[derive(Debug)]
pub struct OtlpDrain {
    client: reqwest::Client,
    allow_private: bool,
}

impl OtlpDrain {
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
    /// metadata one). A literal is never resolved, so the client's resolver would not see it
    /// (as for `drain-http`); a name is checked when it resolves.
    fn endpoint(&self, raw: &str) -> Result<(), String> {
        let https = || "endpoint is an https:// address".to_owned();
        let url = reqwest::Url::parse(raw).map_err(|_| https())?;
        if !(url.scheme() == "https" || url.scheme() == "http" && self.allow_private) {
            return Err(https());
        }
        // `check_url` refuses credentials too; a drain kept with them before the check fails every
        // export, so its error says what to do.
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CREDENTIALS.into());
        }
        // `check_url` takes `http` only to this machine; the scheme is the drain's rule, above.
        let mut checked = url;
        checked.set_scheme("https").map_err(|()| https())?;
        ever_one_outbound::public::check_url(checked.as_str(), false, self.allow_private)
            .map_err(|e| format!("endpoint: {e}"))?;
        Ok(())
    }

    async fn export(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        let raw = config.get("endpoint").and_then(Value::as_str).unwrap_or("");
        // Again before each export: a drain kept before the check, or kept by another path.
        self.endpoint(raw).map_err(DrainError::Permanent)?;
        let endpoint = raw.trim_end_matches('/');
        let mut request = self
            .client
            .post(format!("{endpoint}/v1/logs"))
            .header("content-type", "application/json")
            .body(export_request(records).to_string());
        if let Some(headers) = config.get("headers").and_then(Value::as_object) {
            for (name, value) in headers {
                if let Some(value) = value.as_str() {
                    request = request.header(name.as_str(), value);
                }
            }
        }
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
impl LogDrain for OtlpDrain {
    fn kind(&self) -> &'static str {
        "otlp"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["endpoint"],
            "properties": {
                "endpoint": { "type": "string", "format": "uri", "pattern": "^https://" },
                "headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "writeOnly": true
                }
            },
            "additionalProperties": false
        })
    }

    fn secret_fields(&self) -> &'static [&'static str] {
        &["headers"]
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        let Some(object) = config.as_object() else {
            return Err("the config is an object".into());
        };
        if let Some(key) = object
            .keys()
            .find(|k| !matches!(k.as_str(), "endpoint" | "headers"))
        {
            return Err(format!("unknown field {key:?}"));
        }
        self.endpoint(object.get("endpoint").and_then(Value::as_str).unwrap_or(""))?;
        if let Some(headers) = object.get("headers") {
            let Some(headers) = headers.as_object() else {
                return Err("headers is an object of names and values".into());
            };
            for (name, value) in headers {
                let valid_name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_ok();
                let valid_value = value
                    .as_str()
                    .is_some_and(|v| reqwest::header::HeaderValue::from_str(v).is_ok());
                if !valid_name || !valid_value {
                    return Err(format!("header {name:?} is not a valid header"));
                }
            }
        }
        Ok(())
    }

    async fn send(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        if records.is_empty() {
            return Ok(());
        }
        self.export(config, records).await
    }

    async fn test(&self, config: &Value) -> Result<(), DrainError> {
        let record = DrainRecord {
            id: format!("test_{}", OffsetDateTime::now_utc().unix_timestamp_nanos()),
            timestamp: OffsetDateTime::now_utc(),
            level: "info".into(),
            source: "system".into(),
            message: Some("A test line from your log drain.".into()),
            labels: BTreeMap::new(),
            attributes: None,
        };
        self.export(config, &[record]).await
    }
}

/// The plugin: registers the `otlp` drain kind.
#[derive(Debug, Default)]
pub struct OtlpDrainPlugin;

impl OtlpDrainPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for OtlpDrainPlugin {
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
            let drain = OtlpDrain::new(allow_private)
                .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
            drains.register(std::sync::Arc::new(drain));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, StatusCode};
    use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain};
    use serde_json::{Value, json};
    use time::OffsetDateTime;

    use super::{OtlpDrain, export_request};

    fn record(id: &str, level: &str, resource: Option<&str>) -> DrainRecord {
        let mut labels = BTreeMap::from([("project".to_owned(), "prj_1".to_owned())]);
        if let Some(resource) = resource {
            labels.insert("resource".into(), resource.into());
        }
        DrainRecord {
            id: id.into(),
            timestamp: OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap(),
            level: level.into(),
            source: "runtime".into(),
            message: Some(format!("line {id}")),
            labels,
            attributes: None,
        }
    }

    #[test]
    fn records_become_an_export_request_grouped_by_service() {
        let request = export_request(&[
            record("1", "error", Some("res_web")),
            record("2", "info", Some("res_web")),
            record("3", "warn", None),
        ]);
        let resources = request["resourceLogs"].as_array().unwrap();
        assert_eq!(resources.len(), 2, "{request}");
        let web = resources
            .iter()
            .find(|r| r["resource"]["attributes"][0]["value"]["stringValue"] == "res_web")
            .unwrap();
        let logs = web["scopeLogs"][0]["logRecords"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0]["severityNumber"], 17);
        assert_eq!(logs[0]["severityText"], "ERROR");
        assert_eq!(logs[0]["timeUnixNano"], "1700000000000000000");
        assert_eq!(logs[0]["body"]["stringValue"], "line 1");
        assert!(
            logs[0]["attributes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["key"] == "ever.project" && a["value"]["stringValue"] == "prj_1")
        );
    }

    type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

    async fn collector(status: StatusCode) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let kept = seen.clone();
        let app = axum::Router::new().route(
            "/v1/logs",
            axum::routing::post(move |headers: HeaderMap, body: String| {
                let kept = kept.clone();
                async move {
                    kept.lock().unwrap().push((
                        "/v1/logs".into(),
                        headers,
                        serde_json::from_str(&body).unwrap(),
                    ));
                    status
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    #[tokio::test]
    async fn a_batch_reaches_the_collector_with_its_headers() {
        let (url, seen) = collector(StatusCode::OK).await;
        let drain = OtlpDrain::new(true).unwrap();
        let config = json!({ "endpoint": format!("{url}/"), "headers": { "authorization": "Bearer t0ken" } });
        assert!(drain.validate(&config).is_ok());
        drain
            .send(&config, &[record("1", "info", None)])
            .await
            .unwrap();
        let (_, headers, body) = seen.lock().unwrap().remove(0);
        assert_eq!(headers["authorization"], "Bearer t0ken");
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(
            body["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0]["body"]["stringValue"],
            "line 1"
        );
        assert!(drain.test(&config).await.is_ok());
    }

    #[tokio::test]
    async fn overload_is_retried_and_a_refusal_is_not() {
        let drain = OtlpDrain::new(true).unwrap();
        for (status, transient) in [
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::TOO_MANY_REQUESTS, true),
            (StatusCode::BAD_REQUEST, false),
            (StatusCode::UNAUTHORIZED, false),
        ] {
            let (url, _) = collector(status).await;
            let error = drain
                .send(&json!({ "endpoint": url }), &[record("1", "info", None)])
                .await
                .unwrap_err();
            assert_eq!(
                matches!(error, DrainError::Transient(_)),
                transient,
                "{status}"
            );
        }
    }

    /// This drain's endpoint is checked as every customer URL is, when it is kept (`validate`) and
    /// again before each send and test (a drain kept before the check). Without `allow_private`,
    /// `https://10.0.0.5` and `https://127.0.0.1:<port>` are refused, address literals the client
    /// would dial without asking its resolver; with it, a link-local or metadata address still is.
    /// Nothing connects. Controls: a public name is kept, and with `allow_private` a collector on
    /// this machine is (the tests above export to one).
    #[tokio::test]
    async fn an_export_to_a_reserved_address_is_refused_before_it_connects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connected = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&connected);
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                seen.store(true, Ordering::SeqCst);
            }
        });
        let closed = OtlpDrain::new(false).unwrap();
        let open = OtlpDrain::new(true).unwrap();
        let here = format!("https://127.0.0.1:{port}");
        let cases = [
            (&closed, "https://10.0.0.5"),
            (&closed, here.as_str()),
            (&open, "http://169.254.169.254"),
            (&open, "https://[fd00:ec2::254]"),
            (&open, "https://[::ffff:169.254.169.254]/"),
        ];
        for (drain, endpoint) in cases {
            let config = json!({ "endpoint": endpoint });
            let refused = drain.validate(&config).unwrap_err();
            assert!(refused.contains("private address"), "{endpoint}: {refused}");
            for sent in [
                drain.send(&config, &[record("1", "info", None)]).await,
                drain.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("private address")),
                    "{endpoint}: {sent:?}"
                );
            }
        }
        assert!(!connected.load(Ordering::SeqCst), "nothing connects");
        assert!(
            closed
                .validate(&json!({ "endpoint": "https://otlp.example.com" }))
                .is_ok()
        );
        let local = json!({ "endpoint": format!("http://127.0.0.1:{port}") });
        assert!(open.validate(&local).is_ok());
    }

    /// An endpoint with credentials is refused (`public::check_url`), so a
    /// drain kept with them before the check fails every export. `validate`, a send and a test
    /// each say to move them into the drain's headers, with or without `allow_private`.
    #[tokio::test]
    async fn an_endpoint_with_credentials_is_refused_with_what_to_do_instead() {
        for drain in [
            OtlpDrain::new(false).unwrap(),
            OtlpDrain::new(true).unwrap(),
        ] {
            let config = json!({ "endpoint": "https://user:token@otlp.example.com" });
            let refused = drain.validate(&config).unwrap_err();
            assert!(refused.contains("the drain's headers"), "{refused}");
            for sent in [
                drain.send(&config, &[record("1", "info", None)]).await,
                drain.test(&config).await,
            ] {
                assert!(
                    matches!(&sent, Err(DrainError::Permanent(why)) if why.contains("the drain's headers")),
                    "{sent:?}"
                );
            }
        }
    }

    #[test]
    fn a_config_is_checked_before_it_is_kept() {
        let drain = OtlpDrain::new(false).unwrap();
        assert!(
            drain
                .validate(&json!({ "endpoint": "https://otlp.example.com" }))
                .is_ok()
        );
        for bad in [
            json!({ "endpoint": "http://otlp.example.com" }),
            json!({ "endpoint": "https://otlp.example.com", "headers": "x" }),
            json!({ "endpoint": "https://otlp.example.com", "headers": { "bad name": "x" } }),
            json!({ "endpoint": "https://otlp.example.com", "protocol": "grpc" }),
        ] {
            assert!(drain.validate(&bad).is_err(), "{bad}");
        }
    }
}
