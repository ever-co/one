//! An in-memory log drain (spec 037 / H16): the `fake` kind of the drain contract. It keeps
//! every batch it receives per destination (`config.name`), and refuses on demand, so tests
//! prove delivery, retries, filters and pauses without a receiver.
//!
//! `config`: `{ "name": "…", "fail": "transient" | "permanent" }` (`fail` optional). A test can
//! also make a destination fail from outside with [`FakeDrain::fail`].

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
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain, LogDrains};
use ever_one_plugin_api::PluginId;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("drain-fake"),
    name: "Fake log drain (tests)",
    version: "0.1.0",
    description: "An in-memory log drain for tests and offline development.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_DRAIN_FAKE"],
    storage: &[],
};

/// How a destination answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failing {
    /// Every send fails, worth retrying.
    Transient,
    /// Every send fails for good.
    Permanent,
}

/// The fake drain: what each destination received.
#[derive(Debug, Default)]
pub struct FakeDrain {
    received: Mutex<BTreeMap<String, Vec<Vec<DrainRecord>>>>,
    failing: Mutex<BTreeMap<String, Failing>>,
}

/// The one fake the process installs (tests read it).
static INSTALLED: OnceLock<Arc<FakeDrain>> = OnceLock::new();

impl FakeDrain {
    /// An empty fake.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The fake the plugin installed in this process.
    #[must_use]
    pub fn installed() -> Arc<Self> {
        INSTALLED.get_or_init(|| Arc::new(Self::new())).clone()
    }

    /// The batches `name` received, oldest first.
    #[must_use]
    pub fn batches(&self, name: &str) -> Vec<Vec<DrainRecord>> {
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Every record `name` received, oldest batch first.
    #[must_use]
    pub fn records(&self, name: &str) -> Vec<DrainRecord> {
        self.batches(name).into_iter().flatten().collect()
    }

    /// Makes `name` fail (`Some`) or answer again (`None`).
    pub fn fail(&self, name: &str, how: Option<Failing>) {
        let mut failing = self.failing.lock().unwrap_or_else(PoisonError::into_inner);
        match how {
            Some(how) => failing.insert(name.to_owned(), how),
            None => failing.remove(name),
        };
    }

    fn failing(&self, name: &str, config: &Value) -> Option<Failing> {
        let set = self
            .failing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .copied();
        set.or(match config.get("fail").and_then(Value::as_str) {
            Some("transient") => Some(Failing::Transient),
            Some("permanent") => Some(Failing::Permanent),
            _ => None,
        })
    }
}

fn name_of(config: &Value) -> &str {
    config.get("name").and_then(Value::as_str).unwrap_or("")
}

#[async_trait]
impl LogDrain for FakeDrain {
    fn kind(&self) -> &'static str {
        "fake"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "minLength": 1 },
                "fail": { "enum": ["transient", "permanent"] }
            },
            "additionalProperties": false
        })
    }

    fn validate(&self, config: &Value) -> Result<(), String> {
        if name_of(config).is_empty() {
            return Err("a fake drain needs a name".into());
        }
        match config.get("fail") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::String(s)) if s == "transient" || s == "permanent" => Ok(()),
            Some(_) => Err("fail is transient or permanent".into()),
        }
    }

    async fn send(&self, config: &Value, records: &[DrainRecord]) -> Result<(), DrainError> {
        let name = name_of(config);
        match self.failing(name, config) {
            Some(Failing::Transient) => {
                return Err(DrainError::Transient(format!("{name} is down")));
            }
            Some(Failing::Permanent) => {
                return Err(DrainError::Permanent(format!("{name} refuses")));
            }
            None => {}
        }
        self.received
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name.to_owned())
            .or_default()
            .push(records.to_vec());
        Ok(())
    }

    async fn test(&self, config: &Value) -> Result<(), DrainError> {
        let name = name_of(config);
        match self.failing(name, config) {
            Some(Failing::Transient) => Err(DrainError::Transient(format!("{name} is down"))),
            Some(Failing::Permanent) => Err(DrainError::Permanent(format!("{name} refuses"))),
            None => Ok(()),
        }
    }
}

/// The plugin: registers the `fake` drain kind when enabled.
#[derive(Debug, Default)]
pub struct FakeDrainPlugin;

impl FakeDrainPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for FakeDrainPlugin {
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
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DRAIN_FAKE")
                .is_ok_and(|v| v == "1");
        if enabled {
            // Loopback installations only.
            ever_one_http_api::PublicUrl::loopback_only(
                cx.resources(),
                MANIFEST.id,
                "ONE_DRAIN_FAKE",
            )?;
            if let Some(drains) = cx.resources().get::<LogDrains>() {
                drains.register(FakeDrain::installed());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ever_one_logs_api::drain::{DrainError, DrainRecord, LogDrain};
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{Failing, FakeDrain};

    fn record(id: &str) -> DrainRecord {
        DrainRecord {
            id: id.into(),
            timestamp: OffsetDateTime::UNIX_EPOCH,
            level: "info".into(),
            source: "runtime".into(),
            message: Some("hello".into()),
            labels: BTreeMap::new(),
            attributes: None,
        }
    }

    #[tokio::test]
    async fn the_fake_keeps_batches_and_fails_on_demand() {
        let fake = FakeDrain::new();
        let config = json!({ "name": "a" });
        assert!(fake.validate(&config).is_ok());
        assert!(fake.validate(&json!({})).is_err());
        assert!(
            fake.validate(&json!({ "name": "a", "fail": "sometimes" }))
                .is_err()
        );
        fake.send(&config, &[record("1"), record("2")])
            .await
            .unwrap();
        fake.fail("a", Some(Failing::Transient));
        assert!(matches!(
            fake.send(&config, &[record("3")]).await,
            Err(DrainError::Transient(_))
        ));
        fake.fail("a", None);
        fake.send(&config, &[record("3")]).await.unwrap();
        let ids: Vec<String> = fake.records("a").into_iter().map(|r| r.id).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(fake.batches("a").len(), 2);
        assert!(matches!(
            fake.test(&json!({ "name": "b", "fail": "permanent" }))
                .await,
            Err(DrainError::Permanent(_))
        ));
    }
}
