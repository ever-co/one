//! Local S3 mail capture. Test mail never enters the delivery system or a database.
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use ever_one_local_needs::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CAPACITY: usize = 100;
const MAX_BODY: usize = 16 * 1024;

#[derive(Clone, Default)]
pub(super) struct Outbox(Arc<Mutex<Vec<Letter>>>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Letter {
    to: Vec<String>,
    subject: String,
    text: String,
}

fn address(text: &str) -> bool {
    let Some((name, host)) = text.split_once('@') else {
        return false;
    };
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && host.eq_ignore_ascii_case("example.invalid")
}

impl Letter {
    fn valid(&self) -> bool {
        (1..=20).contains(&self.to.len())
            && self.to.iter().all(|to| address(to))
            && !self.subject.trim().is_empty()
            && self.subject.len() <= 256
            && !self.subject.chars().any(char::is_control)
            && !self.text.trim().is_empty()
            && !self
                .text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    }
}

impl Outbox {
    pub(super) fn router(&self, local: &Arc<Local>) -> Router {
        Router::new()
            .route("/preview/mail", post(capture))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .with_state((local.clone(), self.clone()))
    }

    pub(super) fn list(&self) -> Value {
        let Ok(items) = self.0.lock() else {
            return Value::Null;
        };
        json!(items.iter().rev().collect::<Vec<_>>())
    }
}

async fn capture(
    State((local, outbox)): State<(Arc<Local>, Outbox)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    if !local.authenticates(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let letter: Letter = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !letter.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut items = outbox
        .0
        .lock()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if items.len() >= CAPACITY {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    items.push(letter);
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"status":"captured","delivered":false})),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_local_test_addresses_and_this_runs_key() -> anyhow::Result<()> {
        let db = Local::open(
            std::path::Path::new(":memory:"),
            &[],
            ever_one_crypto::random_key()?,
        )
        .await?;
        let outbox = Outbox::default();
        let state = || State((db.clone(), outbox.clone()));
        let body = Bytes::from_static(
            br#"{"to":["ana@example.invalid"],"subject":"Test","text":"Local only"}"#,
        );
        assert!(matches!(
            capture(state(), HeaderMap::new(), body.clone()).await,
            Err(StatusCode::FORBIDDEN)
        ));
        let mut headers = HeaderMap::new();
        headers.insert("x-ever-binding", db.transport_key().parse()?);
        assert_eq!(outbox.list(), json!([]));
        assert!(matches!(
            capture(state(), headers, body).await,
            Ok((StatusCode::ACCEPTED, _))
        ));
        assert_eq!(outbox.list()[0]["subject"], "Test");
        for bad in [
            "",
            "person@example.com",
            "user@example.invalid\r\nx",
            "bad@@example.invalid",
            "a..b@example.invalid",
        ] {
            assert!(!address(bad));
        }
        Ok(())
    }
}
