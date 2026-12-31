//! `deployments` — every shipped deploy of every project, live (rules R74–R77, R107).
//!
//! - **Rows** move `queued → building → ready | error | canceled` only from the target's reports
//!   (the platform never invents `building`, a status or a URL). A terminal status is sticky; a
//!   URL, a render id and a commit are learned once; URL readiness is separate from status.
//! - **Pointers**: per environment, and per preview ref (`<project>-<ref>.<zone>`, spec 001 D17,
//!   R151), the deployment that is serving. A deployment that becomes `ready` takes its environment
//!   (or ref); promote and rollback re-point it at an existing render through the target
//!   (`repoint`, never a rebuild), and a target that cannot re-point says `unsupported` (R76).
//!   Both, and every new deploy, consult the billing gate.
//! - **Ingest** (R77): `POST /v1/deployments/ingest` records a deploy shipped elsewhere (`0 deploy`
//!   to an external target) — one row per (project, render).
//! - Team-wide lists are one workspace-scoped keyset query (R74).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

mod events;
mod group;
mod hooks;
mod manual;
mod openapi;
pub mod pipeline;
mod pipelines;
pub mod private;
pub mod release_command;
pub mod rollout;
mod rollouts;
mod scope;
mod store;
pub mod teardown;
mod triggers;

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{AccessScope, Event, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{OutboxWriter, PgConnection, PgPool};
use ever_one_deploy_api::{
    DeployGates, DeployRequest, DeployStatus, DeployTargets, DeployUpdate, DeploymentReporter,
    DeploymentReports, GatedAction, PreviewRef, SiteAlias, valid_environment,
};
use ever_one_http_api::{
    ApiError, ApiResult, CurrentPrincipal, HttpSurface, TopicAccess, TopicRule,
};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{
    Action, ActionContext, Capability, CoreAccess, EventConsumer, Migration, MigrationSet, Plugin,
    PluginContext, PluginError, PluginId, PluginManifest, PluginResult, ProgramDefinition,
    Registrar, Registration, Scoping, SealedColumn,
};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_tenancy::{Access, TenancyAuthorizer};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::store::pg;
pub use crate::store::{Deployment, Pointer};

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("deployments"),
    name: "Deployments",
    version: "0.1.0",
    description: "Every shipped deploy, live: environments, current pointers, promote and rollback.",
    capabilities: &[
        Capability::DbOwnSchema,
        Capability::DbReadCore,
        Capability::PluginRoute,
        Capability::Page,
        Capability::RealtimeTopic,
        Capability::AssistantTool,
        Capability::ProgramsRun,
    ],
    permissions: &[
        "deployments:read",
        "deployments:create",
        "deployments:write",
        "deployments:approve",
        "deployments:manage",
    ],
    outbound_hosts: &[],
    env: &[],
    storage: &[],
};

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 20_261_021_140_000,
        name: "deployments",
        sql: include_str!("../migrations/20261021140000_deployments.sql"),
    },
    Migration {
        version: 20_261_022_110_000,
        name: "jobs",
        sql: include_str!("../migrations/20261022110000_jobs.sql"),
    },
    Migration {
        version: 20_261_028_100_200,
        name: "preview_refs",
        sql: include_str!("../migrations/20261028100200_preview_refs.sql"),
    },
    Migration {
        version: 20_261_029_100_200,
        name: "preview_ref_keys",
        sql: include_str!("../migrations/20261029100200_preview_ref_keys.sql"),
    },
    Migration {
        version: 20_261_107_120_000,
        name: "release_id",
        sql: include_str!("../migrations/20261107120000_release_id.sql"),
    },
    Migration {
        version: 20_261_112_210_000,
        name: "rollouts",
        sql: include_str!("../migrations/20261112210000_rollouts.sql"),
    },
    Migration {
        version: 20_261_113_090_000,
        name: "pipeline",
        sql: include_str!("../migrations/20261113090000_pipeline.sql"),
    },
    Migration {
        version: 20_261_114_120_000,
        name: "snapshots",
        sql: include_str!("../migrations/20261114120000_snapshots.sql"),
    },
    Migration {
        version: 20_261_114_140_000,
        name: "hook_calls",
        sql: include_str!("../migrations/20261114140000_hook_calls.sql"),
    },
    Migration {
        version: 20_261_114_150_000,
        name: "approval",
        sql: include_str!("../migrations/20261114150000_approval.sql"),
    },
    Migration {
        version: 20_261_230_180_000,
        name: "private_app_claims",
        sql: include_str!("../migrations/20261230180000_private_app_claims.sql"),
    },
    Migration {
        version: 20_261_231_040_000,
        name: "private_app_orders",
        sql: include_str!("../migrations/20261231040000_app_orders.sql"),
    },
];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// The target when the request names none (default: the last registered).
    default_target: Option<String>,
    /// Explicit operator configuration for preinstalled private gateways.
    private_app_gateways: Vec<private::order::Profile>,
}

#[derive(Clone)]
struct Deps {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    projects: ProjectDirectory,
    targets: DeployTargets,
    gates: DeployGates,
    settings: Arc<Settings>,
    /// The resource model's releases (spec 022): empty when no `resources` plugin is installed.
    releases: ever_one_resources_api::Releases,
    /// The resource model's reads, for rollouts (spec 024 / H03).
    catalog: ever_one_resources_api::slots::ResourceCatalog,
    specs: ever_one_resources_api::ResourceSpecs,
    /// The target registry and the adapters by target kind.
    directory: ever_one_deploy_api::workload_target::TargetDirectory,
    names: ever_one_edge_api::EdgeNames,
    adapters: ever_one_deploy_api::workload_target::WorkloadTargets,
    /// Durable programs (spec 023); `None` in a build that runs none.
    programs: Option<ever_one_programs::Starter>,
    /// Spec 031 / H10: the source's head (H08) and the builders (H11).
    sources: ever_one_vcs_api::slots::SourceResolver,
    builds: ever_one_deploy_api::pipeline::Builds,
    /// Spec 031: the pre-deploy snapshots (H15).
    snapshots: ever_one_deploy_api::pipeline::Snapshots,
    /// H23's approval policy (decision 22): empty, nothing needs approval.
    approvals: ever_one_deploy_api::pipeline::DeployApprovals,
    /// H30's artefact checks (decision 22b): empty, every release passes.
    artefacts: ever_one_deploy_api::pipeline::ArtefactChecks,
    /// Current workspace publisher trust for private Apps (H68 decision 41).
    app_signers: ever_one_deploy_api::pipeline::AppSigners,
    app_stages: ever_one_deploy_api::pipeline::stages::AppStages,
    app_registries: ever_one_image_registry_api::RegistryReaders,
    app_gateways: ever_one_app_gateway_api::GatewayApps,
    app_hosts: ever_one_app_target_api::PrivateAppHosts,
    /// Whether a push releases (spec 089 decision 6): empty, every push does.
    pushes: ever_one_deploy_api::pipeline::PushGates,
    /// Seals a deploy hook's signing secret (decision 7).
    sealer: Option<Arc<ever_one_crypto::Sealer>>,
    /// The installation's address, for a hook's URL.
    public_url: ever_one_http_api::PublicUrl,
}

/// The plugin.
#[derive(Default)]
pub struct DeploymentsPlugin {
    deps: OnceLock<Deps>,
}

impl DeploymentsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

async fn publish(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        conn,
        &PendingEvent::new(format!("deployments:{workspace}"), kind, data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

async fn audit(
    conn: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        conn,
        &ever_one_audit::Entry::new(principal, action)
            .in_workspace(workspace)
            .target(target.to_owned())
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

fn new_id() -> String {
    format!("dpl_{}", ulid::Ulid::new().to_string().to_lowercase())
}

// ── the reporter targets call ───────────────────────────────────────────────

/// Applies targets' reports, and decides what serves: one place owns the pointer.
struct Reporter(Deps);

#[async_trait]
impl DeploymentReporter for Reporter {
    async fn report(&self, deployment_id: &str, update: DeployUpdate) -> Result<(), OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let Some((workspace, d, became_ready)) =
            store::apply(&mut tx, deployment_id, &update).await?
        else {
            return Err(OneError::not_found("deployment"));
        };
        publish(
            &mut tx,
            workspace,
            "deployment.updated",
            json!({ "id": d.id, "project_id": d.project_id, "env": d.env, "status": d.status }),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        if became_ready {
            let d = record_release(&self.0, workspace, d).await;
            self.go_live(workspace, &d).await?;
        }
        Ok(())
    }
}

/// Spec 022 / H01 decision 16: a ready Zero render is a release of its environment's `zero-site`
/// resource (the workload names the render). Best effort, after the deployment's own write: the
/// lifecycle never waits on the resource model, and a build without it records nothing.
async fn record_release(deps: &Deps, workspace: WorkspaceId, mut d: Deployment) -> Deployment {
    use ever_one_deploy_api::workload::{RenderRef, Workload, canonical_json, sha256};
    use ever_one_resources_api::slots::{NewRelease, ReleaseSource, ReleaseTarget};

    if d.release_id.is_some() || !deps.releases.is_installed() {
        return d;
    }
    let Some(render_id) = d.render_id.clone() else {
        return d;
    };
    let workload = Workload {
        render: Some(RenderRef {
            render_id,
            target: d.target.clone(),
        }),
        ..Workload::empty()
    };
    // A Zero render carries its configuration; what it was deployed as is the snapshot.
    let config = json!({ "environment": d.env, "ref": d.preview, "target": d.target });
    let release = NewRelease {
        target: ReleaseTarget::ZeroSite {
            workspace,
            project_id: d.project_id.clone(),
            environment: d.env.clone(),
        },
        workload,
        config_hash: sha256(&canonical_json(&config)),
        source: ReleaseSource {
            commit: d.commit.clone(),
            git_ref: d.git_ref.clone(),
            deployment_id: Some(d.id.clone()),
            ..ReleaseSource::default()
        },
        reason: Some("deploy".into()),
        created_by: None,
    };
    match deps.releases.create(release).await {
        Ok(created) => {
            let recorded = async {
                let mut conn = deps.pool.acquire().await.map_err(pg)?;
                store::set_release(&mut conn, &d.id, &created.id).await
            };
            match recorded.await {
                Ok(()) => d.release_id = Some(created.id),
                Err(e) => {
                    tracing::warn!(deployment = %d.id, error = %e, "deployments: release not recorded");
                }
            }
        }
        Err(e) => {
            tracing::warn!(deployment = %d.id, error = %e, "deployments: no release for the render");
        }
    }
    d
}

/// The deployment now serving its environment runs its release (decision 17's "current"). A
/// preview ref is spec H12's per-ref instance, so only an environment's own pointer counts.
async fn release_is_current(deps: &Deps, d: &Deployment) {
    let (Some(release), None) = (&d.release_id, &d.preview) else {
        return;
    };
    if let Err(e) = deps.releases.set_current(release).await {
        tracing::debug!(deployment = %d.id, error = %e, "deployments: current release not moved");
    }
}

impl Reporter {
    /// A deployment that just became ready serves its environment — unless a newer one already
    /// does (an older build that finished late never replaces it), or the environment was rolled
    /// back since it was created. A canceled deployment never becomes ready (terminal statuses
    /// are sticky), so it never gets here.
    ///
    /// The check, the target's re-point and the pointer write run under the alias's lock (as
    /// promote and rollback do): two deploys finishing together once left the older one serving.
    async fn go_live(&self, workspace: WorkspaceId, d: &Deployment) -> Result<(), OneError> {
        let ref_key = d.preview.clone().unwrap_or_default();
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        store::lock_alias(&mut tx, &d.project_id, &d.env, &ref_key).await?;
        if store::superseded(&mut tx, &d.project_id, &d.env, &ref_key, &d.id).await? {
            return Ok(());
        }
        // The target re-points to the render (a target that is not configured here — an external
        // one reporting through ingest — already serves it).
        if let (Some(render), Some(target)) = (&d.render_id, self.0.targets.get(&d.target)) {
            let project = match self.0.projects.by_id(&d.project_id).await {
                Ok(p) => p,
                // Deleted while this deployment built: there is nothing left to serve, and an
                // error here would stall the consumer on this event for good.
                Err(OneError::NotFound(_)) => {
                    tracing::info!(deployment = %d.id, "deployments: the project is gone; not going live");
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            if let Err(e) = target.repoint(&project, &alias_of(d), render).await {
                tracing::warn!(error = %e, deployment = %d.id, "deployments: going live failed");
                return Ok(());
            }
        }
        store::set_pointer(&mut tx, &d.project_id, &d.env, &ref_key, &d.id, false).await?;
        publish(
            &mut tx,
            workspace,
            "deployment.promoted",
            json!({ "id": d.id, "project_id": d.project_id, "env": d.env, "ref": d.preview }),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        release_is_current(&self.0, d).await;
        Ok(())
    }
}

/// What a deployment serves: its environment, or the preview ref it was built for.
fn alias_of(d: &Deployment) -> SiteAlias {
    SiteAlias {
        environment: d.env.clone(),
        preview: d.preview.as_deref().and_then(PreviewRef::from_key),
    }
}

/// Checks a requested git ref (a subset of `git check-ref-format`, so nothing reaches `git fetch`
/// as an option) and, for the `preview` environment, makes it the preview ref the deployment
/// serves (spec 001 D17). Other environments build the ref and serve the environment itself.
fn preview_ref(env: &str, git_ref: Option<&str>) -> Result<Option<PreviewRef>, OneError> {
    let Some(r) = git_ref else { return Ok(None) };
    // A stored key (`/current` lists refs that way) or a git ref.
    let parsed = PreviewRef::from_key_or_ref(r).ok_or_else(|| OneError::invalid("invalid ref"))?;
    Ok((env == "preview").then_some(parsed))
}

// ── operations ──────────────────────────────────────────────────────────────

pub(crate) struct Actor {
    principal: Principal,
    workspace: WorkspaceId,
}

impl Actor {
    /// The account work runs as: the person, or (for platform work) the project's creator.
    fn account_for(&self, project: &ProjectRef) -> Option<ever_one_core::AccountId> {
        self.principal.account().or(project.created_by)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    project: String,
    environment: Option<String>,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    target: Option<String>,
}

async fn deploy_op(deps: &Deps, actor: &Actor, body: Deploy) -> Result<Deployment, OneError> {
    deploy_from(deps, actor, body, "console").await
}

async fn deploy_from(
    deps: &Deps,
    actor: &Actor,
    body: Deploy,
    source: &str,
) -> Result<Deployment, OneError> {
    let project = deps
        .projects
        .resolve(actor.workspace, &body.project)
        .await?;
    if project.status != "active" {
        return Err(OneError::invalid(format!(
            "the project is {}; reconnect it first",
            project.status
        )));
    }
    let env = body.environment.unwrap_or_else(|| "production".into());
    if !valid_environment(&env) {
        return Err(OneError::invalid("invalid environment"));
    }
    let preview = preview_ref(&env, body.git_ref.as_deref())?;
    let ref_key = preview.as_ref().map(PreviewRef::key).unwrap_or_default();
    deps.gates
        .check(actor.workspace, GatedAction::Deploy)
        .await?;
    let target = deps
        .targets
        .select(&[
            body.target.as_deref(),
            deps.settings.default_target.as_deref(),
        ])
        .ok_or_else(|| OneError::NotConfigured("no deploy target is configured here".into()))?;
    let id = new_id();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::insert(
        &mut tx,
        &store::NewDeployment {
            id: &id,
            workspace: actor.workspace,
            project_id: &project.id,
            env: &env,
            ref_key: &ref_key,
            target: target.id(),
            git_ref: body.git_ref.as_deref(),
            source,
            created_by: actor.principal.account().map(|a| a.to_string()),
        },
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.created",
        &format!("deployment:{id}"),
        json!({ "project": project.slug, "env": env, "ref": preview.as_ref().map(PreviewRef::key),
                "target": target.id() }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "deployment.created",
        json!({ "id": id, "project_id": project.id, "env": env }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    let request = DeployRequest {
        deployment_id: id.clone(),
        project: project.clone(),
        environment: env,
        git_ref: body.git_ref,
        preview,
        actor: actor.account_for(&project),
        // A person (or their key, or the assistant for them) asked; a platform re-bake only runs
        // as the creator, and a workflow run (spec 082) for its saver: neither chose to build what
        // was pushed, so neither build gets the person's identity.
        started_by_actor: started_by_actor(&actor.principal),
        scoped: actor.principal.team_sso(),
    };
    let accepted = target.deploy(&request).await;
    if let Ok(a) = &accepted
        && let Some(job) = &a.job
    {
        let _ = sqlx::query("UPDATE p_deployments.deployments SET job = $2 WHERE id = $1")
            .bind(&id)
            .bind(job)
            .execute(&deps.pool)
            .await;
    }
    if let Err(e) = accepted {
        // The target refused: say so on the row instead of leaving it queued forever.
        Reporter(deps.clone())
            .report(
                &id,
                DeployUpdate {
                    status: Some(DeployStatus::Error),
                    ..DeployUpdate::default()
                },
            )
            .await?;
        return Err(e);
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let mut d = store::get(&mut conn, actor.workspace, &id).await?;
    d.project = Some(project.slug);
    Ok(d)
}

/// Re-points `alias` (an environment, or a preview ref of it) of the deployment's project at its
/// render (promote) or at an older one (rollback).
async fn repoint(
    deps: &Deps,
    actor: &Actor,
    project: &ProjectRef,
    to: &Deployment,
    alias: &SiteAlias,
    rolled_back: bool,
) -> Result<Deployment, OneError> {
    let env = alias.environment.as_str();
    let ref_key = alias.ref_key();
    if to.status != "ready" {
        return Err(OneError::invalid(
            "only a ready deployment can be promoted or rolled back to",
        ));
    }
    let render = to
        .render_id
        .clone()
        .ok_or_else(|| OneError::invalid("that deployment has no render to point at"))?;
    let target = deps.targets.get(&to.target).ok_or_else(|| {
        OneError::NotConfigured(format!("the `{}` target is not configured", to.target))
    })?;
    if !target.can_repoint() {
        return Err(OneError::invalid(format!(
            "unsupported: the `{}` target cannot re-point without a rebuild",
            to.target
        )));
    }
    deps.gates
        .check(actor.workspace, GatedAction::Repoint)
        .await?;
    // Under the alias's lock, as going live is: the site and the pointer move together.
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::lock_alias(&mut tx, &project.id, env, &ref_key).await?;
    target.repoint(project, alias, &render).await?;
    store::set_pointer(&mut tx, &project.id, env, &ref_key, &to.id, rolled_back).await?;
    let action = if rolled_back {
        "deployment.rolled_back"
    } else {
        "deployment.promoted"
    };
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        action,
        &format!("deployment:{}", to.id),
        json!({ "project": project.slug, "env": env, "ref": alias.preview.as_ref().map(PreviewRef::key),
                "render": render }),
    )
    .await?;
    let preview = alias.preview.as_ref().map(PreviewRef::key);
    publish(
        &mut tx,
        actor.workspace,
        action,
        json!({ "id": to.id, "project_id": project.id, "env": env, "ref": preview }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    release_is_current(deps, to).await;
    Ok(to.clone())
}

async fn promote_op(deps: &Deps, actor: &Actor, id: &str) -> Result<Deployment, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let d = store::get(&mut conn, actor.workspace, id).await?;
    drop(conn);
    let project = deps.projects.by_id(&d.project_id).await?;
    repoint(
        deps,
        actor,
        &project,
        &d,
        &SiteAlias::env("production"),
        false,
    )
    .await
}

async fn rollback_op(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    env: Option<&str>,
    git_ref: Option<&str>,
    to: Option<&str>,
) -> Result<Deployment, OneError> {
    let project = deps.projects.resolve(actor.workspace, slug).await?;
    let env = env.unwrap_or(if git_ref.is_some() {
        "preview"
    } else {
        "production"
    });
    let preview = preview_ref(env, git_ref)?;
    if git_ref.is_some() && preview.is_none() {
        return Err(OneError::invalid(
            "only the preview environment has per-ref previews",
        ));
    }
    let alias = SiteAlias {
        environment: env.to_owned(),
        preview,
    };
    let ref_key = alias.ref_key();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let target_row = if let Some(id) = to {
        let d = store::get(&mut conn, actor.workspace, id).await?;
        if d.project_id != project.id {
            return Err(OneError::not_found("deployment"));
        }
        // A preview ref goes back only to one of its own builds.
        if alias.preview.is_some()
            && (d.env != alias.environment || d.preview.as_deref() != Some(ref_key.as_str()))
        {
            return Err(OneError::invalid(
                "that deployment is not one of this preview ref's",
            ));
        }
        d
    } else {
        // Bare rollback: the ready deployment before the one serving now.
        let current: Option<String> = sqlx::query(
            "SELECT deployment_id FROM p_deployments.pointers
              WHERE project_id = $1 AND env = $2 AND ref_key = $3",
        )
        .bind(&project.id)
        .bind(env)
        .bind(&ref_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?
        .map(|r| r.try_get("deployment_id"))
        .transpose()
        .map_err(pg)?;
        let r = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM p_deployments.deployments d
              WHERE project_id = $1 AND env = $2 AND ref_key = $4 AND status = 'ready'
                AND render_id IS NOT NULL
                AND ($3::text IS NULL OR (id <> $3 AND created_at < (
                    SELECT created_at FROM p_deployments.deployments WHERE id = $3)))
              ORDER BY created_at DESC, id DESC LIMIT 1",
            store::COLUMNS
        )))
        .bind(&project.id)
        .bind(env)
        .bind(current)
        .bind(&ref_key)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::invalid("there is no earlier ready deployment to roll back to"))?;
        store::row(&r)?
    };
    drop(conn);
    repoint(deps, actor, &project, &target_row, &alias, true).await
}

/// Platform-initiated deploys (re-bakes from the data-repo watch).
struct PlatformDeployer(Deps);

#[async_trait]
impl ever_one_deploy_api::Deployer for PlatformDeployer {
    async fn deploy(
        &self,
        project: &ProjectRef,
        environment: &str,
        git_ref: Option<&str>,
        source: &str,
    ) -> Result<String, OneError> {
        let actor = Actor {
            principal: Principal::System,
            workspace: project.workspace,
        };
        let d = deploy_from(
            &self.0,
            &actor,
            Deploy {
                project: project.slug.clone(),
                environment: Some(environment.to_owned()),
                git_ref: git_ref.map(str::to_owned),
                target: None,
            },
            source,
        )
        .await?;
        Ok(d.id)
    }
}

// ── HTTP ────────────────────────────────────────────────────────────────────

async fn actor(deps: &Deps, p: &Principal, permission: &str) -> ApiResult<Actor> {
    let a = Access::require(&deps.pool, &deps.tenancy, p, permission).await?;
    Ok(Actor {
        principal: a.principal,
        workspace: a.workspace,
    })
}

/// Spec 044 / H23: `permission` held somewhere, then on the object `scope` reads (decision 9).
async fn actor_on<F, Fut>(
    deps: &Deps,
    p: &Principal,
    permission: &str,
    scope: F,
) -> ApiResult<Actor>
where
    F: FnOnce(WorkspaceId) -> Fut + Send,
    Fut: std::future::Future<Output = Result<AccessScope, OneError>> + Send,
{
    let a = Access::require_on(&deps.pool, &deps.tenancy, p, permission, scope).await?;
    Ok(Actor {
        principal: a.principal,
        workspace: a.workspace,
    })
}

/// Spec 044 / H23: `permission` held somewhere; the list then keeps what it reaches.
async fn actor_anywhere(deps: &Deps, p: &Principal, permission: &str) -> ApiResult<Actor> {
    let a = Access::require_anywhere(&deps.pool, &deps.tenancy, p, permission).await?;
    Ok(Actor {
        principal: a.principal,
        workspace: a.workspace,
    })
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    project: Option<String>,
    env: Option<String>,
    /// Only the rollouts of this resource (`res_…`).
    resource: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let a = actor_anywhere(&deps, &p, "deployments:read").await?;
    Ok(Json(list_page(&deps, &p, a.workspace, q).await?))
}

/// `GET /v1/deployments/resources/{id}` (decision 26): a resource's deployments, newest first.
async fn resource_deployments(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Query(mut q): Query<ListQuery>,
) -> ApiResult<Json<Value>> {
    let a = actor_anywhere(&deps, &p, "deployments:read").await?;
    q.resource = Some(id);
    Ok(Json(list_page(&deps, &p, a.workspace, q).await?))
}

/// One page of the deployments `p` reaches in `workspace` (`deployments:read` is held somewhere).
async fn list_page(
    deps: &Deps,
    p: &Principal,
    workspace: WorkspaceId,
    q: ListQuery,
) -> Result<Value, OneError> {
    let mut visible = scope::Visible::of(deps, p, workspace, "deployments:read").await?;
    let project = match q.project.as_deref().filter(|s| !s.is_empty()) {
        Some(slug) => Some(deps.projects.resolve(workspace, slug).await?),
        None => None,
    };
    if project.as_ref().is_some_and(|p| !visible.touches(&p.id)) {
        return Err(OneError::not_found("project"));
    }
    let limit = q.limit.unwrap_or(50).clamp(1, 50);
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM p_deployments.deployments
          WHERE workspace_id = $1
            AND ($2::text IS NULL OR project_id = $2)
            AND ($3::text IS NULL OR env = $3)
            AND ($4::text IS NULL OR id < $4)
            AND ($6::text IS NULL OR resource_id = $6)
          ORDER BY id DESC LIMIT $5",
        store::COLUMNS
    )))
    .bind(workspace.to_string())
    .bind(project.as_ref().map(|p| p.id.as_str()))
    .bind(q.env.as_deref())
    .bind(q.cursor.as_deref())
    .bind(limit + 1)
    .bind(q.resource.as_deref())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let more = i64::try_from(rows.len()).unwrap_or(0) > limit;
    let slugs: std::collections::HashMap<String, String> = deps
        .projects
        .list(workspace)
        .await?
        .into_iter()
        .map(|p| (p.id, p.slug))
        .collect();
    let mut items = Vec::new();
    // The cursor follows the rows read, not the rows kept: a filtered page can be shorter.
    let mut last = None;
    for r in rows.iter().take(usize::try_from(limit).unwrap_or(50)) {
        let mut d = store::row(r)?;
        last = Some(d.id.clone());
        if !visible
            .passes(
                deps,
                workspace,
                d.resource_id.as_deref(),
                &d.project_id,
                &d.env,
            )
            .await?
        {
            continue;
        }
        d.project = slugs.get(&d.project_id).cloned();
        items.push(d);
    }
    let next = if more { last } else { None };
    Ok(json!({ "items": items, "nextCursor": next }))
}

async fn bundle_input(
    deps: &Deps,
    p: &Principal,
    id: String,
    mut input: Value,
) -> ApiResult<(Actor, Value)> {
    let actor = actor_on(deps, p, "deployments:create", |ws| {
        scope::resource(deps, ws, &id)
    })
    .await?;
    let fields = input
        .as_object_mut()
        .ok_or_else(|| OneError::invalid("expected a private App request"))?;
    if fields
        .insert("resource".into(), Value::String(id))
        .is_some()
    {
        return Err(OneError::invalid("the resource is selected by the path").into());
    }
    Ok((actor, input))
}

async fn deploy_bundle(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(value): Json<Value>,
) -> ApiResult<Json<Value>> {
    let (actor, input) = bundle_input(&deps, &p, id, value).await?;
    Ok(Json(private::actions::request(&deps, &actor, input).await?))
}

async fn review_bundle(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(value): Json<Value>,
) -> ApiResult<Json<Value>> {
    let (actor, input) = bundle_input(&deps, &p, id, value).await?;
    Ok(Json(private::actions::review(&deps, &actor, &input).await?))
}

async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Deployment>> {
    let a = actor_on(&deps, &p, "deployments:read", |ws| {
        scope::deployment(&deps, ws, &id)
    })
    .await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let d = store::get(&mut conn, a.workspace, &id).await?;
    drop(conn);
    Ok(Json(rollouts::settled(&deps, a.workspace, d).await?))
}

/// `POST /v1/deployments/resources/{id}` (spec 031 / H10 decision 26): deploys one resource
/// through the pipeline; `202` with the deployment and its program.
async fn deploy_resource(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<pipelines::DeployBody>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor_on(&deps, &p, "deployments:create", |ws| {
        scope::resource(&deps, ws, &id)
    })
    .await?;
    let order = pipelines::order_of(&a, &id, body.map(|Json(b)| b).unwrap_or_default())?;
    let requested = pipelines::start(&deps, order, "api").await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let d = store::get(&mut conn, a.workspace, &requested.deployment).await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "deployment": d, "program": requested.program, "queued": requested.queued })),
    ))
}

/// `POST /v1/deployments/environments/{id}/deploy` (spec 031 / H10 decision 6): a group deploy
/// of the environment; `202` with its program and its waves.
async fn deploy_environment(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor_on(&deps, &p, "deployments:create", |ws| {
        scope::environment_by_id(&deps, ws, &id)
    })
    .await?;
    let mut input: group::DeployEnvironment = match body {
        Some(Json(v)) => serde_json::from_value(v)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?,
        None => group::DeployEnvironment::default(),
    };
    input.environment = id;
    let out = group::deploy_environment(&deps, &a, input).await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

#[derive(Debug, Deserialize)]
struct HooksQuery {
    project: String,
}

/// `GET /v1/deployments/deploy-hooks?project={slug}`.
async fn hooks_list(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<HooksQuery>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "deployments:read").await?;
    Ok(Json(hooks::list(&deps, &a, &q.project).await?))
}

/// `POST /v1/deployments/deploy-hooks?project={slug}`: its token and secret, once.
async fn hooks_create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<HooksQuery>,
    Json(mut body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor(&deps, &p, "deployments:manage").await?;
    if let Some(map) = body.as_object_mut() {
        map.insert("project".into(), json!(q.project));
    }
    let input: hooks::CreateHook = serde_json::from_value(body)
        .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
    Ok((
        StatusCode::CREATED,
        Json(hooks::create(&deps, &a, input).await?),
    ))
}

/// `DELETE /v1/deployments/deploy-hooks/{id}`.
async fn hooks_revoke(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "deployments:manage").await?;
    Ok(Json(hooks::revoke(&deps, &a, &id).await?))
}

/// `POST /v1/deployments/deploy-hooks/{id}/rotate`.
async fn hooks_rotate(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "deployments:manage").await?;
    Ok(Json(hooks::rotate(&deps, &a, &id).await?))
}

/// `POST /v1/hooks/deploy/{hook}` (decision 7), on the root router: no session, the hook's own
/// proof. A query string is never read.
async fn hook_called(
    State(deps): State<Deps>,
    Path(hook): Path<String>,
    ip: ever_one_http_api::ClientIp,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let proof = hooks::Proof {
        bearer: header("authorization").and_then(|v| v.strip_prefix("Bearer ").map(str::to_owned)),
        timestamp: header("x-ever-timestamp"),
        signature: header("x-ever-signature-256"),
    };
    let answer = |code: StatusCode, body: Value| (code, Json(body)).into_response();
    match hooks::called(&deps, &hook, &ip.rate_key(), &proof, &body).await {
        Ok(hooks::Called::Started(v)) => answer(StatusCode::ACCEPTED, v),
        Ok(hooks::Called::Invalid(why)) => answer(StatusCode::BAD_REQUEST, json!({ "error": why })),
        Ok(hooks::Called::Unauthorized) => {
            answer(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }))
        }
        Ok(hooks::Called::Gone) => {
            answer(StatusCode::NOT_FOUND, json!({ "error": "no such hook" }))
        }
        Ok(hooks::Called::TooMany) => answer(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "too many calls" }),
        ),
        Err(e) => ApiError::from(e).into_response(),
    }
}

#[derive(Debug, Default, Deserialize)]
struct DecisionBody {
    #[serde(default)]
    comment: Option<String>,
}

/// `POST /v1/deployments/{id}/approve` (decision 22).
async fn approve_http(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<DecisionBody>>,
) -> ApiResult<Json<Value>> {
    // Spec 044 / H23 decision 18: reading the deployment is enough to ask; who decides is the
    // approval policy's answer (`manual::decide`).
    let a = actor_on(&deps, &p, "deployments:read", |ws| {
        scope::deployment(&deps, ws, &id)
    })
    .await?;
    let comment = body.and_then(|Json(b)| b.comment);
    Ok(Json(
        manual::decide(&deps, &a, &id, true, comment.as_deref()).await?,
    ))
}

/// `POST /v1/deployments/{id}/reject` (decision 22).
async fn reject_http(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<DecisionBody>>,
) -> ApiResult<Json<Value>> {
    // Spec 044 / H23 decision 18: reading the deployment is enough to ask; who decides is the
    // approval policy's answer (`manual::decide`).
    let a = actor_on(&deps, &p, "deployments:read", |ws| {
        scope::deployment(&deps, ws, &id)
    })
    .await?;
    let comment = body.and_then(|Json(b)| b.comment);
    Ok(Json(
        manual::decide(&deps, &a, &id, false, comment.as_deref()).await?,
    ))
}

/// `POST /v1/deployments/resources/{id}/{restart|stop|start}` (decision 8).
async fn lifecycle_resource(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path((id, action)): Path<(String, String)>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    use ever_one_deploy_api::pipeline::Lifecycle;
    let action = match action.as_str() {
        "restart" => Lifecycle::Restart,
        "stop" => Lifecycle::Stop,
        "start" => Lifecycle::Start,
        _ => return Err(OneError::not_found("action").into()),
    };
    let a = actor(&deps, &p, "deployments:write").await?;
    Ok((
        StatusCode::ACCEPTED,
        Json(manual::lifecycle(&deps, &a, &id, action).await?),
    ))
}

/// `POST /v1/deployments/resources/{id}/release-lock`.
async fn release_lock(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "deployments:write").await?;
    Ok(Json(manual::release_lock(&deps, &a, &id).await?))
}

/// `POST /v1/deployments/resources/{id}/rollback` (decision 18).
async fn rollback_resource(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor(&deps, &p, "deployments:write").await?;
    let mut input: manual::Rollback = match body {
        Some(Json(v)) => serde_json::from_value(v)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?,
        None => manual::Rollback::default(),
    };
    input.resource = id;
    Ok((
        StatusCode::ACCEPTED,
        Json(manual::rollback(&deps, &a, input).await?),
    ))
}

/// `POST /v1/deployments/resources/{id}/promote` (decision 19).
async fn promote_resource(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor(&deps, &p, "deployments:write").await?;
    let mut input: manual::Promote = serde_json::from_value(body)
        .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
    input.resource = id;
    Ok((
        StatusCode::ACCEPTED,
        Json(manual::promote(&deps, &a, input).await?),
    ))
}

#[derive(Debug, Deserialize)]
struct DiffQuery {
    to: String,
}

/// `GET /v1/deployments/releases/{a}/diff?to={b}` (decision 21).
async fn release_diff(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(release): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<Json<Value>> {
    let a = actor(&deps, &p, "deployments:read").await?;
    Ok(Json(
        manual::diff(&deps, a.workspace, &release, &q.to).await?,
    ))
}

async fn start_rollout(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<rollouts::Start>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let a = actor_on(&deps, &p, "deployments:create", |ws| {
        scope::resource(&deps, ws, &body.resource)
    })
    .await?;
    let out = rollouts::start(&deps, &a, body, "api").await?;
    Ok((StatusCode::ACCEPTED, Json(out)))
}

#[derive(Debug, Deserialize)]
struct ProjectQuery {
    project: String,
}

async fn current(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Query(q): Query<ProjectQuery>,
) -> ApiResult<Json<Vec<Pointer>>> {
    let a = actor_anywhere(&deps, &p, "deployments:read").await?;
    let mut visible = scope::Visible::of(&deps, &p, a.workspace, "deployments:read").await?;
    let project = deps.projects.resolve(a.workspace, &q.project).await?;
    if !visible.touches(&project.id) {
        return Err(OneError::not_found("project").into());
    }
    let pointers = {
        let mut conn = deps
            .pool
            .acquire()
            .await
            .map_err(|e| ApiError::from(pg(e)))?;
        store::pointers(&mut conn, &project.id).await?
    };
    let mut kept = Vec::with_capacity(pointers.len());
    for pointer in pointers {
        if visible
            .passes(&deps, a.workspace, None, &project.id, &pointer.env)
            .await?
        {
            kept.push(pointer);
        }
    }
    Ok(Json(kept))
}

async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Deploy>,
) -> ApiResult<(StatusCode, Json<Deployment>)> {
    let a = actor_on(&deps, &p, "deployments:create", |ws| {
        scope::environment(&deps, ws, &body.project, body.environment.as_deref())
    })
    .await?;
    Ok((StatusCode::CREATED, Json(deploy_op(&deps, &a, body).await?)))
}

async fn promote(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Deployment>> {
    let a = actor_on(&deps, &p, "deployments:write", |ws| {
        scope::promotion(&deps, ws, &id)
    })
    .await?;
    Ok(Json(promote_op(&deps, &a, &id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    project: String,
    environment: Option<String>,
    /// A preview ref (`preview` environment) to roll back instead of the environment itself.
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    to: Option<String>,
}

async fn rollback(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Rollback>,
) -> ApiResult<Json<Deployment>> {
    let a = actor_on(&deps, &p, "deployments:write", |ws| {
        scope::environment(&deps, ws, &body.project, body.environment.as_deref())
    })
    .await?;
    Ok(Json(
        rollback_op(
            &deps,
            &a,
            &body.project,
            body.environment.as_deref(),
            body.git_ref.as_deref(),
            body.to.as_deref(),
        )
        .await?,
    ))
}

async fn cancel(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<Deployment>> {
    let a = actor_on(&deps, &p, "deployments:write", |ws| {
        scope::deployment(&deps, ws, &id)
    })
    .await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    let d = store::get(&mut conn, a.workspace, &id).await?;
    drop(conn);
    if d.resource_id.is_some() {
        return Ok(Json(rollouts::cancel(&deps, &a, d).await?));
    }
    if let Some(t) = deps.targets.get(&d.target) {
        let job: Option<String> =
            sqlx::query("SELECT job FROM p_deployments.deployments WHERE id = $1")
                .bind(&d.id)
                .fetch_optional(&deps.pool)
                .await
                .map_err(|e| ApiError::from(pg(e)))?
                .and_then(|r| r.try_get("job").ok());
        t.cancel(&d.id, job.as_deref()).await?;
    }
    Reporter(deps.clone())
        .report(
            &d.id,
            DeployUpdate {
                status: Some(DeployStatus::Canceled),
                ..DeployUpdate::default()
            },
        )
        .await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(store::get(&mut conn, a.workspace, &id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Ingest {
    /// The project's slug, or —
    #[serde(default)]
    project: Option<String>,
    /// — its data repo as the provider reports it (`owner/repo`, on `host`, default any): the
    /// repo→project lookup (R77).
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    host: Option<String>,
    environment: Option<String>,
    target: String,
    commit: Option<String>,
    render_id: String,
    url: Option<String>,
    status: Option<String>,
}

/// A caller-supplied field as the audit log keeps it: at most 200 characters.
fn clip(value: Option<&str>) -> Option<String> {
    value.map(|v| v.chars().take(200).collect())
}

/// The project a reported deploy belongs to: by slug, or through the repo→project lookup.
async fn attribute(
    deps: &Deps,
    workspace: WorkspaceId,
    body: &Ingest,
) -> Result<Option<ever_one_project_registry_api::ProjectRef>, OneError> {
    // A slug the caller names must exist (a typo is an error, not a silent drop).
    if let Some(slug) = body.project.as_deref() {
        return deps.projects.resolve(workspace, slug).await.map(Some);
    }
    // `owner/repo`; a GitLab owner is the whole namespace (`group/sub`), so split at the last `/`.
    let Some((owner, repo)) = body.repo.as_deref().and_then(|r| r.rsplit_once('/')) else {
        return Ok(None);
    };
    Ok(deps.projects.list(workspace).await?.into_iter().find(|p| {
        p.owner.eq_ignore_ascii_case(owner)
            && p.repo.eq_ignore_ascii_case(repo)
            && body.host.as_deref().is_none_or(|h| h == p.provider)
    }))
}

/// A reported deploy no project of the team claims: dropped, and logged for the team (R77).
async fn drop_unattributed(deps: &Deps, a: &Actor, body: &Ingest) -> ApiResult<Response> {
    tracing::info!(
        workspace = %a.workspace,
        project = ?body.project,
        repo = ?body.repo,
        target = %body.target,
        "deployments: an unattributed deploy was dropped"
    );
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&a.principal, "deployment.unattributed")
            .in_workspace(a.workspace)
            .data(json!({
                "repo": clip(body.repo.as_deref()), "host": clip(body.host.as_deref()),
                "target": clip(Some(&body.target)), "render_id": body.render_id,
            })),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "dropped": "unattributed" })),
    )
        .into_response())
}

/// R77: one row per shipped deploy, attributed by project slug or through the repo→project
/// lookup; no content, no log body, no token. A named slug that does not exist is a 404; a repo
/// that no project of the team uses is dropped and logged (`202 {"dropped": "unattributed"}`),
/// never guessed.
async fn ingest(
    State(deps): State<Deps>,
    CurrentPrincipal(p): CurrentPrincipal,
    Json(body): Json<Ingest>,
) -> ApiResult<Response> {
    let a = actor(&deps, &p, "deployments:create").await?;
    let env = body
        .environment
        .clone()
        .unwrap_or_else(|| "production".into());
    if !valid_environment(&env) || body.render_id.is_empty() || body.render_id.len() > 200 {
        return Err(ApiError::invalid("invalid environment or render id"));
    }
    // Platform renders (`rnd_…`) are reported by their targets only.
    if body.render_id.starts_with("rnd_") {
        return Err(ApiError::invalid(
            "render ids starting with rnd_ are reserved",
        ));
    }
    let Some(project) = attribute(&deps, a.workspace, &body).await? else {
        return drop_unattributed(&deps, &a, &body).await;
    };
    let url = body
        .url
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
    let status = body
        .status
        .as_deref()
        .and_then(DeployStatus::parse)
        .unwrap_or(DeployStatus::Unknown);
    let mut tx = deps.pool.begin().await.map_err(|e| ApiError::from(pg(e)))?;
    let existing: Option<String> = sqlx::query(
        "SELECT id FROM p_deployments.deployments WHERE project_id = $1 AND render_id = $2",
    )
    .bind(&project.id)
    .bind(&body.render_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ApiError::from(pg(e)))?
    .map(|r| r.try_get("id"))
    .transpose()
    .map_err(|e| ApiError::from(pg(e)))?;
    let id = if let Some(id) = existing {
        id
    } else {
        let id = new_id();
        store::insert(
            &mut tx,
            &store::NewDeployment {
                id: &id,
                workspace: a.workspace,
                project_id: &project.id,
                env: &env,
                // External targets report their own URLs: an ingested deploy is env-level.
                ref_key: "",
                target: &body.target,
                git_ref: None,
                source: "cli",
                created_by: a.principal.account().map(|x| x.to_string()),
            },
        )
        .await?;
        id
    };
    tx.commit().await.map_err(|e| ApiError::from(pg(e)))?;
    Reporter(deps.clone())
        .report(
            &id,
            DeployUpdate {
                status: Some(status),
                commit: body.commit,
                render_id: Some(body.render_id),
                url,
                pending_reason: None,
            },
        )
        .await?;
    let mut conn = deps
        .pool
        .acquire()
        .await
        .map_err(|e| ApiError::from(pg(e)))?;
    Ok(Json(store::get(&mut conn, a.workspace, &id).await?).into_response())
}

// ── actions ─────────────────────────────────────────────────────────────────

fn actor_of(cx: &ActionContext) -> Actor {
    Actor {
        principal: cx.principal.clone(),
        workspace: cx.workspace,
    }
}

/// An action's dependencies; `None` in an action built only to describe itself (the `OpenAPI`
/// document is made without a running plugin).
fn started(deps: Option<&Deps>) -> Result<&Deps, OneError> {
    deps.ok_or_else(|| OneError::NotConfigured("the deployments plugin has not started".into()))
}

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:block $(, object = |$sd:ident, $scx:ident, $sin:ident| $scope:expr)? $(, shown_once = [$($shown:literal),+ $(,)?])?) => {
        struct $ty(Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            fn destructive(&self) -> bool {
                $destructive
            }
            $(
                fn shown_once(&self) -> &'static [&'static str] {
                    &[$($shown),+]
                }
            )?
            $(
                fn scoping(&self) -> Scoping {
                    Scoping::Object
                }
                async fn object_scope(
                    &self,
                    $scx: &ActionContext,
                    $sin: &Value,
                ) -> Result<AccessScope, OneError> {
                    let $sd = started(self.0.as_ref())?;
                    $scope
                }
            )?
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = started(self.0.as_ref())?;
                $body
            }
        }
    };
}

action!(
    BundleAction,
    "deployments.bundle",
    "Plan an authenticated private App on an existing resource. Queue only with the exact approve_plan digest.",
    "deployments:create",
    false,
    private::actions::request_schema(),
    |deps, cx, input| {
        if input["workspace_id"] != cx.workspace.to_string() {
            return Err(OneError::forbidden("the selected App workspace changed"));
        }
        private::actions::request(deps, &actor_of(cx), input).await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    ReviewBundleAction,
    "deployments.bundle_review",
    "Review, confirm or revoke this account's private App placement in a browser session.",
    "deployments:create",
    false,
    private::actions::review_schema(),
    |deps, cx, input| {
        if !cx.principal.is_browser() {
            return Err(OneError::forbidden(
                "private placement review requires a browser session",
            ));
        }
        private::actions::review(deps, &actor_of(cx), &input).await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    DeployAction,
    "deployments.deploy",
    "Deploy a resource through its pipeline (`resource`, with at most one of `commit`, `image` and `release`; none deploys its head), or a Zero project (`project`: build its render and serve it) to an environment (production by default).",
    "deployments:create",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "A resource's id (res_…)" },
        "commit": { "type": "string", "description": "The commit to build (a resource)" },
        "upload_id": { "type": "string", "description": "Require this attached upload" },
        "expected_generation": { "type": "integer", "minimum": 1, "description": "Resource generation for upload_id" },
        "image": { "type": "string", "description": "An image by digest or tag (a resource)" },
        "release": { "type": "string", "description": "An earlier release (rel_…) to deploy back (a resource)" },
        "force_rebuild": { "type": "boolean" },
        "no_cache": { "type": "boolean" },
        "outside_window": { "type": "boolean", "description": "Deploy outside the environment's deploy windows (audited)" },
        "note": { "type": "string", "maxLength": 500 },
        "project": { "type": "string", "description": "A Zero project's slug" },
        "environment": { "type": "string" },
        "ref": { "type": "string" }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        if let Some(resource) = input.get("resource").and_then(Value::as_str) {
            let resource = resource.to_owned();
            let mut body = input.clone();
            if let Some(m) = body.as_object_mut() {
                m.remove("resource");
            }
            let body: pipelines::DeployBody = serde_json::from_value(body)
                .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
            let order = pipelines::order_of(&actor_of(cx), &resource, body)?;
            let requested = pipelines::start(deps, order, "api").await?;
            return Ok(json!({ "deployment": requested.deployment,
                              "program": requested.program, "queued": requested.queued }));
        }
        let d = deploy_op(
            deps,
            &actor_of(cx),
            Deploy {
                project: required_str(&input, "project")?.to_owned(),
                environment: input
                    .get("environment")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                git_ref: input.get("ref").and_then(Value::as_str).map(str::to_owned),
                target: None,
            },
        )
        .await?;
        Ok(json!(d))
    },
    object = |deps, cx, input| match input.get("resource").and_then(Value::as_str) {
        Some(resource) => scope::resource(deps, cx.workspace, resource).await,
        None => {
            scope::environment(
                deps,
                cx.workspace,
                required_str(input, "project")?,
                input.get("environment").and_then(Value::as_str),
            )
            .await
        }
    }
);

action!(
    DeployEnvironmentAction,
    "deployments.deploy_environment",
    "Deploy every placed resource of an environment (or the ones named) in the order their depends_on names, or, when none declares depends_on, in the order of their refs (a resource after the outputs it references; a cycle of references deploys in parallel and the answer lists it in `cycles`): a dependency's pipeline ends ready before its dependents start, a few at a time.",
    "deployments:create",
    false,
    json!({ "type": "object", "properties": {
        "environment": { "type": "string", "description": "The environment's id (env_…)" },
        "resources": { "type": "array", "items": { "type": "string" }, "maxItems": 500,
                       "description": "Only these resources (res_…)" },
        "outside_window": { "type": "boolean", "description": "Deploy outside the environment's deploy windows (audited)" },
        "note": { "type": "string", "maxLength": 500 }
    }, "required": ["environment"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: group::DeployEnvironment = serde_json::from_value(input)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
        group::deploy_environment(deps, &actor_of(cx), input).await
    },
    object = |deps, cx, input| scope::environment_by_id(
        deps,
        cx.workspace,
        required_str(input, "environment")?
    )
    .await
);

action!(
    PromoteAction,
    "deployments.promote",
    "Promote a resource's release into the same-named resource of another environment (`resource`, `to_environment`: its digests with the target's own configuration, deployed by the target's pipeline), or serve a Zero deployment's render in production (`id`: a re-point, no rebuild).",
    "deployments:write",
    true,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource whose release is promoted (res_…)" },
        "to_environment": { "type": "string", "description": "The target environment's name" },
        "release": { "type": "string", "description": "The release to promote (the resource's current one by default)" },
        "outside_window": { "type": "boolean" },
        "note": { "type": "string", "maxLength": 500 },
        "id": { "type": "string", "description": "A Zero deployment (dpl_…)" }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        if input.get("resource").is_some() {
            let input: manual::Promote = serde_json::from_value(input)
                .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
            return manual::promote(deps, &actor_of(cx), input).await;
        }
        Ok(json!(
            promote_op(deps, &actor_of(cx), required_str(&input, "id")?).await?
        ))
    },
    object = |deps, cx, input| match input.get("resource").and_then(Value::as_str) {
        Some(resource) => scope::resource(deps, cx.workspace, resource).await,
        None => scope::promotion(deps, cx.workspace, required_str(input, "id")?).await,
    }
);

action!(
    RestartAction,
    "deployments.restart",
    "Restart a resource: its current release rolled out again with every replica replaced (no build, no new release).",
    "deployments:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        manual::lifecycle(
            deps,
            &actor_of(cx),
            required_str(&input, "resource")?,
            ever_one_deploy_api::pipeline::Lifecycle::Restart,
        )
        .await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    StopAction,
    "deployments.stop",
    "Stop a resource: every process to 0 replicas; its release and routes stay.",
    "deployments:write",
    true,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        manual::lifecycle(
            deps,
            &actor_of(cx),
            required_str(&input, "resource")?,
            ever_one_deploy_api::pipeline::Lifecycle::Stop,
        )
        .await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    StartAction,
    "deployments.start",
    "Start a stopped resource: its current release at its own replicas again.",
    "deployments:write",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        manual::lifecycle(
            deps,
            &actor_of(cx),
            required_str(&input, "resource")?,
            ever_one_deploy_api::pipeline::Lifecycle::Start,
        )
        .await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    ReleaseLockAction,
    "deployments.release_lock",
    "End the pipeline that holds a resource's deploy queue when it is stuck (it waits for a person, or has not moved for 30 minutes), so the queue moves; a working one is refused.",
    "deployments:write",
    true,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource (res_…)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        manual::release_lock(deps, &actor_of(cx), required_str(&input, "resource")?).await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    HooksCreateAction,
    "deployments.hooks_create",
    "Create a deploy hook: a URL a CI job calls to deploy some resources of a project (or an environment's). Its token and signing secret are shown once.",
    "deployments:manage",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" },
        "label": { "type": "string", "maxLength": 100 },
        "resources": { "type": "array", "items": { "type": "string" }, "maxItems": 50 },
        "environment": { "type": "string", "description": "Every placed resource of this environment (env_…)" },
        "allowed_params": { "type": "array", "items": { "enum": ["ref", "commit", "image", "preview_ref", "cancel_previous"] } }
    }, "required": ["project", "label"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: hooks::CreateHook = serde_json::from_value(input)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
        hooks::create(deps, &actor_of(cx), input).await
    },
    // Issued here, kept as a hash and sealed: never shown again.
    shown_once = ["/token", "/secret"]
);

action!(
    HooksListAction,
    "deployments.hooks_list",
    "A project's deploy hooks (never their token or secret).",
    "deployments:read",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "description": "The project's slug" }
    }, "required": ["project"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        hooks::list(deps, &actor, required_str(&input, "project")?).await
    }
);

action!(
    HooksRevokeAction,
    "deployments.hooks_revoke",
    "Revoke a deploy hook: it answers 404 at once.",
    "deployments:manage",
    true,
    json!({ "type": "object", "properties": {
        "hook": { "type": "string", "description": "The hook (dhk_…)" }
    }, "required": ["hook"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        hooks::revoke(deps, &actor, required_str(&input, "hook")?).await
    }
);

action!(
    HooksRotateAction,
    "deployments.hooks_rotate",
    "Rotate a deploy hook's token and secret: the old ones are refused at once; the new ones are shown once.",
    "deployments:manage",
    true,
    json!({ "type": "object", "properties": {
        "hook": { "type": "string", "description": "The hook (dhk_…)" }
    }, "required": ["hook"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        hooks::rotate(deps, &actor, required_str(&input, "hook")?).await
    },
    // Issued here, kept as a hash and sealed: never shown again.
    shown_once = ["/token", "/secret"]
);

action!(
    ApproveAction,
    "deployments.approve",
    "Approve a deployment that waits for approval (never one you asked for).",
    "deployments:read",
    false,
    json!({ "type": "object", "properties": {
        "deployment": { "type": "string", "description": "The deployment (dpl_…)" },
        "comment": { "type": "string", "maxLength": 1000 }
    }, "required": ["deployment"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        manual::decide(
            deps,
            &actor,
            required_str(&input, "deployment")?,
            true,
            input.get("comment").and_then(Value::as_str),
        )
        .await
    },
    object =
        |deps, cx, input| scope::deployment(deps, cx.workspace, required_str(input, "deployment")?)
            .await
);

action!(
    RejectAction,
    "deployments.reject",
    "Reject a deployment that waits for approval: it ends `rejected` before any release command runs.",
    "deployments:read",
    true,
    json!({ "type": "object", "properties": {
        "deployment": { "type": "string", "description": "The deployment (dpl_…)" },
        "comment": { "type": "string", "maxLength": 1000 }
    }, "required": ["deployment"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        manual::decide(
            deps,
            &actor,
            required_str(&input, "deployment")?,
            false,
            input.get("comment").and_then(Value::as_str),
        )
        .await
    },
    object =
        |deps, cx, input| scope::deployment(deps, cx.workspace, required_str(input, "deployment")?)
            .await
);

action!(
    DiffAction,
    "deployments.diff",
    "What changed between two releases: images, variables (secrets only as changed, with versions), ports, routes, sizing, replicas, probes, commands and files.",
    "deployments:read",
    false,
    json!({ "type": "object", "properties": {
        "release": { "type": "string", "description": "The release compared from (rel_…)" },
        "to": { "type": "string", "description": "The release compared to (rel_…)" }
    }, "required": ["release", "to"], "additionalProperties": false }),
    |deps, cx, input| {
        manual::diff(
            deps,
            cx.workspace,
            required_str(&input, "release")?,
            required_str(&input, "to")?,
        )
        .await
    }
);

action!(
    RollbackAction,
    "deployments.rollback",
    "Roll a resource back to an earlier release (`resource`; the one that served before by default; `keep_config` keeps today's configuration, `with_data` restores its pre-deploy snapshots), or roll a Zero environment, or one preview ref of it, back to the previous ready deployment or a given one (`project`).",
    "deployments:write",
    true,
    json!({ "type": "object", "properties": {
        "project": { "type": "string" },
        "environment": { "type": "string" },
        "ref": { "type": "string" },
        "to": { "type": "string" },
        "resource": { "type": "string", "description": "A resource (res_…): `to` is then a release (rel_…)" },
        "keep_config": { "type": "boolean" },
        "run_release_commands": { "type": "boolean" },
        "with_data": { "type": "boolean" },
        "note": { "type": "string", "maxLength": 500 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        if input.get("resource").is_some() {
            let input: manual::Rollback = serde_json::from_value(input)
                .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
            return manual::rollback(deps, &actor_of(cx), input).await;
        }
        Ok(json!(
            rollback_op(
                deps,
                &actor_of(cx),
                required_str(&input, "project")?,
                input.get("environment").and_then(Value::as_str),
                input.get("ref").and_then(Value::as_str),
                input.get("to").and_then(Value::as_str),
            )
            .await?
        ))
    },
    object = |deps, cx, input| match input.get("resource").and_then(Value::as_str) {
        Some(resource) => scope::resource(deps, cx.workspace, resource).await,
        None => {
            scope::environment(
                deps,
                cx.workspace,
                required_str(input, "project")?,
                input.get("environment").and_then(Value::as_str),
            )
            .await
        }
    }
);

/// `deployments.list` (decision 26): what `GET /v1/deployments` answers. A list: the permission
/// held anywhere, and only the deployments the principal reaches.
struct ListAction(Option<Deps>);

#[async_trait]
impl Action for ListAction {
    fn name(&self) -> &'static str {
        "deployments.list"
    }
    fn description(&self) -> &'static str {
        "Deployments, newest first: the workspace's, a project's (`project`, optionally one environment `env`), or a resource's (`resource`); `cursor` (the previous page's `nextCursor`) continues."
    }
    fn input_schema(&self) -> Value {
        json!({ "type": "object", "properties": {
            "project": { "type": "string", "description": "A project's slug" },
            "env": { "type": "string", "description": "An environment's name (with `project`)" },
            "resource": { "type": "string", "description": "A resource (res_…)" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
            "cursor": { "type": "string" }
        }, "additionalProperties": false })
    }
    fn permission(&self) -> &'static str {
        "deployments:read"
    }
    fn scoping(&self) -> Scoping {
        Scoping::Filtered
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = started(self.0.as_ref())?;
        let q: ListQuery = serde_json::from_value(input)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
        list_page(deps, &cx.principal, cx.workspace, q).await
    }
}

action!(
    GetAction,
    "deployments.get",
    "One deployment: its status, phases, notes, release, trigger and message.",
    "deployments:read",
    false,
    json!({ "type": "object", "properties": {
        "deployment": { "type": "string", "description": "The deployment (dpl_…)" }
    }, "required": ["deployment"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "deployment")?;
        let d = {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            store::get(&mut conn, cx.workspace, id).await?
        };
        serde_json::to_value(rollouts::settled(deps, cx.workspace, d).await?)
            .map_err(OneError::internal)
    },
    object =
        |deps, cx, input| scope::deployment(deps, cx.workspace, required_str(input, "deployment")?)
            .await
);

// ── consumers ───────────────────────────────────────────────────────────────

/// Forgets the pointer of a preview whose site the hosting target removed after its quiet period
/// (`hosting.preview_removed`); the ref's deployments stay in the history, and its host stays
/// reserved, so deploying the ref again brings back the same URL.
struct PreviewsRemoved(Deps);

#[async_trait]
impl EventConsumer for PreviewsRemoved {
    fn name(&self) -> &'static str {
        "deployments.previews_removed"
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == "hosting.preview_removed"
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let d = &event.data;
        let (Some(project_id), Some(env), Some(ref_key), Some(render_id)) = (
            d.get("project_id").and_then(Value::as_str),
            d.get("env").and_then(Value::as_str),
            d.get("ref_key").and_then(Value::as_str),
            d.get("render_id").and_then(Value::as_str),
        ) else {
            return Ok(());
        };
        // Only the team that owns the project: the topic names the workspace that published.
        let Ok(project) = self.0.projects.by_id(project_id).await else {
            return Ok(());
        };
        let workspace = project.workspace;
        if event.topic.split(':').nth(1) != Some(workspace.to_string().as_str()) {
            return Ok(());
        }
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        if store::remove_preview_pointer(&mut tx, project_id, env, ref_key, render_id).await? {
            publish(
                &mut tx,
                workspace,
                "deployment.preview_removed",
                json!({ "project_id": project_id, "env": env, "ref": ref_key }),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)
    }
}

action!(
    StartRolloutAction,
    "deployments.rollouts.start",
    "Roll a resource out to the target it is placed on: cut a release from its spec as it stands (or take an existing one), apply it, wait until it is ready. A rollout of the same resource that is still running is never interrupted; this one queues behind it.",
    "deployments:create",
    false,
    json!({ "type": "object", "properties": {
        "resource": { "type": "string", "description": "The resource's id (res_…)" },
        "release": { "type": "string", "description": "An existing release (rel_…) to roll out instead of cutting one" },
        "timeout_seconds": { "type": "integer", "minimum": 10, "maximum": 3600, "description": "How long to wait for readiness (600 by default)" }
    }, "required": ["resource"], "additionalProperties": false }),
    |deps, cx, input| {
        let input: rollouts::Start = serde_json::from_value(input)
            .map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
        rollouts::start(deps, &actor_of(cx), input, "api").await
    },
    object =
        |deps, cx, input| scope::resource(deps, cx.workspace, required_str(input, "resource")?)
            .await
);

action!(
    CancelAction,
    "deployments.cancel",
    "Cancel a deployment that has not finished. A rollout ends at its next step and what ran before keeps serving.",
    "deployments:write",
    false,
    json!({ "type": "object", "properties": {
        "deployment": { "type": "string", "description": "The deployment's id (dpl_…)" }
    }, "required": ["deployment"], "additionalProperties": false }),
    |deps, cx, input| {
        let actor = actor_of(cx);
        let id = required_str(&input, "deployment")?;
        let d = {
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            store::get(&mut conn, actor.workspace, id).await?
        };
        if d.resource_id.is_none() {
            return Err(OneError::invalid(
                "unsupported: this action cancels a resource's rollout; cancel a site's build with POST /v1/deployments/{id}/cancel",
            ));
        }
        serde_json::to_value(rollouts::cancel(deps, &actor, d).await?).map_err(OneError::internal)
    },
    object =
        |deps, cx, input| scope::deployment(deps, cx.workspace, required_str(input, "deployment")?)
            .await
);

// ── wiring ──────────────────────────────────────────────────────────────────

/// Every action, describing itself only (no running plugin): for the `OpenAPI` fragment.
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(DeployAction(d())) as Arc<dyn Action>,
        Arc::new(BundleAction(d())),
        Arc::new(ReviewBundleAction(d())),
        Arc::new(DeployEnvironmentAction(d())),
        Arc::new(PromoteAction(d())),
        Arc::new(DiffAction(d())),
        Arc::new(RestartAction(d())),
        Arc::new(StopAction(d())),
        Arc::new(StartAction(d())),
        Arc::new(ReleaseLockAction(d())),
        Arc::new(ApproveAction(d())),
        Arc::new(RejectAction(d())),
        Arc::new(HooksCreateAction(d())),
        Arc::new(HooksListAction(d())),
        Arc::new(HooksRevokeAction(d())),
        Arc::new(HooksRotateAction(d())),
        Arc::new(RollbackAction(d())),
        Arc::new(StartRolloutAction(d())),
        Arc::new(CancelAction(d())),
        Arc::new(ListAction(d())),
        Arc::new(GetAction(d())),
    ]
}

fn settings(config: &Value) -> PluginResult<Settings> {
    if config.is_null() {
        return Ok(Settings::default());
    }
    serde_json::from_value(config.clone()).map_err(|e| PluginError::config(MANIFEST.id, e))
}

#[async_trait]
impl Plugin for DeploymentsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    /// Spec 044 / H23: role bindings grant this plugin's tokens inside their scope; every route
    /// and action on a deployment checks the object it acts on (`scope.rs`).
    fn hosting_verbs(&self) -> bool {
        true
    }

    fn migrations(&self) -> Option<MigrationSet> {
        Some(MigrationSet {
            schema: "p_deployments",
            migrations: MIGRATIONS,
        })
    }

    fn configure(&self, config: &Value) -> PluginResult<()> {
        settings(config).map(|_| ())
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let r = cx.resources();
        let deps = Deps {
            pool: r.require::<PgPool>(MANIFEST.id)?,
            tenancy: r.require::<TenancyAuthorizer>(MANIFEST.id)?,
            projects: r.require::<ProjectDirectory>(MANIFEST.id)?,
            targets: r.require::<DeployTargets>(MANIFEST.id)?,
            gates: r.get::<DeployGates>().unwrap_or_default(),
            settings: Arc::new(settings(cx.config())?),
            releases: r
                .get::<ever_one_resources_api::Releases>()
                .unwrap_or_default(),
            catalog: r
                .get::<ever_one_resources_api::slots::ResourceCatalog>()
                .unwrap_or_default(),
            specs: r
                .get::<ever_one_resources_api::ResourceSpecs>()
                .unwrap_or_default(),
            directory: r
                .get::<ever_one_deploy_api::workload_target::TargetDirectory>()
                .unwrap_or_default(),
            names: r.get::<ever_one_edge_api::EdgeNames>().unwrap_or_default(),
            adapters: r
                .get::<ever_one_deploy_api::workload_target::WorkloadTargets>()
                .unwrap_or_default(),
            programs: r.get::<ever_one_programs::Starter>(),
            sources: r
                .get::<ever_one_vcs_api::slots::SourceResolver>()
                .unwrap_or_default(),
            builds: r
                .get::<ever_one_deploy_api::pipeline::Builds>()
                .unwrap_or_default(),
            snapshots: r
                .get::<ever_one_deploy_api::pipeline::Snapshots>()
                .unwrap_or_default(),
            approvals: r
                .get::<ever_one_deploy_api::pipeline::DeployApprovals>()
                .unwrap_or_default(),
            artefacts: r
                .get::<ever_one_deploy_api::pipeline::ArtefactChecks>()
                .unwrap_or_default(),
            app_registries: r
                .get::<ever_one_image_registry_api::RegistryReaders>()
                .unwrap_or_default(),
            app_gateways: r
                .get::<ever_one_app_gateway_api::GatewayApps>()
                .unwrap_or_default(),
            app_hosts: r
                .get::<ever_one_app_target_api::PrivateAppHosts>()
                .unwrap_or_default(),
            app_stages: r
                .get::<ever_one_deploy_api::pipeline::stages::AppStages>()
                .unwrap_or_default(),
            app_signers: r
                .get::<ever_one_deploy_api::pipeline::AppSigners>()
                .unwrap_or_default(),
            pushes: r
                .get::<ever_one_deploy_api::pipeline::PushGates>()
                .unwrap_or_default(),
            sealer: r.get::<Arc<ever_one_crypto::Sealer>>(),
            public_url: r
                .get::<ever_one_http_api::PublicUrl>()
                .unwrap_or_else(|| ever_one_http_api::PublicUrl("http://localhost:8970".into())),
        };
        r.require::<DeploymentReports>(MANIFEST.id)?
            .install(Arc::new(Reporter(deps.clone())))
            .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        if let Some(slot) = r.get::<ever_one_deploy_api::Deployers>() {
            slot.install(Arc::new(PlatformDeployer(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        // Spec 031 / H10: the one way other plugins deploy a resource.
        if let Some(slot) = r.get::<ever_one_deploy_api::pipeline::DeployRequests>() {
            slot.install(Arc::new(pipelines::Requester(deps.clone())))
                .map_err(|e| PluginError::init(MANIFEST.id, e))?;
        }
        let _ = self.deps.set(deps);
        Ok(())
    }

    fn register(&self, registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(vec![
            registrar.page("/deployments")?,
            registrar.page("/projects/:project/deployments")?,
        ])
    }

    fn event_consumers(&self) -> Vec<Arc<dyn EventConsumer>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    Arc::new(PreviewsRemoved(d.clone())) as Arc<dyn EventConsumer>,
                    Arc::new(triggers::OnSource(d.clone())),
                    Arc::new(triggers::OnConfig(d.clone())),
                ]
            })
            .unwrap_or_default()
    }

    fn actions(&self) -> Vec<Arc<dyn Action>> {
        self.deps.get().map(|d| with(Some(d))).unwrap_or_default()
    }

    /// A deploy hook's HMAC secret, sealed under its id (`hooks::aad`), re-sealed on key rotation.
    fn sealed_columns(&self) -> &'static [SealedColumn] {
        &[SealedColumn {
            table: "p_deployments.hooks",
            column: "secret_sealed",
            key: &["id"],
            aad: hooks::AAD,
            seals_plain: false,
        }]
    }

    fn core_access(&self) -> &'static [CoreAccess] {
        &[CoreAccess::Programs]
    }

    fn programs(&self) -> Vec<Arc<dyn ProgramDefinition>> {
        self.deps
            .get()
            .map(|d| {
                vec![
                    ever_one_programs::contribute(rollouts::program(d)),
                    ever_one_programs::contribute(private::bundle::Bundle(d.clone())),
                    ever_one_programs::contribute(pipelines::program(d)),
                    ever_one_programs::contribute(group::Group(d.clone())),
                    ever_one_programs::contribute(rollouts::release_commands(d)),
                    ever_one_programs::contribute(rollouts::teardown(d)),
                ]
            })
            .unwrap_or_default()
    }
}

impl HttpSurface for DeploymentsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    /// The deploy hooks' URL (decision 7), outside the plugin's prefix like the platform's other
    /// webhooks.
    fn root_router(&self) -> Option<Router> {
        let deps = self.deps.get().cloned()?;
        Some(
            Router::new()
                .route("/v1/hooks/deploy/{hook}", post(hook_called))
                .with_state(deps),
        )
    }

    fn router(&self) -> Router {
        let Some(deps) = self.deps.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/", get(list).post(create))
            .route("/rollouts", post(start_rollout))
            .route(
                "/resources/{id}",
                get(resource_deployments).post(deploy_resource),
            )
            .route("/resources/{id}/bundle", post(deploy_bundle))
            .route("/resources/{id}/bundle/review", post(review_bundle))
            .route("/resources/{id}/rollback", post(rollback_resource))
            .route("/resources/{id}/promote", post(promote_resource))
            .route("/resources/{id}/release-lock", post(release_lock))
            .route("/deploy-hooks", get(hooks_list).post(hooks_create))
            .route("/deploy-hooks/{id}", axum::routing::delete(hooks_revoke))
            .route("/deploy-hooks/{id}/rotate", post(hooks_rotate))
            .route("/resources/{id}/{action}", post(lifecycle_resource))
            .route("/releases/{id}/diff", get(release_diff))
            .route("/environments/{id}/deploy", post(deploy_environment))
            .route("/current", get(current))
            .route("/rollback", post(rollback))
            .route("/ingest", post(ingest))
            .route("/{id}", get(show))
            .route("/{id}/promote", post(promote))
            .route("/{id}/cancel", post(cancel))
            .route("/{id}/approve", post(approve_http))
            .route("/{id}/reject", post(reject_http))
            .with_state(deps)
    }

    fn topics(&self) -> &'static [TopicRule] {
        &[TopicRule {
            prefix: "deployments:",
            access: TopicAccess::Workspace {
                permission: "deployments:read",
            },
        }]
    }
    fn event_fields(&self) -> &'static [(&'static str, &'static [&'static str])] {
        EVENT_FIELDS
    }

    fn openapi(&self) -> Option<utoipa::openapi::OpenApi> {
        openapi::openapi(&described())
    }
}

/// What each event carries to subscribers. Decision 24's lifecycle events carry
/// [`events::FIELDS`]; `deployment.rolled_back` is also a Zero site's rollback, with its own.
const EVENT_FIELDS: &[(&str, &[&str])] = &[
    (
        "deployment.created",
        &["id", "project_id", "env", "resource_id"],
    ),
    (
        "deployment.updated",
        &["id", "project_id", "env", "status", "resource_id"],
    ),
    ("deployment.promoted", &["id", "project_id", "env", "ref"]),
    (
        "deployment.rolled_back",
        &[
            "id",
            "resource_id",
            "project_id",
            "environment_id",
            "release_id",
            "status",
            "trigger",
            "phase",
            "commit_short",
            "at",
            "env",
            "ref",
        ],
    ),
    ("deployment.preview_removed", &["project_id", "env", "ref"]),
    ("deployment.failing", &["id", "resource_id", "previous"]),
    ("deployment.recovered", &["id", "resource_id", "previous"]),
    (events::QUEUED, events::FIELDS),
    (events::RELEASED, events::RELEASED_FIELDS),
    ("deployment.started", events::FIELDS),
    ("deployment.waiting_approval", events::FIELDS),
    ("deployment.approved", events::FIELDS),
    ("deployment.rejected", events::FIELDS),
    ("deployment.succeeded", events::FIELDS),
    ("deployment.failed", events::FIELDS),
    (events::ROLLBACK_FAILED, events::FIELDS),
    ("deployment.canceled", events::FIELDS),
    ("deployment.superseded", events::FIELDS),
    ("deployment.skipped", events::FIELDS),
];

/// Whether a deploy's build runs as the person who asked (spec 009): only when a person started
/// it now, never for a workflow run that acts for its saver (spec 082 / H61) or the platform.
const fn started_by_actor(principal: &Principal) -> bool {
    principal.started_by_person()
}

#[cfg(test)]
mod surface_tests {
    use super::{EVENT_FIELDS, described, events};

    /// A-H10-12: every lifecycle event is allow-listed with exactly decision 24's fields (a Zero
    /// rollback's own beside them), and no event carries a reason, a note or an input.
    #[test]
    fn every_event_is_allow_listed() {
        for event in events::EVENTS {
            let (_, fields) = EVENT_FIELDS
                .iter()
                .find(|(e, _)| e == event)
                .unwrap_or_else(|| panic!("{event} is not allow-listed"));
            for f in events::FIELDS {
                assert!(fields.contains(f), "{event} lacks {f}");
            }
            if *event != "deployment.rolled_back" {
                assert_eq!(*fields, events::FIELDS, "{event}");
            }
        }
        for (event, fields) in EVENT_FIELDS {
            for forbidden in ["reason", "note", "message", "comment", "input", "token"] {
                assert!(!fields.contains(&forbidden), "{event} carries {forbidden}");
            }
        }
    }

    /// Every action describes itself without a running plugin (the `OpenAPI` document), and runs
    /// only in one.
    #[test]
    fn actions_describe_themselves_without_a_plugin() {
        let names: Vec<&str> = described().iter().map(|a| a.name()).collect();
        assert!(names.contains(&"deployments.list") && names.contains(&"deployments.get"));
        assert!(super::started(None).is_err());
    }
}

#[cfg(test)]
mod started_by_tests {
    use ever_one_core::{AccountId, Principal, SessionId, WorkspaceId};

    #[test]
    fn a_workflow_runs_deploy_is_not_started_by_its_saver() {
        let account = AccountId::new();
        let run = Principal::Workflow {
            on_behalf_of: account,
            workspace: WorkspaceId::new(),
            workflow: "wfl_1".into(),
            run: "wfr_1".into(),
            step: Some("deploy".into()),
            team_sso: true,
            sign_in_method: None,
            permissions: vec!["deployments:deploy".into()],
        };
        assert!(!super::started_by_actor(&run));
        assert!(
            run.team_sso(),
            "a workflow saved from a team SSO session builds scoped"
        );
        // Control: the person asking in a session does start it.
        let person = Principal::Account {
            account,
            session: SessionId::new(),
        };
        assert!(super::started_by_actor(&person));
        assert!(!super::started_by_actor(&Principal::System));
    }
}
