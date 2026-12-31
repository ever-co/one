//! Rollouts on the platform: what [`crate::rollout::Rollout`] reaches the rest of the platform
//! through, and the operations that start and cancel one (spec 024 / H03 decisions 12, 13).
//!
//! A rollout is a deployment row like any other (`target = tgt_…`, `release_id`, plus the
//! `resource_id` that marks it), so the lifecycle rules of the rows hold for it too: a terminal
//! status is sticky and the platform never invents one. What moves is the resource's current
//! release, not an environment's pointer: a pointer says which render serves a site's alias, and
//! an environment holds many resources.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload_target::{TargetRow, WorkloadTarget};
use ever_one_deploy_api::{DeployStatus, DeployUpdate, GatedAction};
use ever_one_programs::{CANCEL, ProgramId, StartOptions, Status};
use ever_one_resources_api::model::{Condition, Phase};
use ever_one_resources_api::slots::{SpecRelease, StatusReport};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rollout::{
    DEFAULT_TIMEOUT, MAX_TIMEOUT, Progress, ReleaseView, ResourceView, Rollout, RolloutPorts,
    RolloutState,
};
use crate::store::{self, Deployment, pg};
use crate::{Actor, Deps, audit, new_id, publish};

/// The condition a rollout keeps on its resource.
const CONDITION: &str = "Rollout";

/// The ports of a running platform.
pub(crate) struct Platform(pub(crate) Deps);

#[allow(
    clippy::unnecessary_wraps,
    reason = "every report of a rollout sets its condition"
)]
fn condition(status: &str, reason: &str, message: String) -> Option<Condition> {
    Some(Condition {
        kind: CONDITION.to_owned(),
        status: status.to_owned(),
        reason: Some(reason.to_owned()),
        message: Some(message),
        since: None,
    })
}

/// The condition of a resource whose release went live: `Complete`, or `Delivered` (status
/// `unknown`) when the target handed it on and nothing observes it run (spec 028 decision 29).
fn live_condition(rollout: &RolloutState) -> Option<Condition> {
    match &rollout.delivered {
        Some(how) => condition(
            "unknown",
            "Delivered",
            format!(
                "{} is delivered ({how}); nothing observes it running",
                rollout.release
            ),
        ),
        None => condition("true", "Complete", format!("{} is live", rollout.release)),
    }
}

#[async_trait]
impl RolloutPorts for Platform {
    async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseView>, OneError> {
        Ok(self
            .0
            .catalog
            .release(workspace, id)
            .await?
            .map(crate::private::ordinary)
            .transpose()?
            .map(|r| ReleaseView {
                id: r.id,
                resource: r.resource_id,
                workload: r.workload,
            }))
    }

    async fn resource(&self, id: &str) -> Result<Option<ResourceView>, OneError> {
        let Some(r) = self.0.specs.get(id).await? else {
            return Ok(None);
        };
        crate::private::ordinary_current(&self.0, &r).await?;
        Ok(Some(ResourceView {
            id: r.id,
            workspace: r.workspace,
            project: r.project_id,
            environment: r.environment_id,
            target: r.placement.map(|p| p.target),
            generation: r.generation,
            deleted: r.deleted,
            instance: ever_one_deploy_api::PreviewRef::from_key(&r.ref_key).map(|p| p.label()),
        }))
    }

    async fn target(
        &self,
        id: &str,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>)>, OneError> {
        let Some(row) = self.0.directory.resolve(id).await? else {
            return Ok(None);
        };
        let adapter = self.0.adapters.require(row.kind)?;
        Ok(Some((row, adapter)))
    }

    async fn live(&self, resource: &str) -> Result<Option<(String, String)>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        store::live_rollout(&mut conn, resource).await
    }

    async fn record(&self, rollout: &RolloutState, progress: &Progress) -> Result<(), OneError> {
        let status = match progress {
            Progress::Deploying => DeployStatus::Building,
            // Handed on, and nothing observes it run (spec 028 decision 29): never `ready` on faith.
            Progress::Running { .. } if rollout.delivered.is_some() => DeployStatus::Unknown,
            Progress::Running { .. } => DeployStatus::Ready,
            Progress::Failed(_) => DeployStatus::Error,
            Progress::Canceled => DeployStatus::Canceled,
        };
        // The deployment row first, in a transaction of its own; the resource model is another
        // plugin's and is told after. Both writes are idempotent, so a step that is run again
        // after a crash between them repeats nothing.
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        // A pipeline's rollout leaves the row's status to the pipeline (spec 031 decision 3).
        let applied = if rollout.in_pipeline {
            if let Some(target) = &rollout.target {
                store::set_target(&mut tx, &rollout.deployment, target).await?;
            }
            None
        } else {
            store::apply(
                &mut tx,
                &rollout.deployment,
                &DeployUpdate {
                    status: Some(status),
                    ..DeployUpdate::default()
                },
            )
            .await?
        };
        if let Some((workspace, d, _)) = applied {
            if let Progress::Failed(why) = progress {
                store::set_message(&mut tx, &d.id, why).await?;
            }
            if let (Progress::Running { .. }, Some(how)) = (progress, &rollout.delivered) {
                store::set_delivered(&mut tx, &d.id, how).await?;
            }
            if let Some(target) = &rollout.target {
                store::set_target(&mut tx, &d.id, target).await?;
            }
            publish(
                &mut tx,
                workspace,
                "deployment.updated",
                json!({ "id": d.id, "project_id": d.project_id, "env": d.env, "status": d.status,
                        "resource_id": rollout.resource }),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)?;

        let ran_before = rollout.previous.is_some();
        let report = match progress {
            Progress::Deploying => StatusReport {
                resource_id: rollout.resource.clone(),
                phase: Phase::Deploying,
                observed_generation: None,
                release_id: None,
                condition: condition(
                    "unknown",
                    "Progressing",
                    format!("rolling out {}", rollout.release),
                ),
            },
            Progress::Running { generation } => {
                self.0.releases.set_current(&rollout.release).await?;
                StatusReport {
                    resource_id: rollout.resource.clone(),
                    phase: Phase::Running,
                    observed_generation: Some(*generation),
                    release_id: Some(rollout.release.clone()),
                    condition: live_condition(rollout),
                }
            }
            // What ran before still runs: only a resource that never ran is `failed`.
            Progress::Failed(why) => StatusReport {
                resource_id: rollout.resource.clone(),
                phase: if ran_before {
                    Phase::Running
                } else {
                    Phase::Failed
                },
                observed_generation: None,
                release_id: None,
                condition: condition("false", "Failed", why.clone()),
            },
            Progress::Canceled => StatusReport {
                resource_id: rollout.resource.clone(),
                phase: if ran_before {
                    Phase::Running
                } else {
                    Phase::Pending
                },
                observed_generation: None,
                release_id: None,
                condition: condition(
                    "false",
                    "Canceled",
                    format!("the rollout of {} was canceled", rollout.release),
                ),
            },
        };
        self.0.releases.report_status(report).await
    }
}

/// The program, over the platform's ports.
pub(crate) fn program(deps: &Deps) -> Rollout {
    Rollout::new(Arc::new(Platform(deps.clone())))
}

/// The teardown program (spec 033 / H12), over the same ports.
pub(crate) fn teardown(deps: &Deps) -> crate::teardown::Teardown {
    crate::teardown::Teardown::new(Arc::new(Platform(deps.clone())))
}

/// The release commands' program (spec 031 / H10 decision 13), over the same ports.
pub(crate) fn release_commands(deps: &Deps) -> crate::release_command::ReleaseCommandProgram {
    crate::release_command::ReleaseCommandProgram::new(Arc::new(Platform(deps.clone())))
}

/// The input of `deployments.rollouts.start`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    /// The resource (`res_…`).
    pub(crate) resource: String,
    /// An existing release to roll out (a rollback, a promotion); without it a release is cut
    /// from the resource's spec as it stands.
    #[serde(default)]
    pub(crate) release: Option<String>,
    /// How long to wait for readiness (10 to 3600 seconds; 600 by default).
    #[serde(default)]
    pub(crate) timeout_seconds: Option<u64>,
}

/// How long a rollout waits for readiness.
fn timeout_of(seconds: Option<u64>) -> Result<Duration, OneError> {
    match seconds {
        None => Ok(DEFAULT_TIMEOUT),
        Some(s) if (10..=MAX_TIMEOUT.as_secs()).contains(&s) => Ok(Duration::from_secs(s)),
        Some(_) => Err(OneError::invalid(format!(
            "timeout_seconds is between 10 and {}",
            MAX_TIMEOUT.as_secs()
        ))),
    }
}

/// The release a rollout takes out: the one named (it must be the resource's own), or a new one
/// cut from the resource's spec as it stands.
async fn release_for(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    deployment: &str,
    named: Option<&str>,
) -> Result<String, OneError> {
    if let Some(release) = named {
        return Ok(deps
            .catalog
            .release(actor.workspace, release)
            .await?
            .filter(|r| r.resource_id == resource)
            .map(crate::private::ordinary)
            .transpose()?
            .ok_or_else(|| OneError::not_found("release"))?
            .id);
    }
    Ok(deps
        .releases
        .create_from_spec(SpecRelease {
            resource_id: resource.to_owned(),
            deployment_id: Some(deployment.to_owned()),
            reason: Some("deploy".into()),
            created_by: actor.principal.account(),
            ..SpecRelease::default()
        })
        .await?
        .id)
}

/// Starts a rollout: the deployment row and the program in one transaction. A rollout of the
/// same resource that is still running is never interrupted; this one queues behind it.
pub(crate) async fn start(
    deps: &Deps,
    actor: &Actor,
    input: Start,
    source: &str,
) -> Result<Value, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let timeout = timeout_of(input.timeout_seconds)?;
    // Another workspace's resource answers as one that does not exist.
    let resource = deps
        .specs
        .get(&input.resource)
        .await?
        .filter(|r| r.workspace == actor.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found("resource"))?;
    crate::private::ordinary_current(deps, &resource).await?;
    let Some(placement) = resource.placement.clone() else {
        return Err(OneError::conflict(format!(
            "not-placed: `{}` has no placement; place it on a target first",
            resource.name
        )));
    };
    let target = deps
        .directory
        .resolve(&placement.target)
        .await?
        .ok_or_else(|| {
            OneError::conflict(format!(
                "target-gone: the target `{}` no longer exists; move the resource",
                placement.target
            ))
        })?;
    // No adapter for the kind in this build: say so now, not from inside the program.
    deps.adapters.require(target.kind)?;
    deps.gates
        .check(actor.workspace, GatedAction::Deploy)
        .await?;
    let id = new_id();
    let release = release_for(deps, actor, &resource.id, &id, input.release.as_deref()).await?;
    let created_by = actor.principal.account().map(|a| a.to_string());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::insert_rollout(
        &mut tx,
        &store::NewRollout {
            id: &id,
            workspace: actor.workspace,
            project_id: &resource.project_id,
            env: &resource.environment,
            target: &target.id,
            release_id: &release,
            resource_id: &resource.id,
            source,
            created_by: created_by.clone(),
        },
    )
    .await?;
    let started = programs
        .start::<Rollout>(
            &mut tx,
            Some(&resource.id),
            &RolloutState::new(actor.workspace, &resource.id, &release, &id, timeout),
            StartOptions {
                workspace: Some(actor.workspace),
                created_by,
                on_conflict: None,
            },
        )
        .await?;
    store::set_program(&mut tx, &id, started.id.as_str()).await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.created",
        &format!("deployment:{id}"),
        json!({ "resource": resource.id, "release": release, "target": target.id,
                "program": started.id, "queued": started.queued }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "deployment.created",
        json!({ "id": id, "project_id": resource.project_id, "env": resource.environment,
                "resource_id": resource.id }),
    )
    .await?;
    let d = store::get(&mut tx, actor.workspace, &id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "deployment": d, "program": started.id, "queued": started.queued }))
}

/// A rollout's row once its program is asked. A program can end without a step that says so
/// (canceled while it was still queued, or stopped by the engine after its own last step failed
/// for good); the row then takes the program's end. The platform still invents nothing: the
/// program's status is the fact.
pub(crate) async fn settled(
    deps: &Deps,
    workspace: WorkspaceId,
    d: Deployment,
) -> Result<Deployment, OneError> {
    if d.resource_id.is_none() || is_terminal(&d.status) {
        return Ok(d);
    }
    let (Some(programs), Some(program)) = (&deps.programs, d.program_id.as_deref()) else {
        return Ok(d);
    };
    let program = ProgramId::parse(program)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let Some(view) = programs.get(&mut tx, &program).await? else {
        return Ok(d);
    };
    let status = match view.status {
        Status::Canceled => DeployStatus::Canceled,
        Status::Failed => DeployStatus::Error,
        _ => return Ok(d),
    };
    end_row(deps, &mut tx, &d, status, view.last_error.as_deref()).await?;
    let d = store::get(&mut tx, workspace, &d.id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(d)
}

fn is_terminal(status: &str) -> bool {
    store::PIPELINE_TERMINAL.contains(&status)
}

/// Ends a rollout's row for a program that ended without recording it.
async fn end_row(
    deps: &Deps,
    conn: &mut ever_one_db::PgConnection,
    d: &Deployment,
    status: DeployStatus,
    why: Option<&str>,
) -> Result<(), OneError> {
    let update = DeployUpdate {
        status: Some(status),
        ..DeployUpdate::default()
    };
    let Some((workspace, after, _)) = store::apply(conn, &d.id, &update).await? else {
        return Ok(());
    };
    if status == DeployStatus::Error {
        store::set_message(conn, &d.id, why.unwrap_or("the rollout did not finish")).await?;
    }
    publish(
        conn,
        workspace,
        "deployment.updated",
        json!({ "id": after.id, "project_id": after.project_id, "env": after.env,
                "status": after.status, "resource_id": after.resource_id }),
    )
    .await?;
    crate::events::moved(conn, deps, workspace, Some(&d.status), &after, None).await
}

/// Cancels a rollout: its program ends at its next step boundary and puts back what ran before.
/// The row turns `canceled` when the program says so; a rollout that was still queued never ran
/// a step, so its row is ended here, with the program.
pub(crate) async fn cancel(
    deps: &Deps,
    actor: &Actor,
    d: Deployment,
) -> Result<Deployment, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    if is_terminal(&d.status) {
        return Err(OneError::conflict(format!(
            "the rollout is already {}",
            d.status
        )));
    }
    let program = d
        .program_id
        .as_deref()
        .ok_or_else(|| OneError::internal("a rollout's deployment row names no program"))?;
    let program = ProgramId::parse(program)?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    programs.signal(&mut tx, &program, CANCEL).await?;
    let ended = programs
        .get(&mut tx, &program)
        .await?
        .is_some_and(|v| v.status == Status::Canceled);
    if ended {
        end_row(deps, &mut tx, &d, DeployStatus::Canceled, None).await?;
    }
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "deployment.cancel_requested",
        &format!("deployment:{}", d.id),
        json!({ "resource": d.resource_id, "program": program }),
    )
    .await?;
    let d = store::get(&mut tx, actor.workspace, &d.id).await?;
    tx.commit().await.map_err(pg)?;
    Ok(d)
}
