//! `db-postgres` — the PostgreSQL engine driver as a plugin (spec 035 / H14 decision 2, plan §4).
//!
//! [`PostgresEngine`] serves the `postgres` catalogue (`catalog.toml`: 15 to 18, flavours
//! `standard`, `postgis`, `vector` and `timescale`, upstream images by digest) and compiles a
//! database to a node workload. The plugin registers it in the `EngineDrivers` slot, so the
//! `databases` plugin's `database` kind compiles `engine: postgres` through it. On by default;
//! `{"enabled": false}` leaves it out.
//!
//! Like every driver it is pure: it opens no connection from One (decision 2).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod cluster;
pub mod engine;
pub mod roles;

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_database_engine_api::{DatabaseEngine, EngineDrivers};
use ever_one_plugin_api::PluginId;

pub use engine::PostgresEngine;

/// The manifest.
pub static MANIFEST: ever_one_plugin_api::PluginManifest = ever_one_plugin_api::PluginManifest {
    id: PluginId::new("db-postgres"),
    name: "PostgreSQL",
    version: "0.1.0",
    description: "The PostgreSQL database engine: its catalogue of versions and flavours, and a database compiled to a workload.",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The plugin: registers [`PostgresEngine`] in the `EngineDrivers` slot.
#[derive(Debug, Default)]
pub struct PostgresPlugin;

impl PostgresPlugin {
    /// A fresh plugin.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ever_one_plugin_api::Plugin for PostgresPlugin {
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
            .unwrap_or(true);
        if !enabled {
            return Ok(());
        }
        let engine = PostgresEngine::new()
            .map_err(|e| ever_one_plugin_api::PluginError::init(MANIFEST.id, e))?;
        if let Some(drivers) = cx.resources().get::<EngineDrivers>() {
            let engine: Arc<dyn DatabaseEngine> = Arc::new(engine);
            drivers.register(&engine);
        }
        Ok(())
    }
}
