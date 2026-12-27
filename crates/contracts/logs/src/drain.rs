//! Log drains (spec 037 / H16 decision 11): a workspace sends its hosting lines to a
//! destination of its own. A provider plugin implements [`LogDrain`] for one `kind` and
//! registers it in the [`LogDrains`] slot; the logs plugin keeps each drain's settings, filters
//! and cursor, and calls [`LogDrain::send`] with batches of [`DrainRecord`]s.
//!
//! A drain's `config` is the provider's own (its [`LogDrain::config_schema`]); the fields named
//! by [`LogDrain::secret_fields`] are sealed by the logs plugin before it is stored, and the
//! provider gets them opened.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

/// One record as a drain receives it: what the line says and the labels the drain asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainRecord {
    /// The line's id (a receiver may de-duplicate a redelivery by it).
    pub id: String,
    /// When it was written.
    #[serde(with = "time::serde::rfc3339")]
    pub timestamp: OffsetDateTime,
    /// `debug`, `info`, `warn` or `error`.
    pub level: String,
    /// `request`, `build`, `runtime`, `console` or `system`.
    pub source: String,
    /// The body, when it is kept (a `durable` drain sends only lines with one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The labels the drain asked for (`workspace`, `project`, `environment`, `resource`,
    /// `process`, `release`, `node`), each only when the line has it.
    pub labels: BTreeMap<String, String>,
    /// The line's own facts (a request's status, a truncation mark).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<Value>,
}

/// The labels a drain may ask for.
pub const DRAIN_LABELS: &[&str] = &[
    "workspace",
    "project",
    "environment",
    "resource",
    "process",
    "release",
    "node",
];

/// Why a send failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainError {
    /// Worth retrying (the receiver is down, slow or busy).
    Transient(String),
    /// Retrying the same batch will not help (refused, misconfigured).
    Permanent(String),
}

impl std::fmt::Display for DrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(why) => write!(f, "transient: {why}"),
            Self::Permanent(why) => write!(f, "permanent: {why}"),
        }
    }
}

impl std::error::Error for DrainError {}

/// A destination kind.
#[async_trait]
pub trait LogDrain: Send + Sync {
    /// The kind (`http`, `otlp`, `syslog`, `fake`).
    fn kind(&self) -> &'static str;

    /// The JSON Schema of the kind's `config`.
    fn config_schema(&self) -> Value;

    /// The top-level `config` fields that are secrets: the logs plugin seals them apart, never
    /// shows them, and hands them back merged into `config` only for [`LogDrain::send`] and
    /// [`LogDrain::test`].
    fn secret_fields(&self) -> &'static [&'static str] {
        &[]
    }

    /// Checks `config` before it is stored.
    ///
    /// # Errors
    /// What is wrong with it, for the person who wrote it.
    fn validate(&self, config: &Value) -> Result<(), String>;

    /// Delivers `records` to the destination `config` names, in the order they were stored: a
    /// record's `timestamp` may be before that of one sent earlier.
    ///
    /// # Errors
    /// [`DrainError`]: the caller retries a transient one with back-off.
    async fn send(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError>;

    /// Sends one test record, so a person sees the destination answer.
    ///
    /// # Errors
    /// As [`LogDrain::send`].
    async fn test(&self, config: &Value) -> Result<(), DrainError>;
}

/// The drain kinds the installation's plugins registered.
#[derive(Clone, Default)]
pub struct LogDrains {
    inner: Arc<RwLock<BTreeMap<&'static str, Arc<dyn LogDrain>>>>,
}

impl std::fmt::Debug for LogDrains {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogDrains")
            .field("kinds", &self.kinds())
            .finish()
    }
}

impl LogDrains {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `drain` under its kind (a later one of the same kind replaces it).
    pub fn register(&self, drain: Arc<dyn LogDrain>) {
        self.inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(drain.kind(), drain);
    }

    /// The drain of `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<Arc<dyn LogDrain>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(kind)
            .cloned()
    }

    /// The registered kinds.
    #[must_use]
    pub fn kinds(&self) -> Vec<&'static str> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::{DrainError, DrainRecord, LogDrain, LogDrains};

    struct Null;

    #[async_trait]
    impl LogDrain for Null {
        fn kind(&self) -> &'static str {
            "null"
        }
        fn config_schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn validate(&self, _config: &Value) -> Result<(), String> {
            Ok(())
        }
        async fn send(&self, _config: &Value, _records: &[DrainRecord]) -> Result<(), DrainError> {
            Ok(())
        }
        async fn test(&self, _config: &Value) -> Result<(), DrainError> {
            Err(DrainError::Permanent("nowhere".into()))
        }
    }

    #[tokio::test]
    async fn a_kind_is_found_once_registered() {
        let drains = LogDrains::new();
        assert!(drains.get("null").is_none());
        drains.register(Arc::new(Null));
        assert_eq!(drains.kinds(), ["null"]);
        let null = drains.get("null").unwrap();
        assert!(null.send(&json!({}), &[]).await.is_ok());
        assert_eq!(
            null.test(&json!({})).await.unwrap_err().to_string(),
            "permanent: nowhere"
        );
    }
}
