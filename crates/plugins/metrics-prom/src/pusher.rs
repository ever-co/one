//! The remote-write metric export (spec 037 / H16 decision 22): each minute of a workspace's
//! series goes to the team's own remote-write endpoint as three series: the name (the minute's
//! mean), `<name>_min` and `<name>_max`, with the series' labels, stamped at the minute's start.
//!
//! `config`: `{ "url": "https://…/api/v1/write", "auth": "none" | "basic" | "bearer",
//! "username": "…" }`; the password or token is the export's secret, unsealed by the caller for
//! the call. The address must be public unless the plugin allows private ones.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_metrics_api::{MetricBatch, MetricPusher, PushTarget};
use serde_json::{Value, json};

use crate::remote_write::{self, Auth, Series};

/// The export's kind.
pub const KIND: &str = ever_one_metrics_api::kinds::PROMETHEUS_REMOTE_WRITE;

/// The pusher.
#[derive(Debug)]
pub struct RemoteWritePusher {
    client: reqwest::Client,
    allow_private: bool,
}

impl RemoteWritePusher {
    /// A pusher reaching public addresses only (unless `allow_private`).
    ///
    /// # Errors
    /// When the TLS backend cannot be set up.
    pub fn new(allow_private: bool) -> Result<Self, String> {
        let client = ever_one_outbound::public::client(allow_private, crate::TIMEOUT)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            allow_private,
        })
    }

    fn auth(target: &PushTarget) -> Result<Auth, OneError> {
        let secret = || {
            target
                .secret
                .clone()
                .ok_or_else(|| OneError::invalid("the export's secret is missing"))
        };
        Ok(
            match target
                .config
                .get("auth")
                .and_then(Value::as_str)
                .unwrap_or("none")
            {
                "basic" => Auth::Basic {
                    username: target
                        .config
                        .get("username")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    password: secret()?,
                },
                "bearer" => Auth::Bearer(secret()?),
                _ => Auth::None,
            },
        )
    }

    async fn send(&self, target: &PushTarget, series: &[Series]) -> Result<(), OneError> {
        let url = target
            .config
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        remote_write::send(&self.client, url, &Self::auth(target)?, series)
            .await
            .map_err(|e| OneError::Upstream {
                service: KIND.into(),
                message: e.to_string(),
            })
    }
}

/// A batch as the three series of each sample.
#[must_use]
pub fn series_of(batch: &MetricBatch) -> Vec<Series> {
    let at = i64::try_from(batch.at.unix_timestamp_nanos() / 1_000_000).unwrap_or(0);
    let mut out = Vec::with_capacity(batch.samples.len() * 3);
    for sample in &batch.samples {
        for (suffix, value) in [
            ("", sample.value.avg),
            ("_min", sample.value.min),
            ("_max", sample.value.max),
        ] {
            let mut labels = sample.labels.clone();
            labels.insert("__name__".into(), format!("{}{suffix}", sample.name));
            out.push(Series {
                labels,
                samples: vec![(at, value)],
            });
        }
    }
    out
}

#[async_trait]
impl MetricPusher for RemoteWritePusher {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": { "type": "string", "format": "uri", "pattern": "^https://" },
                "auth": { "enum": ["none", "basic", "bearer"], "default": "none" },
                "username": { "type": "string", "maxLength": 200 }
            },
            "additionalProperties": false
        })
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        let Some(object) = config.as_object() else {
            return Err("the config is an object".into());
        };
        if let Some(key) = object
            .keys()
            .find(|k| !matches!(k.as_str(), "url" | "auth" | "username"))
        {
            return Err(format!("unknown field {key:?}"));
        }
        let url = object.get("url").and_then(Value::as_str).unwrap_or("");
        let allowed =
            url.starts_with("https://") || (url.starts_with("http://") && self.allow_private);
        if !allowed || reqwest::Url::parse(url).is_err() {
            return Err("url is an https:// address".into());
        }
        let auth = object.get("auth").map_or(Some("none"), Value::as_str);
        let username = object.get("username").and_then(Value::as_str);
        match auth {
            Some("none" | "bearer") if username.is_none() => Ok(()),
            Some("basic") if username.is_some_and(|u| !u.is_empty() && u.len() <= 200) => Ok(()),
            Some("basic") => Err("basic auth needs a username".into()),
            Some("none" | "bearer") => Err("a username is for basic auth only".into()),
            _ => Err("auth is none, basic or bearer".into()),
        }
    }

    async fn push(&self, target: &PushTarget, batch: &MetricBatch) -> Result<(), OneError> {
        let series = series_of(batch);
        if series.is_empty() {
            return Ok(());
        }
        self.send(target, &series).await
    }

    async fn test(&self, target: &PushTarget) -> Result<(), OneError> {
        // An empty write: the receiver checks the request and keeps nothing.
        self.send(target, &[]).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::http::{HeaderMap, StatusCode};
    use ever_one_core::WorkspaceId;
    use ever_one_metrics_api::{Aggregate, MetricBatch, MetricPusher, MetricSample, PushTarget};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::RemoteWritePusher;
    use crate::remote_write::{Series, decode};

    type Seen = Arc<Mutex<Vec<(HeaderMap, Vec<Series>)>>>;

    async fn receiver(status: StatusCode) -> (String, Seen) {
        let seen: Seen = Arc::default();
        let kept = seen.clone();
        let app = axum::Router::new().route(
            "/api/v1/write",
            axum::routing::post(move |headers: HeaderMap, body: Bytes| {
                let kept = kept.clone();
                async move {
                    kept.lock()
                        .unwrap()
                        .push((headers, decode::body(&body).unwrap_or_default()));
                    status
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{address}/api/v1/write"), seen)
    }

    fn batch() -> MetricBatch {
        MetricBatch {
            node: None,
            at: OffsetDateTime::from_unix_timestamp(1_700_000_040).unwrap(),
            samples: vec![MetricSample {
                workspace: WorkspaceId::new(),
                name: "proc_cpu_percent".into(),
                labels: BTreeMap::from([("resource".to_owned(), "res_1".to_owned())]),
                value: Aggregate {
                    avg: 40.0,
                    min: 10.0,
                    max: 90.0,
                    last: 50.0,
                    count: 6,
                },
            }],
        }
    }

    #[tokio::test]
    async fn a_minute_arrives_as_three_series_with_its_labels() {
        let (url, seen) = receiver(StatusCode::NO_CONTENT).await;
        let pusher = RemoteWritePusher::new(true).unwrap();
        let target = PushTarget {
            id: "mex_1".into(),
            config: json!({ "url": url, "auth": "bearer" }),
            secret: Some("tok-1".into()),
        };
        pusher.push(&target, &batch()).await.unwrap();
        let seen = seen.lock().unwrap();
        let (headers, series) = &seen[0];
        assert_eq!(headers["content-encoding"], "snappy");
        assert_eq!(headers["x-prometheus-remote-write-version"], "0.1.0");
        assert_eq!(headers["authorization"], "Bearer tok-1");
        let named: BTreeMap<&str, (&str, i64, f64)> = series
            .iter()
            .map(|s| {
                (
                    s.labels["__name__"].as_str(),
                    (
                        s.labels["resource"].as_str(),
                        s.samples[0].0,
                        s.samples[0].1,
                    ),
                )
            })
            .collect();
        assert_eq!(
            named["proc_cpu_percent"],
            ("res_1", 1_700_000_040_000, 40.0)
        );
        assert_eq!(named["proc_cpu_percent_min"].2, 10.0);
        assert_eq!(named["proc_cpu_percent_max"].2, 90.0);
        assert_eq!(series.len(), 3);
    }

    #[tokio::test]
    async fn a_refusal_is_an_error_and_a_test_writes_nothing() {
        let (url, seen) = receiver(StatusCode::BAD_REQUEST).await;
        let pusher = RemoteWritePusher::new(true).unwrap();
        let target = PushTarget {
            id: "mex_2".into(),
            config: json!({ "url": url, "auth": "basic", "username": "ops" }),
            secret: Some("pw".into()),
        };
        let err = pusher.push(&target, &batch()).await.unwrap_err();
        assert!(err.to_string().contains("400"), "{err}");
        let (ok_url, ok_seen) = receiver(StatusCode::NO_CONTENT).await;
        let ok = PushTarget {
            config: json!({ "url": ok_url }),
            secret: None,
            ..target
        };
        pusher.test(&ok).await.unwrap();
        assert_eq!(
            ok_seen.lock().unwrap()[0].1,
            [] as [crate::remote_write::Series; 0]
        );
        assert!(seen.lock().unwrap()[0].0.contains_key("authorization"));
    }

    #[test]
    fn a_config_is_checked() {
        let public = RemoteWritePusher::new(false).unwrap();
        assert!(
            public
                .validate(&json!({ "url": "https://m.example.com/api/v1/write" }))
                .is_ok()
        );
        assert!(
            public
                .validate(
                    &json!({ "url": "https://m.example.com/w", "auth": "basic", "username": "ops" })
                )
                .is_ok()
        );
        for bad in [
            json!({ "url": "http://m.example.com/w" }),
            json!({ "url": "https://m.example.com/w", "auth": "basic" }),
            json!({ "url": "https://m.example.com/w", "auth": "digest" }),
            json!({ "url": "https://m.example.com/w", "username": "ops" }),
            json!({ "url": "https://m.example.com/w", "colour": 1 }),
            json!("https://m.example.com/w"),
        ] {
            assert!(public.validate(&bad).is_err(), "{bad}");
        }
    }
}
