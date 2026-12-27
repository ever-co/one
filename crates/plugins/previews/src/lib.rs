//! `previews` — preview environments (spec 033 / H12): a copy of a project per pull request or
//! branch, made of per-ref instances of its template environment's resources.
//!
//! The plugin depends on no other plugin (decision 1). It makes and removes instances through the
//! resource model's `Resources` slot (`create_instance`, `remove_instance`), deploys them through
//! H10's `DeployRequests`, and reaches Git hosts only through the `sources` plugin's events
//! (pull requests in, feedback and the nightly check out).
//!
//! What it holds: the schema `p_previews` (settings per project, preview groups, their members),
//! the settings with every default of spec §3 ([`settings`]), the programs `previews.reconcile`
//! and `previews.destroy` ([`programs`]), the caps ([`caps`]), the lifetime ([`lifetime`]) and
//! the nightly sweep ([`sweep`]). Its actions,
//! `previews.list|get|create|destroy|approve|wake|extend|settings_get|settings_set`, are the
//! routes under `/v1/previews` (with their `OpenAPI` fragment), the MCP tools and the CLI's
//! `ever-one previews`; its statuses are events on `previews:<workspace>` ([`events`]). The
//! permissions:
//! - `previews:read` — see a project's previews and settings;
//! - `previews:manage` — create, destroy, wake and extend previews, change the settings;
//! - `previews:approve` — approve an untrusted pull request's head commit (decision 10).
//!
//! Its tokens are hosting tokens: a role binding grants them on a project.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod actions;
mod branches;
pub mod caps;
pub mod databases;
pub mod events;
pub mod feedback;
mod http;
pub mod lifetime;
mod openapi;
pub mod programs;
mod pulls;
mod requests;
pub mod seeds;
pub mod settings;
pub mod store;
pub mod sweep;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use ever_one_db::PgPool;
use ever_one_deploy_api::pipeline::DeployRequests;
use ever_one_http_api::HttpSurface;
use ever_one_plugin_api::{
    Action, Capability, CoreAccess, EventConsumer, JobHandler, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, ProgramDefinition,
    Registrar, Registration, Schedule,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::Resources;
use ever_one_resources_api::slots::ResourceCatalog;
use ever_one_tenancy::TenancyAuthorizer;

pub use settings::Settings;

/// Seeing a project's previews and settings.
pub const READ: &str = "previews:read";

/// Creating, destroying, waking and extending previews; changing the settings.
pub const MANAGE: &str = "previews:manage";

/// Approving an untrusted pull request's head commit (decision 10).
pub const APPROVE: &str = "previews:approve";

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("previews"),
    name: "Previews",
    version: "0.1.0",
    description: "Preview environments: a copy of a project per pull request or branch.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::Page,
        Capability::PluginRoute,
        Capability::AssistantTool,
        Capability::McpTool,
        Capability::ProgramsRun,
    ],
    permissions: &[READ, MANAGE, APPROVE],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_116_130_000,
        name: "previews",
        sql: include_str!("../migrations/20261116130000_previews.sql"),
    },
    Migration {
        version: 20_261_116_150_000,
        name: "preview_requests",
        sql: include_str!("../migrations/20261116150000_preview_requests.sql"),
    },
    Migration {
        version: 20_261_122_140_000,
        name: "preview_feedback",
        sql: include_str!("../migrations/20261122140000_preview_feedback.sql"),
    },
    Migration {
        version: 20_261_123_100_000,
        name: "preview_caps",
        sql: include_str!("../migrations/20261123100000_preview_caps.sql"),
    },
    Migration {
        version: 20_261_123_110_000,
        name: "preview_lifetime",
        sql: include_str!("../migrations/20261123110000_preview_lifetime.sql"),
    },
];

/// What the plugin works with once it is started.
#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) tenancy: TenancyAuthorizer,
    pub(crate) resources: Resources,
    pub(crate) catalog: ResourceCatalog,
    pub(crate) projects: ProjectDirectory,
    pub(crate) deploys: DeployRequests,
    /// The builder (deploy-api's `Builds` slot): asked whether it would refuse an untrusted
    /// head's build, so the head is refused up front (spec 033).
    pub(crate) builds: ever_one_deploy_api::pipeline::Builds,
    /// Durable programs; `None` in a build that runs none.
    pub(crate) starter: Option<ever_one_programs::Starter>,
    /// Generated hosts, for the pull-request comment's URLs (`domains`; absent without it).
    pub(crate) edge: Option<ever_one_edge_api::EdgeNames>,
    /// The console's origin, for the comment's and the status's links.
    pub(crate) public_url: ever_one_http_api::PublicUrl,
    /// How long after one feedback write the next may follow.
    pub(crate) feedback_interval: std::time::Duration,
}

/// The plugin.
#[derive(Default)]
pub struct PreviewsPlugin {
    deps: OnceLock<Deps>,
}

impl std::fmt::Debug for PreviewsPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewsPlugin").finish_non_exhaustive()
    }
}

impl PreviewsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether it has started.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.deps.get().is_some()
    }
}

#[async_trait]
impl Plugin for PreviewsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_previews",
            migrations: MIGRATIONS,
        })
    }

    fn hosting_verbs(&self) -> bool {
        true
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        // The console's pages (`@ever-one/plugin-previews`).
        Ok(vec![
            registrar.page("/projects/:project/previews")?,
            registrar.page("/projects/:project/previews/settings")?,
            registrar.page("/projects/:project/previews/:preview")?,
        ])
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            resources: r.get::<Resources>().unwrap_or_default(),
            catalog: r.get::<ResourceCatalog>().unwrap_or_default(),
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            deploys: r.get::<DeployRequests>().unwrap_or_default(),
            builds: r
                .get::<ever_one_deploy_api::pipeline::Builds>()
                .unwrap_or_default(),
            starter: r.get::<ever_one_programs::Starter>(),
            edge: r.get::<ever_one_edge_api::EdgeNames>(),
            public_url: r
                .get::<ever_one_http_api::PublicUrl>()
                .unwrap_or_else(|| ever_one_http_api::PublicUrl("http://localhost:8970".into())),
            feedback_interval: feedback::interval_of(cx.config()),
        };
        // Decision 15 (`shared`): the resource model's lookup by name asks which template
        // resources a preview shares.
        if let Some(shares) = r.get::<ever_one_resources_api::PreviewShares>() {
            databases::install(&shares, &deps).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        actions::all(self.deps.get())
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(branches::OnBranch(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(pulls::OnPullRequest(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(feedback::Feedback(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(lifetime::Expire(d.clone())),
                    Arc::new(sweep::Sweep(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        // Decision 22: idle, max age, sleep, and the waiting `limited` groups, hourly.
        // Decision 23: pull requests closed while their webhooks were lost, and instances left
        // behind, nightly.
        vec![
            Schedule {
                kind: lifetime::EXPIRE_JOB,
                every: std::time::Duration::from_hours(1),
                payload: serde_json::json!({}),
            },
            Schedule {
                kind: sweep::SWEEP_JOB,
                every: std::time::Duration::from_hours(24),
                payload: serde_json::json!({}),
            },
        ]
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        // Its programs, and reading the deployment pipelines it waits for.
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(programs::Reconcile(d.clone())),
                    ever_one_programs::contribute(programs::Destroy(d.clone())),
                ]
            })
            .unwrap_or_default()
    }
}

impl HttpSurface for PreviewsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn topics(&self) -> &'static [ever_one_http_api::TopicRule] {
        // Decision 24: `previews:<workspace>`, for members who may see previews.
        &[ever_one_http_api::TopicRule {
            prefix: "previews:",
            access: ever_one_http_api::TopicAccess::Workspace { permission: READ },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        events::EVENT_FIELDS
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        openapi::openapi(&actions::all(None))
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        let actions: BTreeMap<&'static str, Arc<dyn Action>> = actions::all(Some(&deps))
            .into_iter()
            .map(|a| (a.name(), a))
            .collect();
        http::router(http::Http {
            deps,
            actions: Arc::new(actions),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{APPROVE, MANAGE, MANIFEST, READ};

    #[test]
    fn the_manifest_names_its_tokens() {
        assert_eq!(MANIFEST.id.as_str(), "previews");
        assert_eq!(MANIFEST.permissions, [READ, MANAGE, APPROVE]);
        for token in MANIFEST.permissions {
            assert!(token.starts_with("previews:"), "{token}");
        }
    }
}
