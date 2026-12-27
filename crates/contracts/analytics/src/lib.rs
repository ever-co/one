//! `ever-one-analytics-api` — pseudonymous product analytics (spec 005 §2.4; rule R91).
//!
//! An event names what happened and carries **ids, never identities**: an account and a workspace
//! ULID, and a few scalar properties. Email, names, phone numbers and identity claims never enter
//! an event (there is no `identify` call that carries them). Sinks (`analytics-db`, later PostHog
//! or Umami) receive the same events; a failing sink never fails the caller.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use time::OffsetDateTime;

/// One product event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsEvent {
    /// Stable per source (dedupe key).
    pub id: String,
    /// `project.created`, `page.viewed`, …
    pub name: String,
    /// Who, pseudonymously.
    pub account: Option<AccountId>,
    /// Where.
    pub workspace: Option<WorkspaceId>,
    /// Scalar properties (validated by [`clean_properties`]).
    pub properties: Map<String, Value>,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
}

/// Property keys that are never accepted, whatever their value (R91).
pub const FORBIDDEN_KEYS: [&str; 10] = [
    "email",
    "name",
    "first_name",
    "last_name",
    "phone",
    "address",
    "ip",
    "claims",
    "token",
    "password",
];

/// Whether an event name is well formed: `[a-z0-9_.]{1,64}`.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

/// Keeps at most 20 scalar properties with safe keys and short values; drops the rest.
#[must_use]
pub fn clean_properties(input: &Map<String, Value>) -> Map<String, Value> {
    input
        .iter()
        .filter(|(k, _)| valid_name(k) && !FORBIDDEN_KEYS.iter().any(|f| k.contains(f)))
        .filter_map(|(k, v)| match v {
            Value::Bool(_) | Value::Number(_) => Some((k.clone(), v.clone())),
            Value::String(s) if s.len() <= 128 && !s.contains('@') => Some((k.clone(), v.clone())),
            _ => None,
        })
        .take(20)
        .collect()
}

/// Where events go.
#[async_trait]
pub trait AnalyticsSink: Send + Sync {
    /// Stable id (`db`, `posthog`, `umami`).
    fn id(&self) -> &str;

    /// Records events (idempotent on [`AnalyticsEvent::id`]).
    ///
    /// # Errors
    /// Sink failures.
    async fn capture(&self, events: &[AnalyticsEvent]) -> Result<(), OneError>;
}

/// The registry of sinks.
#[derive(Clone, Default)]
pub struct Analytics {
    inner: Arc<RwLock<Vec<Arc<dyn AnalyticsSink>>>>,
}

impl std::fmt::Debug for Analytics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Analytics").finish_non_exhaustive()
    }
}

impl Analytics {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a sink (replacing one with the same id).
    pub fn register(&self, sink: Arc<dyn AnalyticsSink>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|s| s.id() != sink.id());
        list.push(sink);
    }

    /// Sends events to every sink; a failure is logged by the caller's sink, never raised.
    pub async fn capture(&self, events: &[AnalyticsEvent]) {
        let sinks = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        for sink in sinks {
            let _ = sink.capture(events).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    #[test]
    fn identities_never_enter_properties() {
        let Value::Object(input) = json!({
            "plan": "pro", "count": 3, "ok": true, "email": "a@b.c", "user_email": "x",
            "note": "mail me at a@b.c", "nested": { "a": 1 }, "Bad Key": 1,
        }) else {
            unreachable!()
        };
        let out = super::clean_properties(&input);
        let mut expected = Map::new();
        expected.insert("count".into(), json!(3));
        expected.insert("ok".into(), json!(true));
        expected.insert("plan".into(), json!("pro"));
        assert_eq!(out, expected);
        assert!(super::valid_name("project.created"));
        assert!(!super::valid_name("Project Created"));
    }
}
