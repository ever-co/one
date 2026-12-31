//! Outgoing S3 test events stay in this preview. No subscriptions or delivery.
mod schema;

use anyhow::{Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Default, PartialEq, Eq)]
pub(crate) struct Definitions(BTreeMap<String, (String, Value)>);

impl Definitions {
    pub(crate) fn insert(&mut self, name: &str, path: &str, bytes: &[u8]) -> Result<()> {
        ensure!(
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
            "event_name: expected a short event name"
        );
        let value = schema::parse(bytes, 512)?;
        schema::compile(&value)?;
        ensure!(
            self.0.insert(name.into(), (path.into(), value)).is_none(),
            "event_name: duplicate event name"
        );
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) mod service {
    use super::{BTreeMap, Definitions, Result, Value, schema};
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{DefaultBodyLimit, State},
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use ever_one_local_needs::Local;
    use ever_one_resources_api::schema::Schema;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    #[derive(Clone)]
    pub(crate) struct Events {
        declared: Arc<BTreeMap<String, Schema>>,
        captured: Arc<Mutex<Vec<Value>>>,
    }

    impl Events {
        pub(crate) fn new(definitions: &Definitions) -> Result<Self> {
            let mut declared = BTreeMap::new();
            for (name, (_, value)) in &definitions.0 {
                declared.insert(name.clone(), schema::compile(value)?);
            }
            Ok(Self {
                declared: Arc::new(declared),
                captured: Arc::default(),
            })
        }

        pub(crate) fn router(&self, local: &Arc<Local>) -> Router {
            Router::new()
                .route("/preview/events", post(capture))
                .layer(DefaultBodyLimit::max(64 * 1024))
                .with_state((local.clone(), self.clone()))
        }

        pub(crate) fn list(&self) -> Value {
            let Ok(entries) = self.captured.lock() else {
                return Value::Null;
            };
            Value::Array(entries.iter().rev().cloned().collect())
        }

        fn valid(&self, event: &Value) -> bool {
            let Some(name) = event["name"].as_str() else {
                return false;
            };
            let Some(schema) = self.declared.get(name) else {
                return false;
            };
            event.as_object().is_some_and(|o| o.len() == 4)
                && event["id"].as_str().is_some_and(|s| {
                    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
                })
                && event["time"]
                    .as_str()
                    .is_some_and(|s| s.len() <= 64 && OffsetDateTime::parse(s, &Rfc3339).is_ok())
                && event
                    .get("data")
                    .is_some_and(|data| schema.validate(data).is_empty())
        }
    }

    async fn capture(
        State((local, events)): State<(Arc<Local>, Events)>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, Json<Value>), StatusCode> {
        if !local.authenticates(&headers) {
            return Err(StatusCode::FORBIDDEN);
        }
        let event = schema::parse(&body, 1024).map_err(|_| StatusCode::BAD_REQUEST)?;
        if !events.valid(&event) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut items = events
            .captured
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        if items.len() >= 100 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        items.push(event);
        Ok((
            StatusCode::ACCEPTED,
            Json(json!({"status":"captured","delivered":false})),
        ))
    }
}
