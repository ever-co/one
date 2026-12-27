//! `db-fake` — the fake database engine as a plugin (spec 035 / H14 decision 1: the second
//! provider of every verb). The engine itself, its in-memory server and the conformance harness
//! are the contract's [`ever_one_database_engine_api::testing`]; this plugin registers
//! [`FakeEngine`] in the `EngineDrivers` slot when enabled, so the `databases` plugin's
//! end-to-end tests have an engine.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_database_engine_api::DatabaseEngine;
use ever_one_plugin_api::PluginId;

pub use ever_one_database_engine_api::testing::{FakeEngine, FakeHarness, FakeServer, test_cx};

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("db-fake"),
    name: "Fake database engine (tests)",
    version: "0.1.0",
    description: "An in-memory database engine for tests and offline development.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_DB_FAKE"],
    storage: &[],
};

/// The plugin: registers [`FakeEngine`] in the `EngineDrivers` slot when enabled (`{"enabled":
/// true}` or `ONE_DB_FAKE=1`); off by default, so a production build never serves the fake.
#[derive(Debug, Default)]
pub struct FakeDbPlugin;

impl FakeDbPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for FakeDbPlugin {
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
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_DB_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(cx.resources(), MANIFEST.id, "ONE_DB_FAKE")?;
        let engine = FakeEngine::new()
            .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        if let Some(drivers) = cx
            .resources()
            .get::<ever_one_database_engine_api::EngineDrivers>()
        {
            let engine: Arc<dyn DatabaseEngine> = Arc::new(engine);
            drivers.register(&engine);
        }
        Ok(())
    }
}
