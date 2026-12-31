//! `kubernetes` — Kubernetes targets (spec 028 / H07).
//!
//! What this build holds:
//!
//! - **Attach** ([`attach`]): a workspace attaches a cluster with a kubeconfig (mode `token`).
//!   The kubeconfig is hardened (no command, plugin, file, proxy or unchecked certificate), the
//!   API server's address is resolved once and pinned (private addresses refused unless the
//!   installation allows them), the credential is sealed (`p_kubernetes.clusters`), and the
//!   cluster becomes a `kubernetes` target of the compute registry. The durable program
//!   `kubernetes.attach` connects, validates, discovers and activates it.
//! - **Validation** ([`validate`]): the version window and every permission of the published
//!   RBAC ([`rbac`], one table that also generates the YAML), each missing one named.
//! - **Discovery** ([`discover`], [`sweep`]): nodes, API groups, classes and operators, every 10
//!   minutes; the target's health, capabilities and capacity go to the registry, and three
//!   failed passes make it unreachable.
//!
//! Every action is on every surface: `/v1/actions` and MCP through the action registry, the
//! routes under `/v1/kubernetes`, `ever-one kubernetes`, topic `kubernetes`. The plugin depends
//! on no other plugin: the registry comes through `TargetDirectory`, the plan check through
//! `BillingGates`.
//!
//! - **Apply mode** ([`adapter`]): the `kubernetes` workload target. A resource placed on an
//!   attached cluster is rendered (`ever-one-k8s-render`) and applied with server-side apply into
//!   a namespace per project environment; it passes the compute conformance suite on a real
//!   cluster (the kube-sandbox).
//!
//! - **A discovery source** ([`discovery_source`], spec 080 / H59): source kind
//!   `kubernetes`, one place per attached cluster. A scan lists workloads, Helm releases (from
//!   their records' labels only), routes, scheduled jobs and volume claims with read-only list
//!   calls, as items of the kinds `k8s.workload`, `k8s.release`, `k8s.route`, `k8s.job` and
//!   `k8s.claim` (registered into the `ItemKinds` slot); adopting one changes nothing in the
//!   cluster.
//!
//! Not in this build yet (spec 028 status): agent and in-cluster modes, internal TLS, `GitOps`
//! targets, Helm charts, detach.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod actions;
pub mod adapter;
pub mod app_gateway;
mod attach;
mod connection;
mod detach;
mod discover;
mod discovery_source;
mod drift;
mod fleet_attach;
mod gitops;
mod gitops_adapter;
mod http;
mod manage;
mod operator_export;
mod preview;
pub mod rbac;
mod store;
mod sweep;
mod validate;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod sandbox_tests;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use ever_one_billing_api::BillingGates;
use ever_one_crypto::Sealer;
use ever_one_db::PgPool;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, Capability, JobHandler, Migration, MigrationSet, Plugin, PluginContext, PluginError,
    PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("kubernetes"),
    name: "Kubernetes",
    version: "0.1.0",
    description: "Attach Kubernetes clusters, check the access Ever One holds there, and discover what they offer.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    // `read` and `use` (placing resources) are member verbs; `manage` (attach, validate,
    // update) is for admins and owners.
    permissions: &["kubernetes:read", "kubernetes:use", "kubernetes:manage"],
    // Customer API servers are not declared hosts: they are reached under the public-address
    // rules (`ever-one-outbound`), at the address pinned at attach.
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_100_000,
        name: "clusters",
        sql: include_str!("../migrations/20261113100000_clusters.sql"),
    },
    Migration {
        version: 20_261_113_150_000,
        name: "ingress_namespaces",
        sql: include_str!("../migrations/20261113150000_ingress_namespaces.sql"),
    },
    Migration {
        version: 20_261_114_160_000,
        name: "gitops",
        sql: include_str!("../migrations/20261114160000_gitops.sql"),
    },
    Migration {
        version: 20_261_114_170_000,
        name: "proposals",
        sql: include_str!("../migrations/20261114170000_proposals.sql"),
    },
    Migration {
        version: 20_261_115_180_000,
        name: "platform_gitops",
        sql: include_str!("../migrations/20261115180000_platform_gitops.sql"),
    },
];

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `kubernetes`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    /// Allow API servers at private, loopback or shared addresses (a self-hosted installation
    /// next to its clusters); never at a link-local or cloud metadata address. Off by default.
    pub(crate) allow_private_api_servers: bool,
    /// The oldest Kubernetes minor version accepted (Q-H07-6).
    pub(crate) oldest_minor: u32,
    /// The newest minor version tested; newer ones are accepted with a warning.
    pub(crate) newest_minor: u32,
    /// How long one call to an API server may take, in seconds.
    pub(crate) timeout_seconds: u64,
    /// The ACME directory of the namespaced issuer `ever-one-acme` (decision 16), for clusters
    /// in `cert-manager` mode that name no `ClusterIssuer`. Unset: such clusters refuse routes
    /// with a host.
    pub(crate) acme: Option<AcmeSettings>,
}

/// An ACME directory for route certificates.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcmeSettings {
    /// The directory URL (`https://`).
    pub(crate) server: String,
    /// The account's contact address.
    pub(crate) email: String,
    /// The directory's CA (PEM), for a private ACME server.
    #[serde(default)]
    pub(crate) ca_pem: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            allow_private_api_servers: false,
            oldest_minor: 34,
            newest_minor: 37,
            timeout_seconds: 20,
            acme: None,
        }
    }
}

impl Settings {
    pub(crate) const fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_seconds)
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let parsed: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if let Some(acme) = &parsed.acme
        && (!acme.server.starts_with("https://") || !acme.email.contains('@'))
    {
        return Err(PluginError::config(
            MANIFEST.id,
            "acme.server is an https:// URL and acme.email an address",
        ));
    }
    if parsed.oldest_minor > parsed.newest_minor || !(1..=600).contains(&parsed.timeout_seconds) {
        return Err(PluginError::config(
            MANIFEST.id,
            "oldest_minor must not be above newest_minor, and timeout_seconds is 1 to 600",
        ));
    }
    Ok(parsed)
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) directory: TargetDirectory,
    pub(crate) gates: BillingGates,
    pub(crate) programs: Option<ever_one_programs::Starter>,
    pub(crate) settings: Arc<Settings>,
    /// `GitOps` targets' repositories, written through a workspace connection.
    pub(crate) writer: ever_one_vcs_api::RepoWriter,
    /// A resource's name and environment, for a `fleet-v1` target.
    pub(crate) specs: ever_one_resources_api::ResourceSpecs,
    /// Spec 021's render of a registered app, which a `fleet-v1` target proposes.
    pub(crate) fleet: ever_one_resources_api::fleet::FleetApps,
    /// Who is elevated staff: platform `GitOps` targets are theirs (decision 30).
    pub(crate) staff: ever_one_staff_api::Staff,
    /// A release's workload, for the render preview.
    pub(crate) catalog: ever_one_resources_api::slots::ResourceCatalog,
    /// The secrets backends: where the `openbao` one keeps its values, which the fleet's store
    /// reads an attached database's passwords from (spec 035 / H14).
    pub(crate) backends: ever_one_secrets_api::SecretsBackends,
    /// The secret values a `GitOps` target copies into the store its `ExternalSecret`s read,
    /// read just in time (spec 035 / H14).
    pub(crate) config: ever_one_secrets_api::config::ConfigResolver,
}

/// The plugin.
#[derive(Default)]
pub struct KubernetesPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl KubernetesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for KubernetesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_kubernetes",
            migrations: MIGRATIONS,
        })
    }

    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_kubernetes.clusters",
            column: "credential_sealed",
            key: &["target_id"],
            aad: "kubernetes:cluster:{target_id}",
            seals_plain: false,
        }]
    }

    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        vec![
            ever_one_programs::contribute(attach::Attach(self.deps.clone())),
            ever_one_programs::contribute(detach::Detach(self.deps.clone())),
        ]
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            directory: r.require::<TargetDirectory>(MANIFEST.id)?,
            gates: r.get::<BillingGates>().unwrap_or_default(),
            programs: r.get::<ever_one_programs::Starter>(),
            settings: Arc::new(settings(cx.config())?),
            writer: r.get::<ever_one_vcs_api::RepoWriter>().unwrap_or_default(),
            specs: r
                .get::<ever_one_resources_api::ResourceSpecs>()
                .unwrap_or_default(),
            fleet: r
                .get::<ever_one_resources_api::fleet::FleetApps>()
                .unwrap_or_default(),
            staff: r.get::<ever_one_staff_api::Staff>().unwrap_or_default(),
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            backends: r
                .get::<ever_one_secrets_api::SecretsBackends>()
                .unwrap_or_default(),
            config: r
                .get::<ever_one_secrets_api::config::ConfigResolver>()
                .unwrap_or_default(),
        };
        // Apply mode: the `kubernetes` workload target (spec 024's seam).
        if let Some(targets) = r.get::<ever_one_deploy_api::workload_target::WorkloadTargets>() {
            let adapter = Arc::new(
                adapter::KubernetesTarget::new(Arc::new(connection::Attached(self.deps.clone())))
                    .with_config(
                        r.get::<ever_one_secrets_api::config::ConfigResolver>()
                            .unwrap_or_default(),
                    ),
            );
            if let Some(hosts) = r.get::<ever_one_app_target_api::PrivateAppHosts>() {
                hosts
                    .register(adapter.clone())
                    .map_err(|e| PluginError::init(MANIFEST.id, e))?;
            }
            targets.register(adapter);
            // GitOps mode (decisions 27–29): releases proposed to a repository.
            targets.register(Arc::new(gitops_adapter::GitopsAdapter(self.deps.clone())));
        }
        // Builds (spec 032 / H11 decision 6): the attached clusters' clients for `builder-kubernetes`.
        if let Some(slot) = r.get::<ever_one_k8s_apply::attached::AttachedClusters>() {
            slot.set(Arc::new(connection::Attached(self.deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Discovery (spec 080 / H59): the attached clusters as places to scan, and the item
        // kinds a scan of one reports. Both slots exist whether or not the discovery plugin runs.
        if let Some(kinds) = r.get::<ever_one_discovery_api::ItemKinds>() {
            discovery_source::register_kinds(&kinds);
        }
        if let Some(sources) = r.get::<ever_one_discovery_api::Sources>() {
            sources.register(Arc::new(discovery_source::ClusterSource(self.deps.clone())));
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(sweep::Discover(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(drift::Checkup(d.clone())) as Arc<dyn JobHandler>,
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![sweep::schedule(), drift::schedule()]
    }
}

/// What the topic carries (spec 028 §5): never an address, a credential or a validation detail.
const CLUSTER_FIELDS: &[&str] = &[
    "id",
    "target_id",
    "name",
    "mode",
    "health",
    "version",
    "nodes_ready",
    "link_mode",
    "updated_at",
];

impl HttpSurface for KubernetesPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let actions: BTreeMap<&'static str, Arc<dyn Action>> = actions::all(&deps)
            .into_iter()
            .map(|a| (a.name(), a))
            .collect();
        http::router(http::Http {
            deps,
            actions: Arc::new(actions),
        })
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "kubernetes:",
            access: TopicAccess::Workspace {
                permission: "kubernetes:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("kubernetes.cluster_changed", CLUSTER_FIELDS),
            (drift::EVENT, drift::FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(super::MANIFEST.id.is_valid());
        assert!(
            super::MIGRATIONS
                .iter()
                .all(|m| m.sql.contains("p_kubernetes."))
        );
    }

    #[test]
    fn every_route_runs_a_described_action_and_takes_no_unknown_field() {
        let actions = super::actions::described();
        for action in &actions {
            assert_eq!(
                action.input_schema()["additionalProperties"],
                Value::Bool(false),
                "{} accepts unknown fields",
                action.name()
            );
            assert!(
                action.name().starts_with("kubernetes."),
                "{}",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            let op = &doc["paths"][format!("/v1/kubernetes{path}")][*method];
            assert_eq!(op["operationId"], *name, "{method} {path}");
            // Every `{name}` of the path is a path parameter, and never a query parameter.
            let params = op["parameters"].as_array().cloned().unwrap_or_default();
            for seg in path.split('/') {
                let Some(var) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
                    continue;
                };
                let found: Vec<&str> = params
                    .iter()
                    .filter(|p| p["name"] == var)
                    .filter_map(|p| p["in"].as_str())
                    .collect();
                assert_eq!(found, ["path"], "{method} {path}: `{var}`");
            }
        }
        // Every action has a route.
        for action in &actions {
            assert!(
                super::http::ROUTES
                    .iter()
                    .any(|(_, _, n)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
    }

    #[test]
    fn the_topic_never_carries_an_address_or_a_credential() {
        for (_, fields) in <super::KubernetesPlugin as ever_one_http_api::HttpSurface>::event_fields(
            &super::KubernetesPlugin::new(),
        ) {
            for forbidden in [
                "api_server",
                "api_address",
                "credential",
                "token",
                "validation",
                "facts",
            ] {
                assert!(!fields.contains(&forbidden), "{forbidden} is on the topic");
            }
        }
    }

    #[test]
    fn settings_are_checked_at_boot() {
        assert!(super::settings(&Value::Null).is_ok());
        assert!(super::settings(&json!({ "allow_private_api_servers": true })).is_ok());
        assert!(super::settings(&json!({ "oldest_minor": 40, "newest_minor": 37 })).is_err());
        assert!(super::settings(&json!({ "timeout_seconds": 0 })).is_err());
        assert!(super::settings(&json!({ "surprise": 1 })).is_err());
    }

    #[test]
    fn every_migration_file_is_registered() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".sql") {
                let logical = stem.split_once('_').map_or(stem, |(_, rest)| rest);
                assert!(
                    super::MIGRATIONS.iter().any(|m| m.name == logical),
                    "{name}"
                );
            }
        }
    }
}
