//! `resources` — the resource model (spec 022 / H01): environments as rows, the typed resource
//! envelope with kinds registered by plugins, labels, prefixed ULID ids, immutable releases.
//!
//! - **Environments** (`p_resources.environments`, `env_<ULID>`): every project gets the three
//!   built-ins (`production`, protected, `preview`, `development`), created when the project is
//!   (the `project.created` event), whenever the plugin first meets a project, and by a backfill
//!   that walks every existing project. Custom environments follow decision 4's name rule. Zero
//!   projects stay Git-first: their custom environments mirror `ever.yml environments:`, and
//!   creating or deleting one writes `ever.yml` first, as the person.
//! - **Resources** (`p_resources.resources`, `res_<ULID>`): kind, name, environment, desired spec
//!   (checked against the kind's schema), placement, observed status (written by programs only,
//!   never by a route), generations, labels, `prevent_destroy`, tombstones restorable for 7 days,
//!   then purged into the archive (kept 90 days).
//! - Every action is on every surface: `/v1/actions` and MCP through the action registry, the
//!   routes under `/v1/resources`, `ever-one env` / `ever-one resources`, and the console.
//! - The plugin depends on no other plugin: projects come through the project-registry contract,
//!   kinds through `ever_one_resources_api::ResourceKinds`, placements through its `Placement`
//!   slot; it answers the global id lookup for `env_` and `res_` ids.
//!
//! Nothing that exists changes: Zero deployments, pointers and previews keep their own rows.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod actions;
mod catalog;
mod http;
mod kinds;
mod manifest;
mod ops;
mod plan;
mod preflight;
mod processes;
mod releases;
mod request_keys;
mod scope;
mod store;
mod volume_refs;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use ever_one_core::{Authorizer as _, Event, OneError, Principal, WorkspaceId};
use ever_one_db::PgPool;
use ever_one_http_api::{HttpSurface, TopicAccess, TopicRule};
use ever_one_plugin_api::{
    Action, Capability, EventConsumer, JobHandler, JobOutcome, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, Registrar, Registration,
    Schedule,
};
use ever_one_project_registry_api::ProjectDirectory;
use ever_one_resources_api::slots::{ObjectRef, ObjectResolver};
use ever_one_resources_api::{ObjectResolvers, Placement, ResourceKinds};
use ever_one_tenancy::TenancyAuthorizer;
use serde_json::{Value, json};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("resources"),
    name: "Resources",
    version: "0.1.0",
    description: "Environments, resources and releases: the resource model of the hosting program.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::JobsEnqueue,
        Capability::ScheduleCron,
        Capability::AssistantTool,
        Capability::McpTool,
    ],
    // `resources:environments` stands for the spec's `environments:manage` (decision 21): the
    // host requires every token in the plugin's own namespace.
    permissions: &[
        "resources:read",
        "resources:write",
        "resources:delete",
        "resources:environments",
    ],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_107_120_000,
        name: "resources",
        sql: include_str!("../migrations/20261107120000_resources.sql"),
    },
    Migration {
        version: 20_261_107_130_000,
        name: "releases",
        sql: include_str!("../migrations/20261107130000_releases.sql"),
    },
    Migration {
        version: 20_261_112_220_000,
        name: "release_spec_hash",
        sql: include_str!("../migrations/20261112220000_release_spec_hash.sql"),
    },
    Migration {
        version: 20_261_113_120_000,
        name: "environment_settings",
        sql: include_str!("../migrations/20261113120000_environment_settings.sql"),
    },
    Migration {
        version: 20_261_113_210_000,
        name: "request_keys",
        sql: include_str!("../migrations/20261113210000_request_keys.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "request_key_caller",
        sql: include_str!("../migrations/20261114120000_request_key_caller.sql"),
    },
    Migration {
        version: 20_261_114_150_000,
        name: "request_key_per_caller",
        sql: include_str!("../migrations/20261114150000_request_key_per_caller.sql"),
    },
    Migration {
        version: 20_261_116_120_000,
        name: "ref_instances",
        sql: include_str!("../migrations/20261116120000_ref_instances.sql"),
    },
    Migration {
        version: 20_261_122_120_000,
        name: "untrusted_instances",
        sql: include_str!("../migrations/20261122120000_untrusted_instances.sql"),
    },
    Migration {
        version: 20_261_231_021_500,
        name: "live_apps",
        sql: include_str!("../migrations/20261231021500_live_apps.sql"),
    },
];

const BACKFILL_JOB: &str = "resources.backfill";
const PURGE_JOB: &str = "resources.purge";
const ARCHIVE_PRUNE_JOB: &str = "resources.archive_prune";
const RELEASES_PRUNE_JOB: &str = "resources.releases_prune";

#[derive(Clone)]
pub(crate) struct Deps {
    pub(crate) pool: PgPool,
    pub(crate) projects: ProjectDirectory,
    pub(crate) kinds: ResourceKinds,
    pub(crate) placement: Placement,
    pub(crate) tenancy: TenancyAuthorizer,
    /// Config-as-code formats (`ever-app.json` from the `apps` plugin), for import and export.
    pub(crate) formats: ever_one_resources_api::ManifestFormats,
    /// The configuration resolver (spec H09; the `secrets` plugin fills it), for releases made
    /// from a spec. Empty: a release gets no configuration.
    pub(crate) config: ever_one_secrets_api::config::ConfigResolver,
    /// Checks of a spec other plugins own (spec 029 / H08's source connections).
    pub(crate) spec_checks: ever_one_resources_api::SpecChecks,
    /// Checks of a resource's placement other plugins own (spec 035 / H14's licence rule).
    pub(crate) placement_checks: ever_one_resources_api::PlacementChecks,
    /// The template resources previews share (spec 033 / H12 decision 15; the `previews` plugin
    /// fills it). Empty: a preview reaches only its siblings and the preview environment's base.
    pub(crate) preview_shares: ever_one_resources_api::PreviewShares,
    /// The target registry (spec 024 / H03; the `compute` plugin fills it), for the plan dry run.
    pub(crate) targets: ever_one_deploy_api::workload_target::TargetDirectory,
    /// The adapters, by target kind.
    pub(crate) adapters: ever_one_deploy_api::workload_target::WorkloadTargets,
    /// Spec 044 / H23 decision 20: deletes an environment's approval rule holds (the `approvals`
    /// plugin fills it). Empty: every delete goes ahead.
    pub(crate) approvals: ever_one_deploy_api::approvals::ActionApprovals,
}

/// The plugin.
#[derive(Default)]
pub struct ResourcesPlugin {
    deps: OnceLock<Deps>,
}

impl ResourcesPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Creates the built-in environments of every project that lacks them (decision 4's backfill:
/// existing projects get their rows without a cross-schema migration, which per-plugin database
/// roles forbid).
struct Backfill(Deps);

#[async_trait]
impl JobHandler for Backfill {
    fn kind(&self) -> &'static str {
        BACKFILL_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match backfill(&self.0).await {
            Ok(created) => {
                if created > 0 {
                    tracing::info!(created, "resources: built-in environments backfilled");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Walks every project and creates its missing built-in environments; how many it created.
///
/// # Errors
/// Storage failures.
pub(crate) async fn backfill(deps: &Deps) -> Result<u64, OneError> {
    let mut after: Option<String> = None;
    let mut created = 0;
    loop {
        let page = match deps.projects.page(after.as_deref(), 500).await {
            Ok(page) => page,
            // No project registry in this build: nothing to backfill.
            Err(OneError::NotConfigured(_)) => return Ok(created),
            Err(e) => return Err(e),
        };
        let Some(last) = page.last() else {
            return Ok(created);
        };
        after = Some(last.id.clone());
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        created += store::ensure_builtins(&mut conn, &page).await?;
    }
}

/// Purges tombstones past their grace period into the archive (decisions 11, 11a).
struct Purge(Deps);

#[async_trait]
impl JobHandler for Purge {
    fn kind(&self) -> &'static str {
        PURGE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match ops::purge(&self.0).await {
            Ok(done) => {
                if done != ops::PurgeReport::default() {
                    tracing::info!(
                        purged = done.purged,
                        placed = done.placed,
                        waiting_for_export = done.waiting_for_export,
                        failed = done.failed,
                        "resources: purge pass"
                    );
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Deletes archive snapshots older than 90 days (Q-H01-8).
struct ArchivePrune(Deps);

#[async_trait]
impl JobHandler for ArchivePrune {
    fn kind(&self) -> &'static str {
        ARCHIVE_PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let pruned = async {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::prune_archive(&mut conn, ops::ARCHIVE_DAYS).await
        };
        match pruned.await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Releases past retention go: the newest 50 of each resource and its current one stay
/// (decision 17, Q-H01-4).
struct ReleasesPrune(Deps);

#[async_trait]
impl JobHandler for ReleasesPrune {
    fn kind(&self) -> &'static str {
        RELEASES_PRUNE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match releases::prune_due(&self.0).await {
            Ok(pruned) => {
                if pruned > 0 {
                    tracing::info!(pruned, "resources: releases past retention pruned");
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

/// Per-ref instances are spec H12's (decision 25): until it lands the slot says so. Resources of
/// a kind managed elsewhere (spec 080 / H59) are made and removed here for their owner.
struct Instances(Deps);

#[async_trait]
impl ever_one_resources_api::slots::ResourceInstances for Instances {
    async fn create_owned(
        &self,
        request: ever_one_resources_api::slots::OwnedResource,
    ) -> Result<ever_one_resources_api::slots::OwnedCreated, OneError> {
        ops::create_owned(&self.0, request).await
    }

    async fn may_create_owned(
        &self,
        by: &ever_one_resources_api::slots::OwnedBy,
        kind: &str,
    ) -> Result<(), OneError> {
        ops::may_create_owned(&self.0, by, kind).await
    }

    async fn create_owned_checked(
        &self,
        request: ever_one_resources_api::slots::OwnedResource,
    ) -> Result<ever_one_resources_api::slots::OwnedCreated, OneError> {
        ops::create_owned_checked(&self.0, request).await
    }

    async fn remove_owned(
        &self,
        by: &ever_one_resources_api::slots::OwnedBy,
        kind: &str,
        id: &str,
    ) -> Result<(), OneError> {
        ops::remove_owned(&self.0, by, kind, id).await
    }

    async fn list_owned(
        &self,
        query: ever_one_resources_api::slots::OwnedQuery,
    ) -> Result<Vec<ever_one_resources_api::slots::OwnedListed>, OneError> {
        ops::list_owned(&self.0, query).await
    }

    async fn create_instance(
        &self,
        request: ever_one_resources_api::slots::InstanceRequest,
    ) -> Result<String, OneError> {
        ops::create_instance(&self.0, request).await
    }

    async fn remove_instance(&self, id: &str) -> Result<(), OneError> {
        ops::remove_instance(&self.0, id).await
    }
}

/// What is placed on a target, in every workspace: resources (tombstones included, since a
/// restore puts them back where they ran) and environments whose default placement names it.
struct PlacedOn(Deps);

#[async_trait]
impl ever_one_deploy_api::workload_target::TargetUser for PlacedOn {
    async fn uses(&self, target: &str) -> Result<Vec<String>, OneError> {
        let row = sqlx::query(
            "SELECT (SELECT count(*) FROM p_resources.resources
                      WHERE placement->>'target' = $1) AS resources,
                    (SELECT count(*) FROM p_resources.environments
                      WHERE default_placement->>'target' = $1 AND deleted_at IS NULL)
                        AS environments",
        )
        .bind(target)
        .fetch_one(&self.0.pool)
        .await
        .map_err(store::pg)?;
        let resources: i64 = sqlx::Row::try_get(&row, "resources").map_err(store::pg)?;
        let environments: i64 = sqlx::Row::try_get(&row, "environments").map_err(store::pg)?;
        let mut uses = Vec::new();
        if resources > 0 {
            uses.push(format!(
                "{resources} resource{} placed on it",
                if resources == 1 { " is" } else { "s are" }
            ));
        }
        if environments > 0 {
            uses.push(format!(
                "{environments} environment{} it as the default placement",
                if environments == 1 { " has" } else { "s have" }
            ));
        }
        Ok(uses)
    }
}

/// What a project still holds here before it is deleted: its live resources, counted by kind
/// (spec 022 / H01, Q-H01-9). Tombstones are not counted: they are purged after their grace
/// period and cannot be restored into a deleted project.
struct HeldIn(Deps);

/// Live resources by kind, as the contract says them.
fn holding(rows: Vec<(String, i64)>) -> ever_one_project_registry_api::Holding {
    ever_one_project_registry_api::Holding {
        noun: "resource",
        kinds: rows
            .into_iter()
            .map(|(kind, n)| (kind, u64::try_from(n).unwrap_or(0)))
            .collect(),
    }
}

/// A project held against new resources while the projects plugin deletes it: the transaction
/// that holds its lock ([`store::hold_project`]); rolled back when released (it changed nothing).
struct HeldProject(sqlx::Transaction<'static, sqlx::Postgres>);

#[async_trait]
impl ever_one_project_registry_api::ProjectHold for HeldProject {
    async fn release(self: Box<Self>) {
        if let Err(error) = self.0.rollback().await {
            // The connection goes back to its pool, which ends the transaction and its lock.
            tracing::warn!(%error, "resources: a project's hold was not rolled back");
        }
    }
}

#[async_trait]
impl ever_one_project_registry_api::ProjectHolder for HeldIn {
    async fn holds(
        &self,
        workspace: WorkspaceId,
        project: &str,
    ) -> Result<ever_one_project_registry_api::Holding, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        Ok(holding(
            store::held_in_project(&mut conn, workspace, project).await?,
        ))
    }

    async fn hold(
        &self,
        workspace: WorkspaceId,
        project: &str,
    ) -> Result<
        (
            ever_one_project_registry_api::Holding,
            Box<dyn ever_one_project_registry_api::ProjectHold>,
        ),
        OneError,
    > {
        let mut tx = self.0.pool.begin().await.map_err(store::pg)?;
        store::hold_project(&mut tx, project).await?;
        // Counted after the lock is taken: a resource being made when it was asked for has
        // committed (or rolled back) by then.
        let rows = store::held_in_project(&mut tx, workspace, project).await?;
        Ok((holding(rows), Box::new(HeldProject(tx))))
    }
}

/// A resource's spec for plugins that index part of it (spec 029 / H08's source bindings).
struct Reader(Deps);

#[async_trait]
impl ever_one_resources_api::slots::ResourceReader for Reader {
    async fn get(
        &self,
        id: &str,
    ) -> Result<Option<ever_one_resources_api::slots::ResourceSnapshot>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        store::snapshot(&mut conn, id).await
    }
}

/// Where a resource runs, and the namespace it answers in on a cluster (spec 035 / H14): its
/// placement's target says.
struct Namespaces(Deps);

#[async_trait]
impl ever_one_resources_api::ClusterNamespace for Namespaces {
    async fn place(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
    ) -> Result<Option<ever_one_resources_api::ResourcePlace>, OneError> {
        let snapshot = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::snapshot(&mut conn, resource_id).await?
        };
        match snapshot {
            Some(s) if !s.deleted && s.workspace == workspace => resource_place(&self.0, &s).await,
            _ => Ok(None),
        }
    }
}

/// Where `resource` runs: its placement's target and the namespace its Services answer in there
/// (spec 035 / H14); `None` unplaced.
async fn resource_place(
    deps: &Deps,
    resource: &ever_one_resources_api::slots::ResourceSnapshot,
) -> Result<Option<ever_one_resources_api::ResourcePlace>, OneError> {
    let Some(placement) = &resource.placement else {
        return Ok(None);
    };
    let subject = subject_of(
        resource.workspace,
        &resource.project_id,
        &resource.environment_id,
        &resource.id,
        &resource.ref_key,
    );
    Ok(Some(ever_one_resources_api::ResourcePlace {
        target: placement.target.clone(),
        cluster_namespace: namespace_on(deps, &placement.target, &subject).await?,
    }))
}

/// A resource's subject on its target, as a rollout names it (a per-ref instance carries its
/// ref's label).
pub(crate) fn subject_of(
    workspace: WorkspaceId,
    project_id: &str,
    environment_id: &str,
    resource_id: &str,
    ref_key: &str,
) -> ever_one_deploy_api::workload_target::Subject {
    let subject = ever_one_deploy_api::workload_target::Subject::new(
        workspace,
        project_id.to_owned(),
        environment_id.to_owned(),
        resource_id.to_owned(),
    );
    match ever_one_deploy_api::PreviewRef::from_key(ref_key) {
        Some(preview) => subject.with_instance(preview.label()),
        None => subject,
    }
}

/// The namespace `subject`'s Services answer in on target `target_id` (spec 035 / H14);
/// `None` for a target without cluster DNS or one that is gone.
pub(crate) async fn namespace_on(
    deps: &Deps,
    target_id: &str,
    subject: &ever_one_deploy_api::workload_target::Subject,
) -> Result<Option<String>, OneError> {
    let Some(target) = deps.targets.resolve(target_id).await? else {
        return Ok(None);
    };
    let Some(adapter) = deps.adapters.get(target.kind) else {
        return Ok(None);
    };
    Ok(adapter.service_namespace(&target, subject).await?)
}

/// The project behind a projects-plugin event, when the event's topic names its workspace.
async fn project_of(
    deps: &Deps,
    event: &Event,
    field: &str,
) -> Option<ever_one_project_registry_api::ProjectRef> {
    let id = event.data.get(field).and_then(Value::as_str)?;
    let project = deps.projects.by_id(id).await.ok()?;
    (event.topic.split(':').nth(1) == Some(project.workspace.to_string().as_str()))
        .then_some(project)
}

/// A new project gets its built-in environments at once.
struct ProjectCreated(Deps);

#[async_trait]
impl EventConsumer for ProjectCreated {
    fn name(&self) -> &'static str {
        "resources.project_created"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "project.created"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(project) = project_of(&self.0, event, "id").await else {
            return Ok(());
        };
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
        Ok(())
    }
}

/// A push to a Zero project's data repo may change `ever.yml environments:`: refresh the mirror
/// (decision 5), reading as the project's creator.
struct ZeroMirror(Deps);

#[async_trait]
impl EventConsumer for ZeroMirror {
    fn name(&self) -> &'static str {
        "resources.zero_mirror"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "project.rerender_requested"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(project) = project_of(&self.0, event, "project_id").await else {
            return Ok(());
        };
        let Some(account) = project.created_by else {
            return Ok(());
        };
        // A Git host that cannot be read now is retried at the next push or list.
        if let Err(e) = ops::sync_mirror(&self.0, &project, account).await {
            tracing::debug!(project = %project.id, error = %e, "resources: mirror not refreshed");
        }
        Ok(())
    }
}

/// The global id lookup for `env_`, `res_` and `rel_` ids (decision 7a): an answer only for a
/// caller who may read the object (spec 044 / H23: the role, or a role binding that reaches it),
/// and only for that workspace's rows.
struct Lookup {
    deps: Deps,
    prefix: &'static str,
}

#[async_trait]
impl ObjectResolver for Lookup {
    async fn resolve(
        &self,
        principal: &Principal,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ObjectRef>, OneError> {
        let tenancy = &self.deps.tenancy;
        if tenancy
            .authorize_anywhere(principal, workspace, "resources:read")
            .await
            .is_err()
        {
            return Ok(None);
        }
        let scope = if self.prefix == ever_one_resources_api::ids::ENVIRONMENT {
            scope::environment(&self.deps, workspace, id).await
        } else if self.prefix == ever_one_resources_api::ids::RELEASE {
            scope::release(&self.deps, workspace, id).await
        } else {
            scope::resource(&self.deps, workspace, id).await
        };
        let scope = match scope {
            Ok(scope) => scope,
            Err(OneError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        if tenancy
            .authorize_scoped(principal, workspace, "resources:read", &scope)
            .await
            .is_err()
        {
            return Ok(None);
        }
        let mut conn = self.deps.pool.acquire().await.map_err(store::pg)?;
        let found = if self.prefix == ever_one_resources_api::ids::ENVIRONMENT {
            store::environment_by_id(&mut conn, workspace, id)
                .await?
                .map(|e| (e.project_id, "environment", e.name, String::new()))
        } else if self.prefix == ever_one_resources_api::ids::RELEASE {
            match releases::get(&mut conn, workspace, id).await? {
                Some(rel) => store::resource_by_id(&mut conn, workspace, &rel.resource_id, false)
                    .await?
                    .map(|r| {
                        (
                            r.project_id,
                            "release",
                            format!("{} release", r.name),
                            format!("/{}/releases/{}", r.id, rel.id),
                        )
                    }),
                None => None,
            }
        } else {
            store::resource_by_id(&mut conn, workspace, id, false)
                .await?
                .filter(|r| r.deleted_at.is_none())
                .map(|r| (r.project_id, "resource", r.name, format!("/{}", r.id)))
        };
        drop(conn);
        let Some((project_id, kind, name, tail)) = found else {
            return Ok(None);
        };
        let slug = self
            .deps
            .projects
            .by_id(&project_id)
            .await
            .map(|p| p.slug)
            .unwrap_or_default();
        let page = if kind == "environment" {
            "environments"
        } else {
            "resources"
        };
        Ok(Some(ObjectRef {
            id: id.to_owned(),
            kind: kind.to_owned(),
            name,
            project_id: Some(project_id),
            path: format!("/projects/{slug}/{page}{tail}"),
            extra: Value::Null,
        }))
    }
}

#[async_trait]
impl Plugin for ResourcesPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: environments and resources are what role bindings scope.
    fn hosting_verbs(&self) -> bool {
        true
    }

    /// `resources:environments` (create, change or delete a project's environments) is granted
    /// with `write` in the project.
    fn extra_verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("environments", "write")]
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_resources",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(())
        } else {
            Err(PluginError::config(
                MANIFEST.id,
                "the resources plugin takes no configuration",
            ))
        }
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let kinds = r.require::<ResourceKinds>(MANIFEST.id)?;
        kinds::register_baseline(&kinds).map_err(|e| PluginError::init(MANIFEST.id, e))?;
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            kinds,
            placement: r.require::<Placement>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            formats: r
                .get::<ever_one_resources_api::ManifestFormats>()
                .unwrap_or_default(),
            config: r
                .get::<ever_one_secrets_api::config::ConfigResolver>()
                .unwrap_or_default(),
            spec_checks: r
                .get::<ever_one_resources_api::SpecChecks>()
                .unwrap_or_default(),
            placement_checks: r
                .get::<ever_one_resources_api::PlacementChecks>()
                .unwrap_or_default(),
            preview_shares: r
                .get::<ever_one_resources_api::PreviewShares>()
                .unwrap_or_default(),
            targets: r
                .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                .unwrap_or_default(),
            adapters: r
                .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                .unwrap_or_default(),
            approvals: r
                .get::<ever_one_deploy_api::approvals::ActionApprovals>()
                .unwrap_or_default(),
        };
        let lookups = r.require::<ObjectResolvers>(MANIFEST.id)?;
        for prefix in [
            ever_one_resources_api::ids::ENVIRONMENT,
            ever_one_resources_api::ids::RESOURCE,
            ever_one_resources_api::ids::RELEASE,
        ] {
            lookups
                .register(
                    prefix,
                    Arc::new(Lookup {
                        deps: deps.clone(),
                        prefix,
                    }),
                )
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        r.require::<ever_one_resources_api::Releases>(MANIFEST.id)?
            .install(Arc::new(releases::Store(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        r.require::<ever_one_resources_api::Resources>(MANIFEST.id)?
            .install(Arc::new(Instances(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        // Spec H09: the configuration resolver reads resources through the catalog. Optional,
        // so a build without the slot (older composition roots, tests) still boots.
        if let Some(catalog) = r.get::<ever_one_resources_api::slots::ResourceCatalog>() {
            catalog
                .install(Arc::new(catalog::Catalog(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 029 / H08: plugins that index part of a spec read it here (absent in compositions
        // that predate the slot, which then have no such plugin).
        if let Some(specs) = r.get::<ever_one_resources_api::ResourceSpecs>() {
            specs
                .install(Arc::new(Reader(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 035 / H14: where a resource answers on a cluster, for every caller of outputs.
        if let Some(namespaces) = r.get::<ever_one_resources_api::ClusterNamespaces>() {
            namespaces
                .install(Arc::new(Namespaces(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 083 / H62: names a deploy would take must be free.
        if let Some(checks) = r.get::<ever_one_preflight_api::PreflightChecks>() {
            checks.register(Arc::new(preflight::NamesFree(deps.clone())));
        }
        // Spec 024 / H03: the registry asks what is placed on a target before it removes it.
        if let Some(usage) = r.get::<ever_one_deploy_api::workload_target::TargetUsage>() {
            usage.register(Arc::new(PlacedOn(deps.clone())));
        }
        // Spec 022 / H01, Q-H01-9: the projects plugin asks what a project holds before it
        // deletes it.
        if let Some(holders) = r.get::<ever_one_project_registry_api::ProjectHolders>() {
            holders.register(Arc::new(HeldIn(deps.clone())));
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/projects/:project/environments")?,
            registrar.page("/projects/:project/resources")?,
        ])
    }

    fn job_handlers(&self) -> Vec<Arc<dyn JobHandler>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(Backfill(d.clone())) as Arc<dyn JobHandler>,
                    Arc::new(Purge(d.clone())),
                    Arc::new(ArchivePrune(d.clone())),
                    Arc::new(ReleasesPrune(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(ProjectCreated(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(ZeroMirror(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn schedules(&self) -> Vec<Schedule> {
        vec![
            Schedule {
                kind: BACKFILL_JOB,
                every: Duration::from_hours(6),
                payload: json!({}),
            },
            Schedule {
                kind: PURGE_JOB,
                every: Duration::from_hours(1),
                payload: json!({}),
            },
            Schedule {
                kind: ARCHIVE_PRUNE_JOB,
                every: Duration::from_hours(24),
                payload: json!({}),
            },
            Schedule {
                kind: RELEASES_PRUNE_JOB,
                every: Duration::from_hours(24),
                payload: json!({}),
            },
        ]
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(actions::all).unwrap_or_default()
    }
}

/// The fields of every event clients may see (decision 22).
const EVENT_FIELDS: &[&str] = &[
    "id",
    "project_id",
    "environment_id",
    "kind",
    "name",
    "phase",
    "generation",
    "observed_generation",
    "updated_at",
];

impl HttpSurface for ResourcesPlugin {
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
            prefix: "resources:",
            access: TopicAccess::Workspace {
                permission: "resources:read",
            },
        }]
    }

    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        &[
            ("environment.created", EVENT_FIELDS),
            ("environment.updated", EVENT_FIELDS),
            ("environment.deleted", EVENT_FIELDS),
            ("resource.created", EVENT_FIELDS),
            ("resource.updated", EVENT_FIELDS),
            ("resource.moved", EVENT_FIELDS),
            ("resource.cloned", EVENT_FIELDS),
            ("resource.deleted", EVENT_FIELDS),
            ("resource.restored", EVENT_FIELDS),
            ("resource.purged", EVENT_FIELDS),
            ("resource.data_copy_requested", EVENT_FIELDS),
            ("resource.release_changed", EVENT_FIELDS),
            ("resource.status_changed", EVENT_FIELDS),
            ("release.created", EVENT_FIELDS),
        ]
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        // Also built from an unstarted plugin (`ever-one openapi`): the routes and their schemas
        // come from the action types, which need no running state to describe themselves.
        http::openapi(&actions::described())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    /// A-H01-4: no action (so no route, every route being one) takes a resource's `status` or
    /// `observed_generation`: only programs write them (decision 10).
    #[test]
    fn no_action_writes_a_status() {
        let actions = super::actions::described();
        assert!(actions.len() >= 14, "{}", actions.len());
        for action in &actions {
            let schema = action.input_schema();
            let props = schema["properties"].as_object().unwrap();
            for forbidden in ["status", "observed_generation", "phase", "conditions"] {
                assert!(
                    !props.contains_key(forbidden),
                    "{} takes `{forbidden}`",
                    action.name()
                );
            }
            assert_eq!(
                schema["additionalProperties"],
                Value::Bool(false),
                "{} accepts unknown fields",
                action.name()
            );
        }
        // Every route is one of these actions.
        for (_, path, name) in super::http::ROUTES {
            assert!(
                actions.iter().any(|a| a.name() == *name),
                "{path} runs unknown action {name}"
            );
        }
    }

    #[test]
    fn the_openapi_fragment_lists_every_route() {
        let doc = serde_json::to_value(super::http::openapi(&super::actions::described()).unwrap())
            .unwrap();
        let paths = doc["paths"].as_object().unwrap();
        for (method, path, name) in super::http::ROUTES {
            let op = &paths[&format!("/v1/resources{path}")][*method];
            assert_eq!(op["operationId"], *name, "{method} {path}");
        }
        assert!(
            paths["/v1/resources"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                ["properties"]
                .get("spec")
                .is_some()
        );
    }
}
