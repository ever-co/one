//! `deploy-flow` — one-flow Git deploy (spec 083 / H62): from "here is a repository" to "it runs at
//! this address", the same four calls on every surface: **detect → plan → create → follow**.
//!
//! The plugin depends on no other plugin. It reads a repository through the `RepoReader` slot
//! (filled by `sources`), decides what it is with `ever-one-build-detect`, asks every registered
//! pre-flight check through the `PreflightChecks` slot, and reaches other plugins only through
//! their actions, run as the person who asked (`compute.targets.capabilities`,
//! `compute.targets.list`, `sources.connections`, `resources.environments.list`).
//!
//! - **Flows** (`p_deploy_flow.flows`, `dfl_<ULID>`): the input (names, never values), the
//!   detection (conclusions, never file content), the findings, the plan and its hash. Events on
//!   topic `deploy-flow:<workspace>` (`deploy-flow.detected`, `deploy-flow.planned`) and an audit
//!   row, in the transaction of each write. `dfl_` resolves through `ObjectResolvers`.
//! - **Actions** (deviation D1, in the plugin's own namespace): `deploy-flow.detect`,
//!   `deploy-flow.plan`, `deploy-flow.get`, `deploy-flow.targets`, `deploy-flow.list`,
//!   `deploy-flow.search_public`, `deploy-flow.search_hosts`; REST under `/v1/deploy-flow`;
//!   MCP tools `deploy-flow__*`. Permission tokens `deploy-flow:read` (viewers and up) and
//!   `deploy-flow:create` (members and up; the create program needs it).
//! - **Checks** of its own: `variables.required` and `permissions` ([`checks`]).
//! - **Retention**: `deploy-flow.prune`, daily.
//!
//! - **Create** (`deploy-flow.create`, `POST /v1/deploy-flow/flows` with `Idempotency-Key`): the
//!   confirmed plan, recorded and started in one transaction, applied by the durable program
//!   `deploy-flow.create` ([`program`]) as a run on the creator's behalf (bounded by what they held
//!   at create, stopped when the key or session that created it ends); events
//!   `deploy-flow.started|step|succeeded|failed`. A flow is its creator's: only they plan it again,
//!   create it or retry it.
//!
//! Not in this build yet: `deploy-flow.diagnose`.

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
mod checks;
mod create;
mod detect;
mod errors;
mod http;
mod ids;
mod plan;
pub mod program;
mod prune;
mod search;
mod store;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_build_api::BuildExecutors;
use ever_one_build_detect::Preset;
use ever_one_core::{Authorizer, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_deploy_api::pipeline::{Builds, DeployRequests};
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_image_registry_api::RegistryReaders;
use ever_one_plugin_api::{
    Action, ActionRegistry, Capability, JobHandler, Migration, MigrationSet, Plugin, PluginContext,
    PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration, Schedule,
    SealedColumn,
};
use ever_one_plugin_api::{CoreAccess, ProgramDefinition};
use ever_one_preflight_api::{Explainers, PreflightChecks};
use ever_one_programs::Starter;
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::ObjectResolvers;
use ever_one_resources_api::slots::{ObjectRef, ObjectResolver};
use ever_one_tenancy::TenancyAuthorizer;
use ever_one_vcs_api::{RepoReader, VcsProviders};
use serde::Deserialize;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("deploy-flow"),
    name: "Deploy from Git",
    version: "0.1.0",
    description: "From a repository to a running app in one flow: detect, plan, create, follow.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::ProgramsRun,
    ],
    permissions: &["deploy-flow:read", "deploy-flow:create"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_200_000,
        name: "deploy_flow",
        sql: include_str!("../migrations/20261113200000_deploy_flow.sql"),
    },
    Migration {
        version: 20_261_114_100_000,
        name: "create",
        sql: include_str!("../migrations/20261114100000_create.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "review",
        sql: include_str!("../migrations/20261114120000_review.sql"),
    },
];

/// The plugin's settings (key `deploy-flow`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct Settings {
    /// Detections (and plans that read the repository again) each person may run a minute in a
    /// workspace (spec 083: 30, per person); 0 lifts the limit.
    pub(crate) detect_per_minute: u32,
    /// Public searches each person may run a minute in a workspace (60); 0 lifts the limit.
    pub(crate) search_per_minute: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            detect_per_minute: 30,
            search_per_minute: 60,
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    let parsed: Settings = if config.is_null() {
        Settings::default()
    } else {
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?
    };
    if parsed.detect_per_minute > 10_000 || parsed.search_per_minute > 10_000 {
        return Err(PluginError::config(
            MANIFEST.id,
            "detect_per_minute and search_per_minute are 0 (no limit) to 10000",
        ));
    }
    Ok(parsed)
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) actions: ActionRegistry,
    pub(crate) reader: RepoReader,
    pub(crate) checks: PreflightChecks,
    pub(crate) projects: ProjectDirectory,
    pub(crate) vcs: VcsProviders,
    pub(crate) presets: Arc<Vec<Preset>>,
    pub(crate) settings: Arc<Settings>,
    pub(crate) search_cache: search::Cache,
    /// The installation's key ring: given values wait sealed.
    pub(crate) sealer: Arc<ever_one_crypto::Sealer>,
    /// The deployment pipeline's single entry (H10).
    pub(crate) deploys: DeployRequests,
    /// The builders (H11): a Git kind deploys only with one.
    pub(crate) builds: Builds,
    /// The build executors (H11's contract): the builders each offers a workspace, read to say
    /// whether a target that does not build is served by one.
    pub(crate) executors: BuildExecutors,
    /// Starts and reads programs; `None` in a build that runs none.
    pub(crate) starter: Option<Starter>,
    /// What a failure was (H11's rules, the flow's own).
    pub(crate) explainers: Explainers,
    /// The workspace's registries (spec 029): a stack's plan asks which hosts of the images it
    /// runs by tag have one, which the stack build pins them through.
    pub(crate) registries: RegistryReaders,
}

/// `dfl_…` for the global id lookup.
struct Lookup(Deps);

#[async_trait]
impl ObjectResolver for Lookup {
    async fn resolve(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ObjectRef>, OneError> {
        if !ids::valid(id)
            || self
                .0
                .tenancy
                .authorize(principal, workspace, "deploy-flow:read")
                .await
                .is_err()
        {
            return Ok(None);
        }
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        Ok(store::get(&mut conn, workspace, id, false)
            .await?
            .map(|flow| ObjectRef {
                id: flow.id.clone(),
                kind: "deploy_flow".into(),
                name: flow.input["repository"]
                    .as_str()
                    .or_else(|| flow.input["detect"]["repository"].as_str())
                    .unwrap_or("deploy flow")
                    .to_owned(),
                project_id: None,
                path: format!("/deploy/flows/{}", flow.id),
                extra: json!({ "status": flow.status }),
            }))
    }
}

/// The plugin.
#[derive(Default)]
pub struct DeployFlowPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl DeployFlowPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for DeployFlowPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_deploy_flow",
            migrations: MIGRATIONS,
        })
    }

    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[SealedColumn {
            table: "p_deploy_flow.pending_values",
            column: "sealed",
            key: &["flow_id", "name"],
            aad: "deploy-flow:{flow_id}:{name}",
            seals_plain: false,
        }]
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(json!({
            "type": "object",
            "properties": {
                "detect_per_minute": { "type": "integer", "minimum": 0, "maximum": 10000,
                    "description": "Detections each person may run a minute in a workspace (default 30; 0 = no limit)." },
                "search_per_minute": { "type": "integer", "minimum": 0, "maximum": 10000,
                    "description": "Public searches each person may run a minute in a workspace (default 60; 0 = no limit)." }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let presets =
            ever_one_build_detect::builtin().map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            actions: r.require::<ActionRegistry>(MANIFEST.id)?,
            reader: r.get::<RepoReader>().unwrap_or_default(),
            checks: r.get::<PreflightChecks>().unwrap_or_default(),
            projects: r.get::<ProjectDirectory>().unwrap_or_default(),
            vcs: r.get::<VcsProviders>().unwrap_or_default(),
            presets: Arc::new(presets),
            settings: Arc::new(settings(cx.config())?),
            search_cache: search::Cache::default(),
            sealer: r.require::<Arc<ever_one_crypto::Sealer>>(MANIFEST.id)?,
            deploys: r.get::<DeployRequests>().unwrap_or_default(),
            builds: r.get::<Builds>().unwrap_or_default(),
            executors: r.get::<BuildExecutors>().unwrap_or_default(),
            starter: r.get::<Starter>(),
            explainers: r.get::<Explainers>().unwrap_or_default(),
            registries: r.get::<RegistryReaders>().unwrap_or_default(),
        };
        deps.checks.register(Arc::new(checks::VariablesRequired));
        deps.checks.register(Arc::new(checks::PipelineReady {
            deploys: deps.deploys.clone(),
            builds: deps.builds.clone(),
        }));
        deps.checks.register(Arc::new(checks::Permissions {
            actions: deps.actions.clone(),
            grants: Arc::new(deps.tenancy.clone()),
        }));
        r.require::<ObjectResolvers>(MANIFEST.id)?
            .register(ids::FLOW, Arc::new(Lookup(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }

    /// The create program runs on the program engine (spec 023); `detect` counts each person's
    /// calls in the core's limiter (`one_rate_limits`, through `ever_one_auth::rate`).
    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs, CoreAccess::RateLimits]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        vec![ever_one_programs::contribute(program::CreateProgram::new(
            Arc::new(program::Live(self.deps.clone())),
        ))]
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(prune::Prune(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        prune::schedules()
    }
}

impl HttpSurface for DeployFlowPlugin {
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
            prefix: "deploy-flow:",
            access: TopicAccess::Workspace {
                permission: "deploy-flow:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            (store::DETECTED, store::FLOW_FIELDS),
            (store::PLANNED, store::FLOW_FIELDS),
            (store::STARTED, store::FLOW_FIELDS),
            (store::STEP, store::FLOW_FIELDS),
            (store::SUCCEEDED, store::FLOW_FIELDS),
            (store::FAILED, store::FLOW_FIELDS),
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
                .all(|m| m.sql.contains("p_deploy_flow."))
        );
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("deploy-flow:"))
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
                action.name().starts_with("deploy-flow."),
                "{}",
                action.name()
            );
            assert!(
                super::MANIFEST.permissions.contains(&action.permission()),
                "{} needs an undeclared permission",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            assert_eq!(
                doc["paths"][format!("/v1/deploy-flow{path}")][*method]["operationId"],
                *name,
                "{method} {path}"
            );
        }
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
    fn the_topic_carries_states_never_inputs() {
        use ever_one_http_api::HttpSurface;
        let plugin = super::DeployFlowPlugin::new();
        for (event, allowed) in plugin.event_fields() {
            for forbidden in [
                "input",
                "detection",
                "plan",
                "findings",
                "variables",
                "repository",
            ] {
                assert!(!allowed.contains(&forbidden), "{event} carries {forbidden}");
            }
            assert!(allowed.contains(&"id"), "{event}");
        }
    }

    #[test]
    fn settings_are_checked_at_boot() {
        assert_eq!(super::settings(&Value::Null).unwrap().detect_per_minute, 30);
        assert_eq!(super::settings(&Value::Null).unwrap().search_per_minute, 60);
        assert!(super::settings(&json!({ "detect_per_minute": 0 })).is_ok());
        assert!(super::settings(&json!({ "detect_per_minute": 10_001 })).is_err());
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
