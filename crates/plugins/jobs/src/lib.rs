//! `jobs` (spec 040 / H19): commands that run in a resource's release image and configuration.
//!
//! **One-off** commands: `jobs.run` starts the program
//! [`run::Run`] (`jobs.run`), which asks the target the resource is placed on to run the command
//! (`WorkloadTarget::run`, keyed by the run's id), follows it to its end and records how it ended
//! in `p_jobs.runs` with the last lines of its output. Runs are listed, read and canceled through
//! the same actions on REST (`/v1/jobs`), the CLI (`ever-one run`), MCP and the assistant. Events
//! `job.run.queued`, `job.run.started` and `job.run.ended` go to `jobs:<workspace>` and carry the
//! run's id, status and exit code, never a variable or its output.
//!
//! **Scheduled jobs** fire on their target (decision 7). Here, `jobs.sync`
//! ([`sync::SyncConsumer`]) keeps one row per job in `p_jobs.jobs`, as the resource's current
//! release defines it, and the report sink ([`reports::Reporter`], in the platform's
//! `JobReports` slot) keeps what the target reports of each attempt as a run row (trigger
//! `schedule`), one per run key, moved forward only, with the same `job.run.*` events.
//!
//! A run that ends moves its job's failure count and sends the job's events (`job.failed`,
//! `job.missed`, `job.recovered`, `job.succeeded`: [`outcome`]), which the notification catalogue
//! knows ([`notices`]). Every minute `jobs.watch` ([`watch`]) records the occurrences no report
//! came for, `missed` or `unknown`; every day `jobs.prune` ([`prune`]) keeps each job's history
//! to its retention.
//!
//! Kubernetes, modes and protection and server tasks come later; their table
//! (`p_jobs.host_task_flags`) exists already.

mod actions;
mod host_tasks;
mod http;
mod listing;
mod notices;
mod outcome;
mod prune;
mod reports;
pub mod run;
mod server_tasks;
mod store;
mod suspend;
mod sync;
mod watch;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_db::PgPool;
use ever_one_deploy_api::job_reports::JobReports;
use ever_one_deploy_api::workload_target::{TargetDirectory, WorkloadTargets};
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, Capability, CoreAccess, CronSchedule, EventConsumer, JobHandler, Migration,
    MigrationSet, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    ProgramDefinition, Registrar, Registration,
};
use ever_one_programs::Starter;
use ever_one_resources_api::ResourceSpecs;
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_tenancy::TenancyAuthorizer;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("jobs"),
    name: "Jobs",
    version: "0.1.0",
    description: "Runs commands in a resource's release image and configuration on the target it runs on, and keeps every run's history.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
        // `jobs.watch` each minute and `jobs.prune` each day (spec 040 decisions 22 and 23).
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    permissions: &[
        "jobs:read",
        "jobs:write",
        "jobs:run",
        "jobs:run-protected",
        "jobs:host-tasks",
    ],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_128_100_000,
        name: "jobs",
        sql: include_str!("../migrations/20261128100000_jobs.sql"),
    },
    Migration {
        version: 20_261_129_120_000,
        name: "jobs_rows",
        sql: include_str!("../migrations/20261129120000_jobs_rows.sql"),
    },
    Migration {
        version: 20_261_130_100_000,
        name: "jobs_watch",
        sql: include_str!("../migrations/20261130100000_jobs_watch.sql"),
    },
    Migration {
        version: 20_261_130_160_000,
        name: "jobs_suspend",
        sql: include_str!("../migrations/20261130160000_jobs_suspend.sql"),
    },
    Migration {
        version: 20_261_201_100_000,
        name: "jobs_server_tasks",
        sql: include_str!("../migrations/20261201100000_jobs_server_tasks.sql"),
    },
    Migration {
        version: 20_261_201_200_000,
        name: "jobs_host_tasks",
        sql: include_str!("../migrations/20261201200000_jobs_host_tasks.sql"),
    },
];

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) starter: Option<Starter>,
    pub(crate) specs: ResourceSpecs,
    pub(crate) catalog: ResourceCatalog,
    pub(crate) directory: TargetDirectory,
    pub(crate) targets: WorkloadTargets,
    pub(crate) pushes: suspend::PushLocks,
}

/// The plugin.
#[derive(Default)]
pub struct JobsPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl JobsPlugin {
    /// A plugin to compose.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for JobsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_jobs",
            migrations: MIGRATIONS,
        })
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            starter: r.get::<Starter>(),
            specs: r.get::<ResourceSpecs>().unwrap_or_default(),
            catalog: r.get::<ResourceCatalog>().unwrap_or_default(),
            directory: r.get::<TargetDirectory>().unwrap_or_default(),
            targets: r.get::<WorkloadTargets>().unwrap_or_default(),
            pushes: suspend::PushLocks::default(),
        };
        // What targets report of scheduled jobs becomes run rows (spec 040 decision 22).
        if let Some(reports) = r.get::<JobReports>() {
            reports
                .install(Arc::new(reports::Reporter(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // The job events in the notification catalogue (decision 25), when the server has it.
        if let Some(events) = r.get::<ever_one_notify_api::NotifyEvents>() {
            notices::declare(&events).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        // The workspace's Jobs page (spec 040 decision 30); the tab of a resource and the section
        // of a server sit in the pages of the plugins that own those.
        Ok(vec![registrar.page("/jobs")?])
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(sync::SyncConsumer(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(server_tasks::ServersConsumer(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(watch::Watch(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(prune::Prune(d.pool.clone())),
                    Arc::new(suspend::Push(d.clone())),
                    Arc::new(server_tasks::Tick(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn cron_schedules(&self) -> Vec<CronSchedule> {
        vec![
            watch::schedule(),
            prune::schedule(),
            suspend::schedule(),
            server_tasks::schedule(),
        ]
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| vec![ever_one_programs::contribute(run::Run::new(d.clone()))])
            .unwrap_or_default()
    }
}

impl HttpSurface for JobsPlugin {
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
            prefix: "jobs:",
            access: TopicAccess::Workspace {
                permission: "jobs:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("job.run.queued", store::EVENT_FIELDS),
            ("job.run.started", store::EVENT_FIELDS),
            ("job.run.ended", store::EVENT_FIELDS),
            ("job.failed", outcome::EVENT_FIELDS),
            ("job.missed", outcome::EVENT_FIELDS),
            ("job.recovered", outcome::EVENT_FIELDS),
            ("job.succeeded", outcome::EVENT_FIELDS),
            ("job.disabled", outcome::EVENT_FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use serde_json::Value;

    #[test]
    fn the_manifest_is_valid_and_owns_its_schema() {
        assert!(super::MANIFEST.id.is_valid());
        assert!(super::MIGRATIONS.iter().all(|m| m.sql.contains("p_jobs.")));
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("jobs:"))
        );
    }

    #[test]
    fn every_route_runs_a_described_action_and_takes_no_unknown_field() {
        let actions = super::actions::described();
        for action in &actions {
            assert_eq!(
                action.input_schema()["additionalProperties"],
                Value::Bool(false),
                "{}",
                action.name()
            );
            assert!(super::MANIFEST.permissions.contains(&action.permission()));
            assert!(
                super::http::ROUTES
                    .iter()
                    .any(|(_, _, n)| *n == action.name()),
                "{} has no route",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert_eq!(
                doc["paths"][format!("/v1/jobs{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
    }
}
