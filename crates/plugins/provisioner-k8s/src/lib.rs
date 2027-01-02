//! `provisioner-k8s` — the Kubernetes backend of the provisioner (spec 014; provisioning spec §3.8).
//!
//! One machine = one isolated guest per instance in the tenant's namespace `ever-one-t-<tenant>`:
//! by default a **`gVisor`-sandboxed pod** (`runtimeClassName: gvisor`, isolation `sandbox`); a
//! **`KubeVirt` VM** (`vm`) only where the target has `KubeVirt` and the effective policy or the
//! request asks for VM isolation. Plain `runc` pods are never used for agent
//! instances.
//!
//! **Scaffold.** With `{"provisioner-k8s": {"enabled": true}}` the plugin registers the
//! `k8s` backend with the isolation modes its settings offer and **no implemented operation**:
//! the provisioner answers `501 not_implemented` for every machine operation on a Kubernetes
//! target. The backend itself (namespaces, `StatefulSet`s, PVCs, network policies, the lost-node
//! path) is not implemented yet. Without `enabled` the plugin registers nothing.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_plugin_api::{
    Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_provisioner_api::{
    BackendFactory, BackendRegistration, Isolation, ProviderKind, ProvisionError, Provisioner,
    ProvisionerBackends, TargetConfig,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("provisioner-k8s"),
    name: "Kubernetes provisioner",
    version: "0.1.0",
    description: "Kubernetes target backend: a gVisor pod per instance by default, KubeVirt VMs on request (scaffold).",
    capabilities: &[],
    permissions: &[],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

/// The backend name targets and policies use.
pub const BACKEND: &str = "k8s";

/// The plugin's settings (`ONE_PLUGIN_CONFIG["provisioner-k8s"]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Register the backend (default `false`: the plugin stays inert).
    #[serde(default)]
    pub enabled: bool,
    /// The `RuntimeClass` agent pods run under (default `gvisor`, handler `runsc`).
    #[serde(default = "default_runtime_class")]
    pub runtime_class: String,
    /// Whether this installation's clusters have `KubeVirt`, so `vm` is offered (default `false`).
    #[serde(default)]
    pub kubevirt: bool,
    /// The isolation a Kubernetes placement gets when nothing asks for more (default `sandbox`).
    #[serde(default)]
    pub default_isolation: Isolation,
}

fn default_runtime_class() -> String {
    "gvisor".to_owned()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            runtime_class: default_runtime_class(),
            kubevirt: false,
            default_isolation: Isolation::Sandbox,
        }
    }
}

impl Settings {
    /// Parses and checks the settings (`null` = the defaults).
    ///
    /// # Errors
    /// [`PluginError::Config`] for an unknown key, an empty runtime class, or `vm` without
    /// `KubeVirt`.
    pub fn parse(config: &Value) -> PluginResult<Self> {
        let settings: Self = if config.is_null() {
            Self::default()
        } else {
            serde_json::from_value(config.clone())
                .map_err(|e| PluginError::config(MANIFEST.id, e))?
        };
        let class = settings.runtime_class.as_bytes();
        let valid_class = !class.is_empty()
            && class.len() <= 63
            && class
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'.');
        if !valid_class {
            return Err(PluginError::config(
                MANIFEST.id,
                "runtime_class must be a RuntimeClass name (lowercase letters, digits, '-', '.')",
            ));
        }
        if settings.default_isolation == Isolation::Vm && !settings.kubevirt {
            return Err(PluginError::config(
                MANIFEST.id,
                "default_isolation \"vm\" needs \"kubevirt\": true (without KubeVirt a Kubernetes target offers only sandbox; VM isolation goes to a Hetzner or Proxmox target through target policy)",
            ));
        }
        Ok(settings)
    }

    /// The isolation modes the backend offers: always `sandbox`, `vm` only with `KubeVirt`.
    #[must_use]
    pub fn isolation_modes(&self) -> Vec<Isolation> {
        if self.kubevirt {
            vec![Isolation::Sandbox, Isolation::Vm]
        } else {
            vec![Isolation::Sandbox]
        }
    }
}

/// One Kubernetes target's backend. Scaffold: every operation answers `NotImplemented`.
#[derive(Debug)]
struct Backend {
    #[allow(dead_code, reason = "read by the pod spec, not built yet")]
    settings: Settings,
}

impl Provisioner for Backend {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Kubernetes
    }
}

#[derive(Debug)]
struct Factory {
    settings: Settings,
}

impl BackendFactory for Factory {
    fn for_target(&self, _target: &TargetConfig) -> Result<Arc<dyn Provisioner>, ProvisionError> {
        Ok(Arc::new(Backend {
            settings: self.settings.clone(),
        }))
    }
}

/// The plugin.
#[derive(Debug, Default)]
pub struct K8sProvisionerPlugin;

impl K8sProvisionerPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Plugin for K8sProvisionerPlugin {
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
                "runtime_class": { "type": "string", "default": "gvisor" },
                "kubevirt": { "type": "boolean", "default": false },
                "default_isolation": { "enum": ["sandbox", "vm"], "default": "sandbox" }
            }
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = Settings::parse(cx.config())?;
        if !settings.enabled {
            return Ok(());
        }
        let backends = cx.resources().require::<ProvisionerBackends>(MANIFEST.id)?;
        tracing::info!(
            runtime_class = %settings.runtime_class,
            default_isolation = settings.default_isolation.as_str(),
            kubevirt = settings.kubevirt,
            "provisioner-k8s: backend registered (scaffold, nothing implemented yet)"
        );
        backends.register(BackendRegistration {
            name: BACKEND.to_owned(),
            kind: ProviderKind::Kubernetes,
            plugin: MANIFEST.id.as_str(),
            isolation_modes: settings.isolation_modes(),
            implemented: Vec::new(),
            factory: Arc::new(Factory { settings }),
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

    use super::{K8sProvisionerPlugin, MANIFEST, Settings};

    async fn boot(config: Value) -> ProvisionerBackends {
        let backends = ProvisionerBackends::new();
        let cx = PluginContext::with_resources(
            MANIFEST.id,
            config,
            Resources::new().with(backends.clone()),
        );
        let plugin = K8sProvisionerPlugin::new();
        plugin.configure(cx.config()).expect("configure");
        plugin.init(&cx).await.expect("init");
        backends
    }

    #[test]
    fn the_manifest_is_valid() {
        assert!(MANIFEST.id.is_valid());
        assert!(MANIFEST.capabilities.is_empty(), "a scaffold needs nothing");
    }

    /// The default is a `gVisor` pod per instance; `vm` only with `KubeVirt`.
    #[test]
    fn defaults_to_a_gvisor_sandbox() {
        let settings = Settings::parse(&Value::Null).expect("defaults");
        assert!(!settings.enabled);
        assert_eq!(settings.runtime_class, "gvisor");
        assert_eq!(settings.default_isolation, Isolation::Sandbox);
        assert_eq!(settings.isolation_modes(), vec![Isolation::Sandbox]);
    }

    #[test]
    fn vm_isolation_needs_kubevirt() {
        let refused = Settings::parse(&json!({ "default_isolation": "vm" }));
        assert!(refused.is_err(), "vm without KubeVirt must not boot");
        let settings =
            Settings::parse(&json!({ "kubevirt": true, "default_isolation": "vm" })).expect("ok");
        assert_eq!(
            settings.isolation_modes(),
            vec![Isolation::Sandbox, Isolation::Vm]
        );
        assert!(Settings::parse(&json!({ "runtime_class": "" })).is_err());
        assert!(Settings::parse(&json!({ "runtime_class": "Gvisor" })).is_err());
        assert!(
            Settings::parse(&json!({ "colour": "blue" })).is_err(),
            "unknown key"
        );
    }

    #[tokio::test]
    async fn disabled_by_default_registers_nothing() {
        assert_eq!(
            boot(Value::Null).await.list(),
            Vec::<ever_one_provisioner_api::BackendInfo>::new()
        );
        assert_eq!(
            boot(json!({ "enabled": false })).await.list(),
            Vec::<ever_one_provisioner_api::BackendInfo>::new()
        );
    }

    #[tokio::test]
    async fn enabled_registers_the_backend_with_nothing_implemented() {
        let backends = boot(json!({ "enabled": true })).await;
        let list = backends.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "k8s");
        assert_eq!(list[0].plugin, "provisioner-k8s");
        assert_eq!(list[0].isolation_modes, vec![Isolation::Sandbox]);
        assert_eq!(list[0].implemented, Vec::<&str>::new());
    }
}
