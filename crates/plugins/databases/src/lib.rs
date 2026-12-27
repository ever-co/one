//! `databases` — managed databases (spec 035 / H14).
//!
//! The plugin owns the `database` resource kind ([`kind::DATABASE`], decision 1), which replaces
//! the `resources` plugin's provisional one when both are present, and the `p_databases` schema
//! (plan §1). Engines are driver plugins in the [`EngineDrivers`] slot (`db-postgres`,
//! `db-fake`, …): this plugin depends on none of them, and none on it.
//!
//! What exists so far: the kind (compiled through its engine's driver), the schema, the engine
//! catalogue (`GET /v1/databases/engines`) and the licence rule at placement (decision 9:
//! `licence::LicenceCheck` in the `PlacementChecks` slot, acknowledgements under
//! `/v1/databases/licences`). Provisioning, roles, rotation, exposure and the rest follow.
//!
//! Permissions: `databases:read`, `databases:write`, `databases:delete`, `databases:reveal`
//! (showing a credential, audited; level `admin`), `databases:acknowledge` (accepting a
//! service-restricted licence for the workspace; level `admin`) and `databases:connect` (a
//! person's temporary login, decision 20; level `view-sensitive`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod backup_source;
mod bootstrap;
pub mod catalog_check;
pub mod create;
pub mod credentials;
pub mod engines;
mod ephemeral;
mod http;
pub mod kind;
pub mod licence;
mod operator;
mod ops;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_database_engine_api::EngineDrivers;
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_http_api::HttpSurface;
use ever_one_plugin_api::{
    Action, ActionRegistry, Capability, EventConsumer, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
};
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_resources_api::{PlacementChecks, ResourceKinds, ResourceSpecs, SpecChecks};
use ever_one_secrets_api::SecretsBackends;
use ever_one_tenancy::TenancyAuthorizer;
use sqlx::PgPool;

/// Reading databases and the engine catalogue.
pub const READ: &str = "databases:read";
/// Creating and changing databases.
pub const WRITE: &str = "databases:write";
/// Deleting databases.
pub const DELETE: &str = "databases:delete";
/// Showing a credential (audited).
pub const REVEAL: &str = "databases:reveal";
/// A person's temporary login (H18's `db shell`).
pub const CONNECT: &str = "databases:connect";
/// Accepting a service-restricted licence for the workspace (decision 9).
pub const ACKNOWLEDGE: &str = "databases:acknowledge";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("databases"),
    name: "Databases",
    version: "0.1.0",
    description: "Managed databases: the database resource kind, engines, roles, credentials and the licence policy.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::ProgramsRun,
    ],
    permissions: &[READ, WRITE, DELETE, REVEAL, CONNECT, ACKNOWLEDGE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[Migration {
    version: 20_261_116_200_000,
    name: "databases",
    sql: include_str!("../migrations/20261116200000_databases.sql"),
}];

/// The drivers the `database` kind compiles through: a kind's compile is a plain function, so it
/// reads the process-wide registry every driver registration also lands in.
pub(crate) fn drivers() -> &'static EngineDrivers {
    EngineDrivers::process()
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    drivers: EngineDrivers,
    /// Resources as they are now, for the credentials consumer.
    specs: ResourceSpecs,
    /// Environments and live resources by name, for a purge.
    catalog: ResourceCatalog,
    /// Every action, for `databases.create`'s call to `resources.create`.
    actions: ActionRegistry,
    /// Where credentials are written.
    backends: SecretsBackends,
    /// Where a database answers on a cluster, for its stored URLs.
    namespaces: ever_one_resources_api::ClusterNamespaces,
    /// Starts `databases.bootstrap`; `None` without the programs engine.
    starter: Option<ever_one_programs::Starter>,
    /// Runs a driver's ops in a database's process.
    runner: ops::Runner,
}

/// The plugin.
#[derive(Default)]
pub struct DatabasesPlugin {
    deps: OnceLock<Deps>,
}

impl DatabasesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The actions; without a pool (a plugin not started) the licence ones answer "not started".
    fn actions_with(drivers: EngineDrivers, pool: Option<PgPool>) -> Vec<Arc<dyn Action>> {
        vec![
            Arc::new(engines::EnginesList(drivers)),
            Arc::new(licence::Acknowledge(pool.clone())),
            Arc::new(licence::Acknowledged(pool)),
        ]
    }
}

#[async_trait]
impl Plugin for DatabasesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_databases",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    /// `databases:reveal` and `databases:acknowledge` need `admin`; `databases:connect` comes
    /// with `view-sensitive`, the level that reads sensitive data.
    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("reveal", "admin"),
            ("acknowledge", "admin"),
            ("connect", "view-sensitive"),
        ]
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps
            .get()
            .map(|d| {
                let mut all = Self::actions_with(d.drivers.clone(), Some(d.pool.clone()));
                all.push(Arc::new(create::Create {
                    actions: d.actions.clone(),
                    tenancy: d.tenancy.clone(),
                    backends: d.backends.clone(),
                    namespaces: d.namespaces.clone(),
                }));
                all.push(Arc::new(ephemeral::EphemeralCredential {
                    pool: d.pool.clone(),
                    tenancy: d.tenancy.clone(),
                    specs: d.specs.clone(),
                    runner: d.runner.clone(),
                    starter: d.starter.clone(),
                }));
                all
            })
            .unwrap_or_default()
    }

    /// `databases.credentials`: a database's missing credentials are made after it changes;
    /// `databases.bootstrap`: a rollout that succeeded starts its ops.
    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                let mut all = vec![Arc::new(credentials::Maker {
                    specs: d.specs.clone(),
                    catalog: d.catalog.clone(),
                    backends: d.backends.clone(),
                    namespaces: d.namespaces.clone(),
                }) as Arc<dyn EventConsumer>];
                if let Some(starter) = &d.starter {
                    all.push(Arc::new(bootstrap::Trigger {
                        pool: d.pool.clone(),
                        starter: starter.clone(),
                        specs: d.specs.clone(),
                    }));
                }
                all
            })
            .unwrap_or_default()
    }

    /// `databases.bootstrap` runs on the core's programs engine.
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Programs]
    }

    /// `databases.bootstrap` and `databases.ephemeral_revoke` (decision 20).
    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(bootstrap::Bootstrap {
                        specs: d.specs.clone(),
                        runner: d.runner.clone(),
                    }),
                    ever_one_programs::contribute(ephemeral::Revoke {
                        specs: d.specs.clone(),
                        runner: d.runner.clone(),
                    }),
                ]
            })
            .unwrap_or_default()
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        // `{"enabled": false}` turns the plugin off in a build that has it: the provisional kind
        // of the `resources` plugin stands in, as in a build without it.
        if !enabled(cx.config()) {
            return Ok(());
        }
        let r = cx.resources();
        let drivers = r.get::<EngineDrivers>().unwrap_or_default();
        if let Some(kinds) = r.get::<ResourceKinds>() {
            kinds
                .register(kind::DATABASE)
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        // Decisions 4, 5 and 25: a spec asks only for what its catalogue gives, and a new
        // database is refused a major past its end of life (Q-H14-7).
        if let Some(checks) = r.get::<SpecChecks>() {
            checks.install(Arc::new(catalog_check::CatalogCheck));
        }
        // Decision 9: a database's licence decides which targets may run it.
        if let Some(checks) = r.get::<PlacementChecks>() {
            checks.install(Arc::new(licence::LicenceCheck {
                pool: pool.clone(),
                targets: r.get::<TargetDirectory>().unwrap_or_default(),
            }));
            // Decision 11: on a cluster a database runs through its engine's operator.
            checks.install(Arc::new(operator::OperatorCheck {
                targets: r.get::<TargetDirectory>().unwrap_or_default(),
            }));
        }
        // Backups (spec 036 / H15): what a dump of a database needs.
        if let Some(sources) = r.get::<ever_one_backup_api::BackupSources>() {
            sources.register(Arc::new(backup_source::DatabaseSource {
                specs: r.get::<ResourceSpecs>().unwrap_or_default(),
                config: r
                    .get::<ever_one_secrets_api::config::ConfigResolver>()
                    .unwrap_or_default(),
                directory: r.get::<TargetDirectory>().unwrap_or_default(),
            }));
        }
        let _ = self.deps.set(Deps {
            pool,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            drivers,
            specs: r.get::<ResourceSpecs>().unwrap_or_default(),
            catalog: r.get::<ResourceCatalog>().unwrap_or_default(),
            actions: r.get::<ActionRegistry>().unwrap_or_default(),
            backends: r.get::<SecretsBackends>().unwrap_or_default(),
            namespaces: r
                .get::<ever_one_resources_api::ClusterNamespaces>()
                .unwrap_or_default(),
            starter: r.get::<ever_one_programs::Starter>(),
            runner: ops::Runner {
                targets: r
                    .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                    .unwrap_or_default(),
                directory: r.get::<TargetDirectory>().unwrap_or_default(),
                config: r
                    .get::<ever_one_secrets_api::config::ConfigResolver>()
                    .unwrap_or_default(),
            },
        });
        Ok(())
    }
}

impl HttpSurface for DatabasesPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        http::router(http::Http {
            acknowledge: Arc::new(licence::Acknowledge(Some(deps.pool.clone()))),
            acknowledged: Arc::new(licence::Acknowledged(Some(deps.pool.clone()))),
            pool: deps.pool,
            tenancy: deps.tenancy,
            engines: Arc::new(engines::EnginesList(deps.drivers)),
        })
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&Self::actions_with(EngineDrivers::new(), None))
    }
}

/// Whether the plugin's settings leave it on (the default).
fn enabled(config: &serde_json::Value) -> bool {
    config
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true)
}
