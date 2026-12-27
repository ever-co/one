//! `agent-runtime` — the agent runtime's platform side (spec 014; instance-agent spec).
//!
//! The runtime itself is a binary on every agent machine (`ever-instance-agent`, released signed
//! and baked into the base image). What Ever One
//! serves for it is its **release channel** (`GET /v1/runtime-releases` on the platform API, PS
//! §2A.3, IA §10.3) and the Runtime API contract, `instance-proto` (IA §0A), which the instance's
//! controller (Ever Ops) implements.
//!
//! The release channel, `GET /v1/runtime-releases` on the platform listener, answers the
//! releases this installation publishes (`agent-runtime.releases`, empty until the first signed
//! runtime release).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::routing::get;
use ever_one_http_api::HttpSurface;
use ever_one_platform_api::provisioner::RuntimeRelease;
use ever_one_platform_api::server::{Caller, json};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use serde::Deserialize;
use serde_json::{Value, json as json_value};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("agent-runtime"),
    name: "Agent runtime",
    version: "0.1.0",
    description: "The agent runtime's release channel and Runtime API contract (scaffold; the machine binary ships separately).",
    capabilities: &[Capability::PlatformApi],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The plugin's settings (`ONE_PLUGIN_CONFIG["agent-runtime"]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The runtime releases this installation publishes (IA §10.3), newest first.
    #[serde(default)]
    pub releases: Vec<RuntimeRelease>,
}

impl Settings {
    /// Parses the settings (`null` = the defaults).
    ///
    /// # Errors
    /// [`PluginError::Config`] for an unknown key.
    pub fn parse(config: &Value) -> PluginResult<Self> {
        if config.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
    }
}

/// The plugin.
#[derive(Debug, Default)]
pub struct AgentRuntimePlugin {
    releases: OnceLock<Arc<Vec<RuntimeRelease>>>,
}

impl AgentRuntimePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for AgentRuntimePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        Settings::parse(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json_value!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "releases": { "type": "array", "description": "published runtime releases: { version, url, sha256, minisig, stage, open_since }" }
            }
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        tracing::info!(
            releases = settings.releases.len(),
            "agent-runtime: started (release channel; the binary ships separately)"
        );
        let _ = self.releases.set(Arc::new(settings.releases));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for AgentRuntimePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> axum::Router {
        axum::Router::new()
    }

    /// `GET /v1/runtime-releases` (PS §2A.3, IA §10.3), for any authenticated caller.
    fn platform_router(&self) -> Option<axum::Router> {
        let releases = self.releases.get().cloned()?;
        Some(axum::Router::new().route(
            "/v1/runtime-releases",
            get(move |Caller(_caller): Caller| {
                let releases = releases.clone();
                async move { json(StatusCode::OK, releases.as_ref()) }
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::{Plugin, PluginContext};
    use serde_json::{Value, json};

    use super::{AgentRuntimePlugin, MANIFEST};

    #[tokio::test]
    async fn starts_and_refuses_unknown_settings() {
        assert!(MANIFEST.id.is_valid());
        let plugin = AgentRuntimePlugin::new();
        assert!(plugin.configure(&json!({ "nope": 1 })).is_err());
        plugin
            .init(&PluginContext::new(MANIFEST.id, Value::Null))
            .await
            .expect("init");
    }
}
