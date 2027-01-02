//! `provisioner-proxmox` — the Proxmox VE backend of the provisioner (spec 014; provisioning spec
//! §3.6; spec 015 decision 10).
//!
//! Drives any Proxmox VE ≥ 9 cluster registered as a target, with that cluster's own token, pool,
//! VMID range, storage and SDN zone in the target's `config`. Which tenants a target admits, and
//! which machines go there, is target policy (PS §2C). Every machine is a VM guest: cloned from
//! the pool's `ever-agent-base` template, bound by its SMBIOS serial, put on the agent `VNet` behind
//! the `ever-agent` security group, and given `enroll.toml` through the guest agent (PS §5.3). TLS to
//! the API is pinned to the cluster certificate's SHA-256 fingerprint. Credentials come from the
//! variables the target's config names (defaults `ONE_PROXMOX_TOKEN_ID`, `ONE_PROXMOX_TOKEN_SECRET`,
//! `ONE_PROXMOX_TLS_FINGERPRINT`). Setting up the pool, role, token and SDN zone on the Proxmox
//! cluster is the operator's work; nothing here does.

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

pub use api::{Api, Retry, map_error, parse_fingerprint, pinned_tls};
pub use backend::{ProxmoxBackend, TargetSettings, Timings, range};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("provisioner-proxmox"),
    name: "Proxmox provisioner",
    version: "0.2.0",
    description: "Proxmox VE target backend: a VM per instance (provisioning spec §3.6).",
    capabilities: &[Capability::HttpOutbound, Capability::SecretsRead],
    permissions: &[],
    // The API host is always the operator's (a cluster address), admitted from the target's config.
    outbound_hosts: &[],
    env: &[
        DEFAULT_TOKEN_ID_ENV,
        DEFAULT_TOKEN_SECRET_ENV,
        DEFAULT_FINGERPRINT_ENV,
    ],
    storage: &[],
};

/// The backend name targets and policies use.
pub const BACKEND: &str = "proxmox";

/// Default variable of the token id.
pub const DEFAULT_TOKEN_ID_ENV: &str = "ONE_PROXMOX_TOKEN_ID";
/// Default variable of the token secret.
pub const DEFAULT_TOKEN_SECRET_ENV: &str = "ONE_PROXMOX_TOKEN_SECRET";
/// Default variable of the pinned certificate fingerprint.
pub const DEFAULT_FINGERPRINT_ENV: &str = "ONE_PROXMOX_TLS_FINGERPRINT";

/// What the backend implements (spec 015 decision 10).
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
    Operation::DeliverEnrollment,
    Operation::Wait,
    Operation::ResolveImage,
    Operation::FindByLabels,
    Operation::Capacity,
    Operation::Verify,
    Operation::Price,
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG["provisioner-proxmox"]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// Register the backend (default `false`: the plugin stays inert).
    pub enabled: bool,
    /// Retries of retryable API errors (PS §3.4).
    pub retry: Retry,
    /// How often tasks and the guest agent are polled (PS §3.6: 2 s).
    pub task_poll_ms: u64,
    /// A task's limit.
    pub task_timeout_s: u64,
    /// A delete's limit (PS §3.2: 5 min).
    pub delete_timeout_s: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            retry: Retry::default(),
            task_poll_ms: 2000,
            task_timeout_s: 600,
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
        if s.retry.attempts == 0 || s.task_poll_ms == 0 {
            return Err(PluginError::config(
                MANIFEST.id,
                "retry.attempts and task_poll_ms must be positive",
            ));
        }
        Ok(s)
    }
}

fn env(name: &str) -> Option<String> {
    ever_one_plugin_api::env::operator_named(&MANIFEST, name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Builds one [`ProxmoxBackend`] per target.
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
        let t: TargetSettings = serde_json::from_value(target.config.clone()).map_err(|e| {
            ProvisionError::InvalidRequest(format!("target {}: {e}", target.target_id))
        })?;
        if !matches!(t.env.as_str(), "dev" | "stage" | "prod") {
            return Err(ProvisionError::InvalidRequest(format!(
                "target {}: env must be dev, stage or prod",
                target.target_id
            )));
        }
        if !t.api_url.starts_with("https://") {
            return Err(ProvisionError::InvalidRequest(format!(
                "target {}: api_url must be https://…/api2/json",
                target.target_id
            )));
        }
        backend::range(&t.vmid_range)?;
        backend::range(&t.templates_vmid_range)?;
        let creds = target.credentials.as_ref();
        let pick = |field: &str, var: &str| {
            creds
                .and_then(|c| c[field].as_str().map(str::to_owned))
                .or_else(|| env(var))
        };
        let token =
            pick("token_id", &t.token_id_env).zip(pick("token_secret", &t.token_secret_env));
        let fingerprint = pick("tls_fingerprint", &t.tls_fingerprint_env)
            .or_else(|| t.tls_fingerprint.clone())
            .ok_or_else(|| {
                ProvisionError::InvalidRequest(format!(
                    "target {}: no TLS fingerprint (set {} or tls_fingerprint)",
                    target.target_id, t.tls_fingerprint_env
                ))
            })?;
        let tls = pinned_tls(parse_fingerprint(&fingerprint)?)?;
        let http = ever_one_outbound::builder(&MANIFEST, [t.api_url.as_str()])
            .use_preconfigured_tls(tls)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| ProvisionError::Internal(format!("HTTP client: {e}")))?;
        let api = Api::new(
            http,
            &t.api_url,
            token,
            self.settings.retry,
            Duration::from_millis(self.settings.task_poll_ms),
        );
        let timings = Timings {
            task: Duration::from_secs(self.settings.task_timeout_s),
            delete: Duration::from_secs(self.settings.delete_timeout_s),
        };
        Ok(Arc::new(ProxmoxBackend::new(api, target, t, timings)))
    }
}

/// The plugin.
#[derive(Debug, Default)]
pub struct ProxmoxProvisionerPlugin;

impl ProxmoxProvisionerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for ProxmoxProvisionerPlugin {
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
                "task_poll_ms": { "type": "integer", "default": 2000 },
                "task_timeout_s": { "type": "integer", "default": 600 },
                "delete_timeout_s": { "type": "integer", "default": 300 }
            },
            "description": "Per-target settings go in provisioner.platform_targets[].config: api_url, token_id_env, token_secret_env, tls_fingerprint_env / tls_fingerprint, pool, vmid_range, templates_vmid_range, storage, sdn_zone, vnet, nodes, excluded_nodes, max_concurrent_vms, security_group, env"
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
            "provisioner-proxmox: backend registered"
        );
        backends.register(BackendRegistration {
            name: BACKEND.to_owned(),
            kind: ProviderKind::Proxmox,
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

    use super::{IMPLEMENTED, MANIFEST, ProxmoxProvisionerPlugin, Settings};

    async fn boot(config: Value) -> ProvisionerBackends {
        let backends = ProvisionerBackends::new();
        let cx = PluginContext::with_resources(
            MANIFEST.id,
            config,
            Resources::new().with(backends.clone()),
        );
        let plugin = ProxmoxProvisionerPlugin::new();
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
        assert_eq!(list[0].name, "proxmox");
        assert_eq!(list[0].isolation_modes, vec![Isolation::Vm]);
        assert_eq!(list[0].implemented.len(), IMPLEMENTED.len());
        assert!(
            list[0].implemented.contains(&"deliver_enrollment"),
            "the guest agent delivers :rejoin tokens"
        );
    }
}
