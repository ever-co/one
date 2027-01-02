//! `provisioner-hetzner` — the Hetzner Cloud backend of the provisioner (spec 014; provisioning spec
//! §3.5; spec 015 decision 10).
//!
//! Serves the platform targets `hetzner-eu` / `hetzner-us` and any Hetzner project registered as a
//! target, each with its own token. Every machine is a VM guest (isolation `vm`). With
//! `{"provisioner-hetzner": {"enabled": true}}` the plugin registers the `hetzner` backend; each
//! target's settings live in its `config` (`api_url`, `token_env`, firewall names, the size map,
//! `env`, …), its token in the environment variable `token_env` names (default
//! `ONE_HETZNER_TOKEN`). A target without its token registers and answers `502 target_unauthorized`
//! naming the variable in the log. Not implemented: `deliver_enrollment` (Tailscale SSH as the
//! break-glass identity needs the tailnet). Without `enabled` the plugin registers nothing.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod api;
mod backend;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    Registrar, Registration,
};
use ever_one_provisioner_api::{
    BackendFactory, BackendRegistration, Isolation, Operation, ProviderKind, ProvisionError,
    Provisioner, ProvisionerBackends, TargetConfig,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub use api::{Api, Retry, map_error};
pub use backend::{HetznerBackend, TargetSettings, Timings};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("provisioner-hetzner"),
    name: "Hetzner provisioner",
    version: "0.2.0",
    description: "Hetzner Cloud target backend: a VM per instance (provisioning spec §3.5).",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    outbound_hosts: &["api.hetzner.cloud"],
    env: &[DEFAULT_TOKEN_ENV],
    storage: &[],
};

/// The backend name targets and policies use.
pub const BACKEND: &str = "hetzner";

/// The variable a target's token is read from unless its config names another.
pub const DEFAULT_TOKEN_ENV: &str = "ONE_HETZNER_TOKEN";

/// What the backend implements (spec 015 decision 10); the rest answers `501 not_implemented`.
pub const IMPLEMENTED: &[Operation] = &[
    Operation::Create,
    Operation::Start,
    Operation::Stop,
    Operation::Snapshot,
    Operation::Restore,
    Operation::Resize,
    Operation::Destroy,
    Operation::Status,
    Operation::AttachVolume,
    Operation::IsolateNetwork,
    Operation::Wait,
    Operation::ResolveImage,
    Operation::FindByLabels,
    Operation::Capacity,
    Operation::Verify,
    Operation::Price,
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG["provisioner-hetzner"]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// Register the backend (default `false`: the plugin stays inert).
    pub enabled: bool,
    /// Retries of retryable API errors (PS §3.4).
    pub retry: Retry,
    /// How often actions are polled (PS §3.5: 2 s).
    pub action_poll_ms: u64,
    /// An action's limit (PS §3.2: 120 s API + 180 s for `Running`).
    pub action_timeout_s: u64,
    /// A delete's limit (PS §3.2: 5 min).
    pub delete_timeout_s: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            retry: Retry::default(),
            action_poll_ms: 2000,
            action_timeout_s: 300,
            delete_timeout_s: 300,
        }
    }
}

impl Settings {
    /// Parses the settings (`null` = the defaults).
    ///
    /// # Errors
    /// [`PluginError::Config`] for an unknown key or a wrong type.
    pub fn parse(config: &Value) -> PluginResult<Self> {
        if config.is_null() {
            return Ok(Self::default());
        }
        let s: Self = serde_json::from_value(config.clone())
            .map_err(|e| PluginError::config(MANIFEST.id, e))?;
        if s.retry.attempts == 0 || s.action_poll_ms == 0 {
            return Err(PluginError::config(
                MANIFEST.id,
                "retry.attempts and action_poll_ms must be positive",
            ));
        }
        Ok(s)
    }
}

/// Builds one [`HetznerBackend`] per target.
#[derive(Debug, Clone)]
pub struct Factory {
    settings: Settings,
}

impl Factory {
    /// A factory with these plugin settings.
    #[must_use]
    pub const fn new(settings: Settings) -> Self {
        Self { settings }
    }
}

impl BackendFactory for Factory {
    fn for_target(&self, target: &TargetConfig) -> Result<Arc<dyn Provisioner>, ProvisionError> {
        let t: TargetSettings = if target.config.is_null() {
            TargetSettings::default()
        } else {
            serde_json::from_value(target.config.clone()).map_err(|e| {
                ProvisionError::InvalidRequest(format!("target {}: {e}", target.target_id))
            })?
        };
        if !matches!(t.env.as_str(), "dev" | "stage" | "prod") {
            return Err(ProvisionError::InvalidRequest(format!(
                "target {}: env must be dev, stage or prod",
                target.target_id
            )));
        }
        let token = target
            .credentials
            .as_ref()
            .and_then(|c| c["token"].as_str().map(str::to_owned))
            .or_else(|| {
                ever_one_plugin_api::env::operator_named(&MANIFEST, &t.token_env)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
        let http = ever_one_outbound::builder(&MANIFEST, [t.api_url.as_str()])
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| ProvisionError::Internal(format!("HTTP client: {e}")))?;
        let api = Api::new(
            http,
            &t.api_url,
            token,
            &t.token_env,
            self.settings.retry,
            Duration::from_millis(self.settings.action_poll_ms),
        );
        let timings = Timings {
            action: Duration::from_secs(self.settings.action_timeout_s),
            delete: Duration::from_secs(self.settings.delete_timeout_s),
        };
        Ok(Arc::new(HetznerBackend::new(api, target, t, timings)))
    }
}

/// The plugin.
#[derive(Debug, Default)]
pub struct HetznerProvisionerPlugin;

impl HetznerProvisionerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for HetznerProvisionerPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        Settings::parse(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "enabled": { "type": "boolean", "default": false },
                "retry": { "type": "object", "description": "attempts (6), base_ms (2000), cap_ms (60000)" },
                "action_poll_ms": { "type": "integer", "default": 2000 },
                "action_timeout_s": { "type": "integer", "default": 300 },
                "delete_timeout_s": { "type": "integer", "default": 300 }
            },
            "description": "Per-target settings go in provisioner.platform_targets[].config: api_url, token_env (default ONE_HETZNER_TOKEN), firewall_name, denyall_firewall_name, sentinel_ssh_key, enable_ipv4, enable_ipv6, project_server_limit, size_map, env, dns_resolvers"
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        if !settings.enabled {
            return Ok(());
        }
        let backends = cx.resources().require::<ProvisionerBackends>(MANIFEST.id)?;
        tracing::info!(
            implemented = IMPLEMENTED.len(),
            "provisioner-hetzner: backend registered"
        );
        backends.register(BackendRegistration {
            name: BACKEND.to_owned(),
            kind: ProviderKind::Hetzner,
            plugin: MANIFEST.id.as_str(),
            isolation_modes: vec![Isolation::Vm],
            implemented: IMPLEMENTED.to_vec(),
            factory: Arc::new(Factory::new(settings)),
        });
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use ever_one_plugin_api::{Plugin, PluginContext, Resources};
    use ever_one_provisioner_api::{Isolation, ProvisionerBackends};
    use serde_json::{Value, json};

    use super::{HetznerProvisionerPlugin, IMPLEMENTED, MANIFEST, Settings};

    async fn boot(config: Value) -> ProvisionerBackends {
        let backends = ProvisionerBackends::new();
        let cx = PluginContext::with_resources(
            MANIFEST.id,
            config,
            Resources::new().with(backends.clone()),
        );
        let plugin = HetznerProvisionerPlugin::new();
        plugin.configure(cx.config()).expect("configure");
        plugin.init(&cx).await.expect("init");
        backends
    }

    #[test]
    fn the_manifest_is_valid_and_settings_are_strict() {
        assert!(MANIFEST.id.is_valid());
        assert!(!Settings::parse(&Value::Null).expect("defaults").enabled);
        assert!(
            Settings::parse(&json!({ "token": "x" })).is_err(),
            "unknown key"
        );
        assert!(Settings::parse(&json!({ "action_poll_ms": 0 })).is_err());
        assert_eq!(MANIFEST.outbound_hosts, &["api.hetzner.cloud"]);
    }

    #[tokio::test]
    async fn disabled_by_default_registers_nothing() {
        assert_eq!(
            boot(Value::Null).await.list(),
            Vec::<ever_one_provisioner_api::BackendInfo>::new()
        );
    }

    #[tokio::test]
    async fn enabled_registers_a_vm_backend_with_its_operations() {
        let list = boot(json!({ "enabled": true })).await.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "hetzner");
        assert_eq!(list[0].isolation_modes, vec![Isolation::Vm]);
        assert_eq!(list[0].implemented.len(), IMPLEMENTED.len());
        assert!(
            !list[0].implemented.contains(&"deliver_enrollment"),
            "needs the tailnet"
        );
    }
}
