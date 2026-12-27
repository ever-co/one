//! Observability (spec 037 / H16): metrics, dashboards, alerts, uptime and events. Among its
//! parts: the `pg` metrics store: series and minute aggregates in the plugin's schema
//! (`p_observe`), installed in the [`MetricsStores`] slot unless another store is (a
//! Prometheus-compatible one), with hourly rollups and retention; metric
//! exports through the [`MetricPushers`] kinds, and the Prometheus scrape endpoint;
//! built-in and custom dashboards and the metrics query ([`dashboards`]); traffic top
//! lists and each workspace's client address mode ([`traffic`], [`settings`]); alert
//! rules, their evaluation, silences and acknowledgements ([`alerts`]).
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
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, HttpSurface, TopicAccess, TopicRule};
use ever_one_metrics_api::{MetricPushers, MetricsStores};
use ever_one_plugin_api::{
    Capability, JobHandler, Migration, MigrationSet, Plugin, PluginContext, PluginError, PluginId,
    PluginManifest, PluginResult, Registrar, Registration, Schedule,
};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

pub(crate) mod actions;
pub mod alerts;
pub mod dashboards;
pub mod events;
pub mod exports;
pub mod heartbeat;
pub mod rollup;
pub mod scrape;
pub mod settings;
pub mod store;
#[cfg(test)]
mod test_store;
pub mod traffic;
pub mod uptime;

pub use store::PgStore;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("observe"),
    name: "Observe",
    version: "0.1.0",
    description: "Metrics of every node, workload and database, kept and queried.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::ProgramsRun,
        Capability::SecretsRead,
    ],
    permissions: &["observe:read", "observe:write", "observe:manage"],
    outbound_hosts: &[],
    env: &["ONE_HEARTBEAT_URL"],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_124_100_000,
        name: "metrics",
        sql: include_str!("../migrations/20261124100000_metrics.sql"),
    },
    Migration {
        version: 20_261_128_120_000,
        name: "exports",
        sql: include_str!("../migrations/20261128120000_exports.sql"),
    },
    Migration {
        version: 20_261_128_130_000,
        name: "alerts",
        sql: include_str!("../migrations/20261128130000_alerts.sql"),
    },
    Migration {
        version: 20_261_129_100_000,
        name: "dashboards",
        sql: include_str!("../migrations/20261129100000_dashboards.sql"),
    },
    Migration {
        version: 20_261_129_120_000,
        name: "traffic_top",
        sql: include_str!("../migrations/20261129120000_traffic_top.sql"),
    },
    Migration {
        version: 20_261_129_140_000,
        name: "settings",
        sql: include_str!("../migrations/20261129140000_settings.sql"),
    },
    Migration {
        version: 20_261_201_130_000,
        name: "uptime",
        sql: include_str!("../migrations/20261201130000_uptime.sql"),
    },
    Migration {
        version: 20_261_201_150_000,
        name: "uptime_auto",
        sql: include_str!("../migrations/20261201150000_uptime_auto.sql"),
    },
    Migration {
        version: 20_261_201_170_000,
        name: "events",
        sql: include_str!("../migrations/20261201170000_events.sql"),
    },
];

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

fn api(e: sqlx::Error) -> ApiError {
    ApiError::from(pg(e))
}

/// What the plugin's routes, program and jobs share.
#[derive(Clone)]
pub(crate) struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    retention: rollup::Retention,
    stores: MetricsStores,
    pushers: MetricPushers,
    programs: Option<ever_one_programs::Starter>,
    /// What seals an export's secret.
    sealer: Option<Arc<ever_one_crypto::Sealer>>,
    /// A project dashboard's project.
    projects: ever_one_project_registry_api::ProjectDirectory,
    /// Each workspace's client address mode, also in the `ClientAddresses` slot.
    modes: Arc<settings::PgModes>,
    /// What counts log lines for a `log` rule (the `logs` plugin fills it).
    log_counts: ever_one_logs_api::count::LogCounts,
    /// The installation answers on loopback: uptime checks may reach `localhost`.
    loopback: bool,
    /// The resources and their releases, for the automatic production checks.
    catalog: ever_one_resources_api::slots::ResourceCatalog,
    /// The routes' generated hosts (the `domains` plugin), for the same.
    names: ever_one_edge_api::EdgeNames,
    /// The workspaces' node targets and their links: uptime checks run at nodes too.
    directory: ever_one_deploy_api::workload_target::TargetDirectory,
    /// One's dead-man switch, when set.
    heartbeat: Option<url::Url>,
}

impl Deps {
    /// One's probe role.
    fn probe(&self) -> uptime::probe::Probe {
        uptime::probe::Probe {
            loopback: self.loopback,
            sealer: self.sealer.clone(),
            nodes: Some(self.directory.clone()),
        }
    }
}

/// The plugin's settings: how long minutes and hours are kept.
/// The plugin's settings as written.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    minute_retention_days: Option<i64>,
    hour_retention_days: Option<i64>,
    /// One's dead-man switch; `ONE_HEARTBEAT_URL` when unset.
    heartbeat_url: Option<String>,
}

/// The plugin's settings: how long minutes and hours are kept, and the heartbeat URL.
fn settings(config: &Value) -> PluginResult<(rollup::Retention, Option<url::Url>)> {
    let written: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    let mut retention = rollup::Retention::default();
    if let Some(days) = written.minute_retention_days {
        retention.minute_retention_days = days;
    }
    if let Some(days) = written.hour_retention_days {
        retention.hour_retention_days = days;
    }
    let url = written
        .heartbeat_url
        .or_else(|| ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_HEARTBEAT_URL").ok())
        .filter(|u| !u.trim().is_empty())
        .map(|u| heartbeat::check(u.trim()))
        .transpose()
        .map_err(|e| PluginError::config(MANIFEST.id, e))?;
    Ok((retention, url))
}

/// The plugin.
#[derive(Default)]
pub struct ObservePlugin {
    deps: OnceLock<Deps>,
}

impl ObservePlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for ObservePlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// An export's secret, so `ever-one reseal` re-seals it under the current key.
    fn sealed_columns(&self) -> &'static [ever_one_plugin_api::SealedColumn] {
        &[ever_one_plugin_api::SealedColumn {
            table: "p_observe.exports",
            column: "secret_sealed",
            key: &["id"],
            aad: "observe-exports:{id}",
            seals_plain: false,
        }]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_observe",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let pool = r.require::<PgPool>(MANIFEST.id)?;
        let (retention, heartbeat) = settings(cx.config())?;
        let stores = r.get::<MetricsStores>().unwrap_or_default();
        if stores.get().is_none() {
            stores
                .install(Arc::new(PgStore::with_retention(pool.clone(), retention)))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        if let Some(events) = r.get::<ever_one_notify_api::NotifyEvents>() {
            alerts::declare(&events).map_err(|e| PluginError::config(MANIFEST.id, e))?;
            uptime::declare(&events).map_err(|e| PluginError::config(MANIFEST.id, e))?;
        }
        let modes = Arc::new(settings::PgModes::new(pool.clone()));
        if let Some(slot) = r.get::<ever_one_logs_api::address::ClientAddresses>() {
            slot.install(modes.clone())
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(Deps {
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            pool,
            retention,
            stores,
            pushers: r.get::<MetricPushers>().unwrap_or_default(),
            programs: r.get::<ever_one_programs::Starter>(),
            sealer: r.get::<Arc<ever_one_crypto::Sealer>>(),
            projects: r
                .get::<ever_one_project_registry_api::ProjectDirectory>()
                .unwrap_or_default(),
            modes,
            log_counts: r
                .get::<ever_one_logs_api::count::LogCounts>()
                .unwrap_or_default(),
            loopback: r
                .get::<ever_one_http_api::PublicUrl>()
                .is_some_and(|u| u.is_loopback()),
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            names: r.get::<ever_one_edge_api::EdgeNames>().unwrap_or_default(),
            directory: r
                .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                .unwrap_or_default(),
            heartbeat,
        });
        Ok(())
    }

    /// The observability actions: `/v1/actions`, MCP, the CLI and the assistant.
    fn actions(&self) -> Vec<Arc<dyn ever_one_plugin_api::Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    /// The events timeline's consumer.
    fn event_consumers(&self) -> Vec<Arc<dyn ever_one_plugin_api::EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![Arc::new(events::Consumer(d.pool.clone()))
                    as Arc<dyn ever_one_plugin_api::EventConsumer>]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                let mut all: Vec<Arc<dyn JobHandler>> = vec![
                    Arc::new(rollup::Rollup {
                        pool: d.pool.clone(),
                        retention: d.retention,
                    }) as Arc<dyn JobHandler>,
                    Arc::new(exports::Tick(d.clone())),
                    Arc::new(alerts::Tick(d.clone())),
                    Arc::new(uptime::Tick(d.clone())),
                    Arc::new(uptime::auto::Sweep(d.clone())),
                ];
                if let Some(url) = &d.heartbeat {
                    match heartbeat::Beat::new(d.pool.clone(), url.clone()) {
                        Ok(beat) => all.push(Arc::new(beat)),
                        Err(e) => tracing::warn!(error = %e, "observe: no heartbeat client"),
                    }
                }
                all
            })
            .unwrap_or_default()
    }

    /// Exports push and alerts are evaluated through programs.
    fn core_access(&self) -> &'static [ever_one_plugin_api::CoreAccess] {
        &[ever_one_plugin_api::CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ever_one_plugin_api::ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(exports::Push(d.clone())),
                    ever_one_programs::contribute(alerts::Evaluate(d.clone())),
                    ever_one_programs::contribute(uptime::Probe(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        let beat = self
            .deps
            .get()
            .is_some_and(|d| d.heartbeat.is_some())
            .then(|| Schedule {
                kind: heartbeat::JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            });
        let mut all = vec![
            Schedule {
                kind: rollup::ROLLUP_JOB,
                every: Duration::from_hours(1),
                payload: json!({}),
            },
            Schedule {
                kind: exports::TICK_JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            },
            Schedule {
                kind: alerts::TICK_JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            },
            Schedule {
                kind: uptime::TICK_JOB,
                every: Duration::from_mins(1),
                payload: json!({}),
            },
            Schedule {
                kind: uptime::auto::SWEEP_JOB,
                every: Duration::from_mins(10),
                payload: json!({}),
            },
        ];
        all.extend(beat);
        all
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for ObservePlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .merge(dashboards::routes())
            .merge(exports::routes())
            .merge(scrape::routes())
            .merge(alerts::api::routes())
            .merge(traffic::routes())
            .merge(settings::routes())
            .merge(uptime::api::routes())
            .merge(events::api::routes())
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "observe:",
            access: TopicAccess::Workspace {
                permission: "observe:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("observe.export_paused", &["export", "name", "error"]),
            ("alert.pending", alerts::FIELDS),
            ("alert.firing", alerts::FIELDS),
            ("alert.resolved", alerts::FIELDS),
            ("alert.flapping", alerts::FIELDS),
            ("alert.inactive", alerts::FIELDS),
            ("alert.silenced", alerts::FIELDS),
            (ever_one_notify_api::ACKNOWLEDGED_EVENT, alerts::ACK_FIELDS),
            ("observe.event", events::FIELDS),
            ("uptime.down", uptime::FIELDS),
            ("uptime.up", uptime::FIELDS),
        ]
    }
}
