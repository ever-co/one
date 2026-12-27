//! What a target can do (spec 024 decisions 7 and 7a): a closed set of keys. A document carrying a
//! key this module does not name is refused, so a typo never reads as a capability.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_false(b: &bool) -> bool {
    !*b
}

/// The network protocols a target carries to a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Protocols {
    /// Plain TCP ports.
    #[serde(default)]
    pub tcp: bool,
    /// UDP ports.
    #[serde(default)]
    pub udp: bool,
    /// HTTP routes.
    #[serde(default)]
    pub http: bool,
}

/// Which volumes a target holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum VolumeSupport {
    /// No persistent storage.
    #[default]
    None,
    /// Volumes that live on the machine running the process.
    Local,
    /// Volumes that follow a process between machines.
    Network,
}

impl VolumeSupport {
    /// Whether any volume can be mounted.
    #[must_use]
    pub const fn any(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// What a target can build (spec H11's key).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCapability {
    /// The build engine's name.
    pub engine: String,
    /// The architectures it builds for.
    #[serde(default)]
    pub arch: Vec<String>,
    /// How many builds run at once.
    #[serde(default)]
    pub slots: u32,
    /// Whether builds run without root.
    #[serde(default)]
    pub rootless: bool,
    /// The build cache's size.
    #[serde(default)]
    pub cache_gib: u32,
}

/// What a target can do. Adapters compute it from the target's facts; nothing else writes it.
///
/// The base keys (decision 7) serialise always, except the two that are optional by nature
/// (`max_replicas`, `kubernetes_version`). A key a later spec owns (decision 7a) is optional and
/// **skipped when absent**, so an adapter that does not report it serialises exactly as before,
/// and an absent key never reads as true.
///
/// Reading has two modes. [`Capabilities::parse`] is strict: what an adapter or a person writes
/// must name only known keys. [`Capabilities::parse_stored`] is lenient: a document stored by a
/// newer release may carry a key this release does not know, which is dropped (so it reads as
/// absent) instead of making the target unreadable during a rolling deploy or a rollback.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a closed set of independent yes-or-no capabilities, one key each on the wire"
)]
pub struct Capabilities {
    /// CPU architectures images may be built for (`x86_64`, `arm64`).
    #[serde(default)]
    pub arch: Vec<String>,
    /// The protocols that reach a process.
    #[serde(default)]
    pub protocols: Protocols,
    /// Whether a route can be reached from the internet.
    #[serde(default)]
    pub public_ingress: bool,
    /// Persistent storage.
    #[serde(default)]
    pub volumes: VolumeSupport,
    /// Whether processes can use a GPU.
    #[serde(default)]
    pub gpu: bool,
    /// Whether a privileged process is allowed.
    #[serde(default)]
    pub privileged_allowed: bool,
    /// The most replicas one process may have; absent means no stated limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_replicas: Option<u32>,
    /// The `exec` verb.
    #[serde(default)]
    pub exec: bool,
    /// The `logs` verb.
    #[serde(default)]
    pub logs: bool,
    /// The `metrics` verb.
    #[serde(default)]
    pub metrics: bool,
    /// Scheduled and one-off commands (the `run` verbs).
    #[serde(default)]
    pub jobs: bool,
    /// Whether processes run in a sandboxed runtime.
    #[serde(default)]
    pub sandboxed_runtime: bool,
    /// The cluster's version, on a Kubernetes target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubernetes_version: Option<String>,
    /// Where the target is (data residency).
    #[serde(default)]
    pub regions: Vec<String>,

    // ── Keys later specs own (decision 7a). Absent unless an adapter reports them. ──────────────
    /// Builds (spec H11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildCapability>,
    /// Commands on a schedule (spec H19).
    #[serde(default, skip_serializing_if = "is_false")]
    pub jobs_scheduled: bool,
    /// One-off commands (spec H19).
    #[serde(default, skip_serializing_if = "is_false")]
    pub jobs_one_off: bool,
    /// One-off commands inside a running process (spec H19).
    #[serde(default, skip_serializing_if = "is_false")]
    pub jobs_exec_mode: bool,
    /// Host tasks: commands run on the server itself, outside every container (spec H19
    /// decision 27), where its agent says it runs them.
    #[serde(default, skip_serializing_if = "is_false")]
    pub jobs_host_tasks: bool,
    /// The volume drivers present (spec H13).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_drivers: Vec<String>,
    /// Per-volume IO limits (spec H13).
    #[serde(default, skip_serializing_if = "is_false")]
    pub volume_io_limits: bool,
    /// Volume encryption at rest (spec H13).
    #[serde(default, skip_serializing_if = "is_false")]
    pub volume_encryption: bool,
    /// Mounting a host path (spec H13).
    #[serde(default, skip_serializing_if = "is_false")]
    pub bind_mounts: bool,
    /// How routes are published: `gateway`, `ingress` or `none` (spec H07).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_api: Option<String>,
    /// The route features the target's controller honours (spec H07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_features: Vec<String>,
    /// The modules a node's edge has beyond the stock proxy, as its agent reports them: `layer4`
    /// (TCP and UDP routes on node ports), `rate_limit` (spec H06 decision 16).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edge_modules: Vec<String>,
    /// The cluster's storage classes (spec H07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub storage_classes: Vec<String>,
    /// The storage classes many processes can write at once (spec H07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rwx_classes: Vec<String>,
    /// Volume snapshots (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub volume_snapshots: bool,
    /// Growing a volume in place (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub volume_expansion: bool,
    /// Scaling replicas by load (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub autoscaling: bool,
    /// The operators installed (spec H07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operators: Vec<String>,
    /// Network policies are enforced, as verified by a probe (specs H07, H30).
    #[serde(default, skip_serializing_if = "is_false")]
    pub network_policy_enforced: bool,
    /// Load balancers for TCP and UDP exposure (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub load_balancer: bool,
    /// IPv4 and IPv6 together (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dual_stack: bool,
    /// Applying manifests as written (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub raw_manifests: bool,
    /// Commands before and after a rollout (spec H07).
    #[serde(default, skip_serializing_if = "is_false")]
    pub release_commands: bool,
    /// Traffic between the cluster's nodes is encrypted by its network plugin, as discovery
    /// reports it (spec H07 decision 16; spec H30 states which environments require it).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cni_encryption: bool,
    /// The isolation levels the target offers (spec H30).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isolation_levels: Vec<String>,
    /// User namespaces (spec H30).
    #[serde(default, skip_serializing_if = "is_false")]
    pub user_namespaces: bool,
    /// The mandatory access control in force: `apparmor`, `selinux` or `none` (spec H30).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

impl Capabilities {
    /// Reads a stored capabilities document; a key outside the closed set is refused.
    ///
    /// # Errors
    /// What is wrong with the document.
    pub fn parse(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|e| format!("capabilities: {e}"))
    }

    /// Reads a document from the registry: unknown keys are dropped, and a document that still
    /// does not parse is a target that can do nothing.
    #[must_use]
    pub fn parse_stored(value: &Value) -> Self {
        if let Ok(known) = Self::parse(value) {
            return known;
        }
        let known_keys = Self::keys();
        let mut doc = value.as_object().cloned().unwrap_or_default();
        doc.retain(|key, _| known_keys.contains(key));
        for (nested, keep) in [
            ("protocols", &["tcp", "udp", "http"][..]),
            (
                "build",
                &["engine", "arch", "slots", "rootless", "cache_gib"][..],
            ),
        ] {
            if let Some(Value::Object(inner)) = doc.get_mut(nested) {
                inner.retain(|key, _| keep.contains(&key.as_str()));
            }
        }
        Self::parse(&Value::Object(doc)).unwrap_or_default()
    }

    /// Every key of the closed set, as the schema lists them.
    #[must_use]
    pub fn keys() -> Vec<String> {
        Self::json_schema()
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The document to store.
    #[must_use]
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Whether images for `arch` run here. A target that lists no architecture accepts none.
    #[must_use]
    pub fn runs_arch(&self, arch: &str) -> bool {
        self.arch.iter().any(|a| a == arch)
    }

    /// The JSON Schema of the closed set (2020-12 dialect, definitions under `$defs`), generated
    /// from these types: every key with its owner in its description, and no other key allowed.
    #[must_use]
    pub fn json_schema() -> Value {
        let mut defs = Vec::new();
        <Self as ToSchema>::schemas(&mut defs);
        let mut definitions = serde_json::Map::new();
        for (name, schema) in defs {
            definitions.insert(name, serde_json::to_value(schema).unwrap_or(Value::Null));
        }
        let mut root =
            serde_json::to_value(<Self as utoipa::PartialSchema>::schema()).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut root {
            map.insert(
                "$schema".into(),
                Value::from("https://json-schema.org/draft/2020-12/schema"),
            );
            map.insert("title".into(), Value::from("Ever One target capabilities"));
            map.insert("$defs".into(), Value::Object(definitions));
        }
        let text = root
            .to_string()
            .replace("#/components/schemas/", "#/$defs/");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}
