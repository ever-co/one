//! `flows` — operations workflows (spec 082 / H61): deploy, back up, check, roll back, on a push,
//! a schedule or an incident.
//!
//! A workflow is a `ever-flow/v1` document (`ever_one_flow_api::doc`). This plugin owns the
//! definitions and their surfaces, and knows almost no kind by name: every step and trigger kind
//! is a registration into the `FlowSteps` and `FlowTriggers` slots by the plugin that owns the
//! capability, so removing a plugin removes its kinds, and a stored workflow that uses one reads
//! "needs plugin …".
//!
//! Built so far:
//!
//! - **Definitions with versions** (`p_flows.workflows`, `p_flows.versions`): `flows.save` checks
//!   a document against the registered kinds and the saver's permissions (a run will act with
//!   them), stores its canonical form, and makes a version only when the hash changed. The
//!   current version's trigger rows (`p_flows.triggers`) are rebuilt on every save; a `webhook`
//!   trigger gets a hook (`p_flows.hooks`) whose secret is shown once and kept sealed.
//! - `flows.validate`, `flows.get`, `flows.list`, `flows.versions.list|get`, `flows.pause`,
//!   `flows.resume`, `flows.delete` (soft), `flows.export` (JSON or YAML), `flows.import`,
//!   `flows.kinds`, `flows.templates.list`; the routes under `/v1/flows`; the ids `wfl_`, `wfr_`,
//!   `wfh_`, `wft_` in the global lookup.
//! - **Events** on topic `flows:<workspace>` through the outbox, in the transaction of the write
//!   they announce, with an audit row: `flows.saved`, `flows.paused`, `flows.resumed`,
//!   `flows.deleted`.
//! - The trigger kinds it owns: `manual` and `webhook`.
//!
//! - **Runs**: the `flows.run` program, the `if`, `run_workflow` and `approve` steps.
//! - **Event triggers**: the durable consumer `flows.triggers`, debounce buckets and the
//!   `flows.fire` program, holds, the workspace limit (`max_concurrent_runs`) and the concurrency
//!   rules; every run a trigger starts goes through `runs::start_triggered` (`triggers`). A
//!   trigger takes only the events committed once it listened (`p_flows.triggers.listening_since`:
//!   the save that made or changed it, its workflow's latest resume), however late one comes; one
//!   committed before that, once its workflow existed, is recorded `skipped` (`trigger_changed`,
//!   `workflow_resumed`). Each side's time is when its transaction began, not when it committed.
//! - **The trigger inbox**: the consumer only records each event in its
//!   workspace's inbox, and the workspace's `flows.inbox` program takes them in order, so a burst
//!   in one workspace delays no other's triggers; the repeats of a skipped or refused run gather
//!   into it with a count (`inbox`).
//! - **Schedules**: the trigger kind `schedule` (a cron expression in an IANA zone,
//!   `ever_one_schedule_api`) and the job `flows.schedule_due`, every minute (`schedule`).
//! - **Webhooks**: a webhook trigger's address `POST /v1/hooks/flows/{hook}` on the
//!   root router (a signed timestamp and body, one run per delivery, 60 calls a minute) and
//!   `flows.hooks.rotate` (`hooks`).
//!
//! Not in this build yet: the console, CLI and docs.
//!
//! Permission tokens: `flows:read` (viewers and up), `flows:write` (members and up), `flows:run`
//! and `flows:approve` (admins and owners by default; a custom role can grant them).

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
mod check;
mod engine_kinds;
mod env;
mod errors;
mod hooks;
mod http;
mod ids;
mod inbox;
mod kinds;
mod reach;
mod resolve;
mod run;
mod runs;
mod save;
mod schedule;
mod store;
mod triggers;
mod values;
mod watch;

#[cfg(feature = "harness")]
pub mod harness;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_crypto::Sealer;
use ever_one_db::PgPool;
use ever_one_flow_api::{FlowSteps, FlowTemplates, FlowTriggers, Holds};
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, ActionRegistry, Capability, CoreAccess, EventConsumer, JobHandler, Migration,
    MigrationSet, Plugin, PluginContext, PluginError, PluginId, PluginManifest, PluginResult,
    ProgramDefinition, Registrar, Registration, Schedule, SealedColumn,
};
use ever_one_programs::Starter;
use ever_one_resources_api::ObjectResolvers;
use ever_one_secrets_api::config::ConfigResolver;
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("flows"),
    name: "Workflows",
    version: "0.1.0",
    description: "Describe what should happen and when: deploy, back up, check and roll back, on a push, a schedule or an incident.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::PluginRoute,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
        // `flows.schedule_due`, every minute.
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
    ],
    // `read` is a viewer's verb and `write` a member's; running and approving are for admins and
    // owners unless a custom role grants them.
    permissions: &["flows:read", "flows:write", "flows:run", "flows:approve"],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_113_180_000,
        name: "flows",
        sql: include_str!("../migrations/20261113180000_flows.sql"),
    },
    Migration {
        version: 20_261_113_190_000,
        name: "saved_limits",
        sql: include_str!("../migrations/20261113190000_saved_limits.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "saved_with_key",
        sql: include_str!("../migrations/20261114120000_saved_with_key.sql"),
    },
    Migration {
        version: 20_261_114_130_000,
        name: "hook_creator",
        sql: include_str!("../migrations/20261114130000_hook_creator.sql"),
    },
    Migration {
        version: 20_261_114_140_000,
        name: "work_may_run",
        sql: include_str!("../migrations/20261114140000_work_may_run.sql"),
    },
    Migration {
        version: 20_261_115_120_000,
        name: "work_watched",
        sql: include_str!("../migrations/20261115120000_work_watched.sql"),
    },
    Migration {
        version: 20_261_115_130_000,
        name: "shown_outputs",
        sql: include_str!("../migrations/20261115130000_shown_outputs.sql"),
    },
    Migration {
        version: 20_261_115_140_000,
        name: "shown_inputs",
        sql: include_str!("../migrations/20261115140000_shown_inputs.sql"),
    },
    Migration {
        version: 20_261_115_150_000,
        name: "deliveries",
        sql: include_str!("../migrations/20261115150000_deliveries.sql"),
    },
    Migration {
        version: 20_261_115_160_000,
        name: "bucket_trigger",
        sql: include_str!("../migrations/20261115160000_bucket_trigger.sql"),
    },
    Migration {
        version: 20_261_121_120_000,
        name: "hook_calls",
        sql: include_str!("../migrations/20261121120000_hook_calls.sql"),
    },
    Migration {
        version: 20_261_121_130_000,
        name: "hook_failures_per_hook",
        sql: include_str!("../migrations/20261121130000_hook_failures_per_hook.sql"),
    },
    Migration {
        version: 20_261_122_120_000,
        name: "trigger_inbox",
        sql: include_str!("../migrations/20261122120000_trigger_inbox.sql"),
    },
    Migration {
        version: 20_261_122_180_000,
        name: "gathered_deliveries",
        sql: include_str!("../migrations/20261122180000_gathered_deliveries.sql"),
    },
    Migration {
        version: 20_261_122_200_000,
        name: "gathered_at",
        sql: include_str!("../migrations/20261122200000_gathered_at.sql"),
    },
    Migration {
        version: 20_261_123_120_000,
        name: "attempt_targets",
        sql: include_str!("../migrations/20261123120000_attempt_targets.sql"),
    },
    Migration {
        version: 20_261_123_130_000,
        name: "trigger_listening_since",
        sql: include_str!("../migrations/20261123130000_trigger_listening_since.sql"),
    },
    Migration {
        version: 20_261_123_140_000,
        name: "trigger_listening_backfill",
        sql: include_str!("../migrations/20261123140000_trigger_listening_backfill.sql"),
    },
    Migration {
        version: 20_261_124_120_000,
        name: "shown_trigger",
        sql: include_str!("../migrations/20261124120000_shown_trigger.sql"),
    },
    Migration {
        version: 20_261_124_130_000,
        name: "key_open",
        sql: include_str!("../migrations/20261124130000_key_open.sql"),
    },
    Migration {
        version: 20_261_125_120_000,
        name: "trigger_identity",
        sql: include_str!("../migrations/20261125120000_trigger_identity.sql"),
    },
    Migration {
        version: 20_261_125_130_000,
        name: "run_origin",
        sql: include_str!("../migrations/20261125130000_run_origin.sql"),
    },
];

/// How many runs a workspace may have acting at once unless the settings say otherwise (plan
/// §7.3, D5).
pub(crate) const MAX_CONCURRENT_RUNS: u32 = 5;

/// The plugin's settings (`ONE_PLUGIN_CONFIG`, key `flows`): how many runs a workspace may have
/// acting at once (plan §7.3, D5; H24's quota takes its place when it lands): a run queued behind
/// a run of its own workflow, or waiting on an approval, does not act (Q-H61-6). Past it, a run a
/// trigger starts is recorded `skipped` (`workspace_limit`) and a run by hand answers 429, unless
/// its workflow already has a run acting: it then only queues behind it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    #[serde(default = "max_concurrent_runs")]
    pub(crate) max_concurrent_runs: u32,
}

fn max_concurrent_runs() -> u32 {
    MAX_CONCURRENT_RUNS
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_concurrent_runs: MAX_CONCURRENT_RUNS,
        }
    }
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    let settings: Settings =
        serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))?;
    if settings.max_concurrent_runs == 0 {
        return Err(PluginError::config(
            MANIFEST.id,
            "max_concurrent_runs must be at least 1",
        ));
    }
    Ok(settings)
}

/// What the plugin's parts share.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) actions: ActionRegistry,
    pub(crate) sealer: Arc<Sealer>,
    pub(crate) steps: FlowSteps,
    pub(crate) triggers: FlowTriggers,
    pub(crate) templates: FlowTemplates,
    /// Hold providers: the trigger consumer and `flows.fire` ask them about a subject.
    pub(crate) holds: Holds,
    /// Starts, signals and reads programs (runs are `flows.run` programs).
    pub(crate) starter: Starter,
    /// The configuration resolver, to know the secret values a step could see (redaction).
    pub(crate) config: Option<ConfigResolver>,
    /// Each running step attempt's log filter, for a short while.
    pub(crate) filters: env::FilterCache,
    /// How many runs a workspace may have acting at once (`max_concurrent_runs`).
    pub(crate) max_runs: i64,
    /// What the run program's phases may take (shorter in a harness test).
    pub(crate) limits: run::StepLimits,
    /// What a step filter's redactors may be built from, and how long reading and building each
    /// part may take (shorter in a harness test).
    pub(crate) redact: values::RedactLimits,
}

/// The plugin.
#[derive(Default)]
pub struct FlowsPlugin {
    deps: Arc<OnceLock<Deps>>,
}

impl FlowsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FlowsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        // Runs are durable programs: started, signalled and stepped in this plugin's transactions.
        &[CoreAccess::Programs]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_flows",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    fn config_schema(&self) -> Option<Value> {
        Some(serde_json::json!({
            "type": "object",
            "properties": {
                "max_concurrent_runs": {
                    "type": "integer", "minimum": 1, "default": MAX_CONCURRENT_RUNS,
                    "description": "How many runs a workspace may have acting at once (a run queued behind a run of its own workflow, or waiting on an approval, does not count); past it a triggered run is skipped (workspace_limit) and a run by hand answers 429, unless its workflow already has a run acting, behind which it queues."
                }
            },
            "additionalProperties": false
        }))
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let settings = settings(cx.config())?;
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            actions: r.require::<ActionRegistry>(MANIFEST.id)?,
            sealer: r.require::<Arc<Sealer>>(MANIFEST.id)?,
            steps: r.require::<FlowSteps>(MANIFEST.id)?,
            triggers: r.require::<FlowTriggers>(MANIFEST.id)?,
            templates: r.require::<FlowTemplates>(MANIFEST.id)?,
            holds: r.require::<Holds>(MANIFEST.id)?,
            starter: r.require::<Starter>(MANIFEST.id)?,
            config: r.get::<ConfigResolver>(),
            filters: env::FilterCache::default(),
            max_runs: i64::from(settings.max_concurrent_runs),
            limits: run::StepLimits::DEFAULT,
            redact: values::RedactLimits::DEFAULT,
        };
        kinds::register(&deps.triggers);
        engine_kinds::register(&deps.steps);
        let lookups = r.require::<ObjectResolvers>(MANIFEST.id)?;
        for prefix in [ids::WORKFLOW, ids::RUN, ids::HOOK, ids::TEMPLATE] {
            lookups
                .register(
                    prefix,
                    Arc::new(resolve::Lookup {
                        deps: deps.clone(),
                        prefix,
                    }),
                )
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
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

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(run::RunProgram(d.clone())),
                    ever_one_programs::contribute(watch::WatchProgram(d.clone())),
                    ever_one_programs::contribute(triggers::FireProgram(d.clone())),
                    ever_one_programs::contribute(inbox::InboxProgram(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(triggers::TriggerConsumer(d.clone())) as Arc<dyn EventConsumer>])
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| vec![Arc::new(schedule::Due(d.clone())) as Arc<dyn JobHandler>])
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        schedule::schedules()
    }

    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[SealedColumn {
            table: "p_flows.hooks",
            column: "secret_sealed",
            key: &["id"],
            aad: "flows:hook:{id}",
            seals_plain: false,
        }]
    }
}

impl HttpSurface for FlowsPlugin {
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

    /// A webhook trigger's address, outside the plugin's prefix like the platform's other
    /// hooks: `POST /v1/hooks/flows/{hook}`.
    fn root_router(&self) -> Option<Router> {
        self.deps.get().cloned().map(http::root_router)
    }

    fn topics(&self) -> &'static [TopicRule] {
        // Members of the workspace who may read its workflows.
        &[TopicRule {
            prefix: "flows:",
            access: TopicAccess::Workspace {
                permission: "flows:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("flows.saved", store::SAVED_FIELDS),
            ("flows.paused", store::STATE_FIELDS),
            ("flows.resumed", store::STATE_FIELDS),
            ("flows.deleted", store::STATE_FIELDS),
            ("flows.run.queued", store::RUN_FIELDS),
            ("flows.run.started", store::RUN_FIELDS),
            ("flows.run.step", store::RUN_FIELDS),
            ("flows.run.waiting", store::RUN_FIELDS),
            ("flows.run.skipped", store::RUN_FIELDS),
            ("flows.run.succeeded", store::RUN_FIELDS),
            ("flows.run.failed", store::RUN_FIELDS),
            ("flows.run.canceled", store::RUN_FIELDS),
            ("flows.filter.withheld", store::FILTER_FIELDS),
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
        assert!(super::MIGRATIONS.iter().all(|m| m.sql.contains("p_flows.")));
        assert!(
            super::MANIFEST
                .permissions
                .iter()
                .all(|p| p.starts_with("flows:"))
        );
        // The hook secret's AAD is the one the save seals with.
        let plugin = super::FlowsPlugin::new();
        let sealed = &ever_one_plugin_api::Plugin::sealed_columns(&plugin)[0];
        assert_eq!(
            sealed.aad_for(|c| (c == "id").then(|| "wfh_1".to_owned())),
            Some(super::save::hook_aad("wfh_1"))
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
            assert!(action.name().starts_with("flows."), "{}", action.name());
            assert!(
                super::MANIFEST.permissions.contains(&action.permission()),
                "{} needs an undeclared permission",
                action.name()
            );
        }
        let doc = serde_json::to_value(super::http::openapi(&actions).unwrap()).unwrap();
        for (method, path, name) in super::http::ROUTES {
            let id = doc["paths"][format!("/v1/flows{path}")][*method]["operationId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            assert!(id.starts_with(name), "{method} {path}: {id}");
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
    fn the_topic_carries_ids_and_versions_never_documents() {
        use ever_one_http_api::HttpSurface;
        let plugin = super::FlowsPlugin::new();
        for (event, allowed) in plugin.event_fields() {
            for forbidden in ["document", "inputs", "outputs", "secret", "filter", "with"] {
                assert!(!allowed.contains(&forbidden), "{event} carries {forbidden}");
            }
            assert!(allowed.contains(&"id"), "{event}");
        }
    }

    #[test]
    fn settings_are_checked_at_boot() {
        assert!(super::settings(&Value::Null).is_ok());
        assert!(super::settings(&json!({})).is_ok());
        assert!(super::settings(&json!({ "surprise": 1 })).is_err());
        assert_eq!(
            super::settings(&json!({ "max_concurrent_runs": 3 }))
                .unwrap()
                .max_concurrent_runs,
            3
        );
        assert_eq!(
            super::settings(&Value::Null).unwrap().max_concurrent_runs,
            super::MAX_CONCURRENT_RUNS
        );
        assert!(super::settings(&json!({ "max_concurrent_runs": 0 })).is_err());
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
