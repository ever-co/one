//! Pipelines on the platform (spec 031 / H10): what [`crate::pipeline::Pipeline`] reaches the
//! rest of the platform through, and the [`DeployRequests`](ever_one_deploy_api::pipeline::DeployRequests)
//! provider that starts one.
//!
//! A pipeline is a deployment row (decision 3: `resource_id`, `trigger`, `trigger_detail`,
//! `phases`) and a durable program in the group `resource-deploy` with `Queue`: one pipeline of a
//! resource runs at a time and the next waits behind it.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_deploy_api::GatedAction;
use ever_one_deploy_api::pipeline::{
    Builder, DeployOrder, DeployRequester, DeploySource, DeployTrigger, PushQuery, PushVerdict,
    Requested, RestoreRequest, SnapshotRequest,
};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    HttpRequest, Observed, ProcessState, Subject, TargetCx, TargetError, TargetRow, WorkloadTarget,
};
use ever_one_programs::{
    CANCEL, ChildOptions, ProgramId, StartOptions, Started, StepCx, StepError,
};
use ever_one_resources_api::deploy::{
    CommandPhase, DeployPolicy, QueuePolicy, SmokeCheck, SnapshotPolicy, Via,
};
use ever_one_resources_api::model::EnvironmentKind;
use ever_one_resources_api::slots::{
    EnvironmentInfo, ReleaseSource, ResourceSnapshot, SpecRelease,
};
use ever_one_resources_api::window::MaintenanceWindow;
use serde_json::json;

use crate::pipeline::{
    Health, Pipeline, PipelinePorts, PipelineResource, PipelineState, SmokeResult, Stage,
};
use crate::rollout::RolloutPorts as _;
use crate::store::{self, pg};
use crate::{Deps, audit, events, new_id, publish};

/// The ports of a running platform.
pub(crate) struct Platform(pub(crate) Deps);

#[async_trait]
impl PipelinePorts for Platform {
    async fn resource(&self, id: &str) -> Result<Option<PipelineResource>, OneError> {
        Ok(self.0.specs.get(id).await?.map(|r| PipelineResource {
            builds_from_source: ever_one_deploy_api::pipeline::builds_from_source(&r.spec),
            id: r.id,
            workspace: r.workspace,
            deleted: r.deleted,
            placed: r.placement.is_some(),
        }))
    }

    async fn admit(&self, workspace: WorkspaceId, trigger: DeployTrigger) -> Result<(), OneError> {
        // Rollbacks and restarts pass the billing gate always (decision 18, the re-point rule).
        let action = if trigger.reuses_a_release() {
            GatedAction::Repoint
        } else {
            GatedAction::Deploy
        };
        self.0.gates.check(workspace, action).await
    }

    async fn windows(&self, resource: &str) -> Result<Vec<MaintenanceWindow>, OneError> {
        let Some(r) = self.0.specs.get(resource).await? else {
            return Ok(Vec::new());
        };
        Ok(self
            .0
            .catalog
            .environment(r.workspace, &r.environment_id)
            .await?
            .map(|e| e.deploy.windows)
            .unwrap_or_default())
    }

    async fn head(&self, resource: &str) -> Result<Option<String>, OneError> {
        let Some(r) = self.0.specs.get(resource).await? else {
            return Ok(None);
        };
        match self.0.sources.head(r.workspace, resource).await {
            Ok(c) => Ok(Some(c.commit)),
            Err(OneError::NotFound(_) | OneError::NotConfigured(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn builder(&self) -> Option<Arc<dyn Builder>> {
        self.0.builds.builder().ok()
    }

    async fn is_release_of(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        release: &str,
    ) -> Result<bool, OneError> {
        Ok(self
            .0
            .catalog
            .release(workspace, release)
            .await?
            .filter(|r| r.resource_id == resource)
            .map(crate::private::ordinary)
            .transpose()?
            .is_some())
    }

    async fn cut(&self, state: &PipelineState) -> Result<String, OneError> {
        if state.private_order.is_some() {
            return crate::private::order::cut(&self.0, state).await;
        }
        // Images built before (today's configuration over a release, a promotion) keep the commit
        // they were built from: what runs names its commit (spec 089 / H68 decision 6).
        let commit = match (&state.commit, &state.source) {
            (Some(commit), _) => Some(commit.clone()),
            (None, DeploySource::Release { id } | DeploySource::Promoted { from: id, .. }) => self
                .0
                .catalog
                .release(state.workspace, id)
                .await?
                .map(crate::private::ordinary)
                .transpose()?
                .and_then(|r| r.commit),
            (None, _) => None,
        };
        // `create_from_spec` answers the release a deployment already cut (one per deployment).
        let created = self
            .0
            .releases
            .create_from_spec(SpecRelease {
                expected_generation: match &state.source {
                    DeploySource::Upload { generation, .. } => Some(*generation),
                    _ => None,
                },
                resource_id: state.resource.clone(),
                source: ReleaseSource {
                    commit,
                    build_id: state.build.clone(),
                    deployment_id: Some(state.deployment.clone()),
                    images: state.images.clone(),
                    ..ReleaseSource::default()
                },
                deployment_id: Some(state.deployment.clone()),
                reason: Some(state.trigger.as_str().to_owned()),
                created_by: None,
            })
            .await?;
        Ok(created.id)
    }

    async fn record(&self, state: &PipelineState, at: &Stage) -> Result<bool, OneError> {
        let held = match at {
            Stage::Held { opens_at } => Some(Some(format!("window opens at {opens_at}"))),
            Stage::Admitted => Some(None),
            _ => None,
        };
        if let Some(reason) = held {
            let mut tx = self.0.pool.begin().await.map_err(pg)?;
            let moved = store::set_held(&mut tx, &state.deployment, reason.as_deref()).await?;
            tx.commit().await.map_err(pg)?;
            return Ok(moved);
        }
        let command_phase = match at {
            Stage::Command { phase, name } => format!(
                "{}:{name}",
                match phase {
                    CommandPhase::Pre => "pre",
                    CommandPhase::Post => "post",
                }
            ),
            _ => String::new(),
        };
        let (status, phase, build, release, program, reason) = match at {
            Stage::Snapshot => ("releasing", "snapshot", None, None, None, None),
            Stage::Restore => ("releasing", "restore", None, None, None, None),
            Stage::WaitingApproval => ("waiting_approval", "approve", None, None, None, None),
            Stage::Rejected(why) => ("rejected", "rejected", None, None, None, Some(why.as_str())),
            Stage::Command {
                phase: CommandPhase::Pre,
                ..
            } => ("releasing", command_phase.as_str(), None, None, None, None),
            Stage::Command {
                phase: CommandPhase::Post,
                ..
            } => ("deploying", command_phase.as_str(), None, None, None, None),
            Stage::Building { build } => {
                ("building", "build", Some(build.as_str()), None, None, None)
            }
            Stage::Releasing => ("releasing", "release", None, None, None, None),
            Stage::Deploying { release } => (
                "deploying",
                "rollout",
                None,
                Some(release.as_str()),
                None,
                None,
            ),
            Stage::Skipped => (
                "skipped",
                "build",
                None,
                None,
                None,
                Some("no watched change"),
            ),
            Stage::Failed(why) => ("error", "failed", None, None, None, Some(why.as_str())),
            Stage::Canceled => ("canceled", "canceled", None, None, None, None),
            Stage::RolledBack(why) => (
                "rolled_back",
                "rolled_back",
                None,
                None,
                None,
                Some(why.as_str()),
            ),
            Stage::Held { .. } | Stage::Admitted => unreachable!("recorded above"),
        };
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let moved = store::set_stage(
            &mut tx,
            &state.deployment,
            status,
            phase,
            build,
            release,
            program,
            reason,
        )
        .await?;
        let Some((workspace, d, was)) = moved else {
            // The row ended under the pipeline (superseded or canceled): it stops.
            return Ok(false);
        };
        publish(
            &mut tx,
            workspace,
            "deployment.updated",
            json!({ "id": d.id, "project_id": d.project_id, "env": d.env, "status": d.status,
                    "resource_id": state.resource }),
        )
        .await?;
        events::moved(&mut tx, &self.0, workspace, was.as_deref(), &d, Some(phase)).await?;
        if matches!(at, Stage::Failed(_) | Stage::RolledBack(_)) {
            state_change(&mut tx, workspace, state, false).await?;
        }
        tx.commit().await.map_err(pg)?;
        Ok(true)
    }

    async fn policy(&self, resource: &str) -> Result<DeployPolicy, OneError> {
        // A block the schema refused never reached the spec; read leniently, it is the defaults.
        Ok(self
            .0
            .specs
            .get(resource)
            .await?
            .map(|r| DeployPolicy::of(&r.spec).unwrap_or_default())
            .unwrap_or_default())
    }

    async fn deployed_before(&self, resource: &str, deployment: &str) -> Result<bool, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        store::deployed_before(&mut conn, resource, deployment).await
    }

    async fn snapshot(
        &self,
        state: &PipelineState,
        policy: SnapshotPolicy,
    ) -> Result<Vec<String>, OneError> {
        let taken = self
            .0
            .snapshots
            .provider()?
            .take(SnapshotRequest {
                workspace: state.workspace,
                resource: state.resource.clone(),
                deployment: state.deployment.clone(),
                volumes: policy.volumes,
                database: policy.database,
                key: format!("snapshot:{}", state.deployment),
            })
            .await?;
        let ids: Vec<String> = taken.iter().map(|t| t.id.clone()).collect();
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        store::set_snapshots(&mut tx, &state.deployment, &ids).await?;
        store::add_note(
            &mut tx,
            &state.deployment,
            &format!(
                "snapshots before the deployment: {}",
                taken
                    .iter()
                    .map(|t| format!("{} ({})", t.id, t.of))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        Ok(ids)
    }

    async fn note(&self, state: &PipelineState, note: &str) -> Result<(), OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        store::add_note(&mut tx, &state.deployment, note).await?;
        tx.commit().await.map_err(pg)
    }

    async fn live_release(&self, resource: &str) -> Result<Option<String>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        Ok(store::live_rollout(&mut conn, resource)
            .await?
            .map(|(release, _)| release))
    }

    async fn health(&self, state: &PipelineState) -> Result<Option<Health>, OneError> {
        let Some((row, adapter, subject)) = self.reach(state).await? else {
            return Ok(None);
        };
        match adapter.observe(&TargetCx::new(), &row, &subject).await {
            Ok(observed) => Ok(Some(health_of(&observed))),
            Err(TargetError::Unreachable(_) | TargetError::Transient(_)) => Ok(None),
            Err(e) => Err(OneError::from(e)),
        }
    }

    async fn smoke(
        &self,
        state: &PipelineState,
        check: &SmokeCheck,
    ) -> Result<SmokeResult, OneError> {
        let Some(release) = state.release.as_deref() else {
            return Ok(SmokeResult::Failed("the deployment has no release".into()));
        };
        let platform = crate::rollouts::Platform(self.0.clone());
        let Some(view) = platform.release(state.workspace, release).await? else {
            return Ok(SmokeResult::Failed(format!(
                "the release `{release}` is gone"
            )));
        };
        let limit = std::time::Duration::from_secs(u64::from(check.timeout_seconds.clamp(1, 60)));
        match check.via {
            Via::Internal => {
                let Some((process, port)) = smoke_target(&view.workload, check) else {
                    return Ok(SmokeResult::Failed(format!(
                        "no process port answers the smoke check `{}`",
                        check.path
                    )));
                };
                let Some((row, adapter, subject)) = self.reach(state).await? else {
                    return Ok(SmokeResult::Failed("the target cannot be reached".into()));
                };
                let request = HttpRequest {
                    method: "GET".into(),
                    path: check.path.clone(),
                    headers: Vec::new(),
                    body: Vec::new(),
                };
                let called = tokio::time::timeout(
                    limit,
                    adapter.http_call(&TargetCx::new(), &row, &subject, &process, &port, request),
                )
                .await;
                match called {
                    Err(_) => Ok(SmokeResult::Failed(format!(
                        "no answer within {} s",
                        limit.as_secs()
                    ))),
                    Ok(Err(TargetError::Unsupported(_))) => Ok(SmokeResult::Skipped(format!(
                        "the internal smoke check `{}` did not run: the target cannot call a \
                         process yet",
                        check.path
                    ))),
                    Ok(Err(e)) => Ok(SmokeResult::Failed(OneError::from(e).to_string())),
                    Ok(Ok(answer)) => Ok(judge(check, answer.status, &answer.body)),
                }
            }
            Via::Public => {
                let Some(host) = view
                    .workload
                    .routes
                    .iter()
                    .find(|r| check.route.as_ref().is_none_or(|n| *n == r.name))
                    .and_then(|r| r.hosts.first().cloned())
                else {
                    return Ok(SmokeResult::Skipped(format!(
                        "the public smoke check `{}` did not run: the resource has no public host",
                        check.path
                    )));
                };
                let url = match ever_one_outbound::public::check_url(
                    &format!("https://{host}{}", check.path),
                    false,
                    false,
                ) {
                    Ok(url) => url,
                    Err(e) => return Ok(SmokeResult::Failed(e.to_string())),
                };
                let client = ever_one_outbound::public::client(false, limit)
                    .map_err(|e| OneError::internal(e.to_string()))?;
                match client.get(url).send().await {
                    Ok(response) => {
                        let status = response.status().as_u16();
                        match ever_one_outbound::public::read_capped(response, 64 * 1024).await {
                            Ok(body) => Ok(judge(check, status, &body)),
                            Err(e) => Ok(SmokeResult::Failed(e.to_string())),
                        }
                    }
                    Err(e) => Ok(SmokeResult::Failed(
                        ever_one_outbound::public::reason(&e).to_string(),
                    )),
                }
            }
        }
    }

    async fn rollback_row(&self, state: &PipelineState, release: &str) -> Result<String, OneError> {
        let environment = events::environment_of(&self.0, Some(&state.resource)).await;
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let id = store::insert_rollback(&mut tx, &state.deployment, release, &new_id()).await?;
        publish(
            &mut tx,
            state.workspace,
            "deployment.created",
            json!({ "id": id, "resource_id": state.resource, "trigger": "auto-rollback",
                    "parent_id": state.deployment }),
        )
        .await?;
        let row = store::get(&mut tx, state.workspace, &id).await?;
        publish(
            &mut tx,
            state.workspace,
            events::QUEUED,
            events::data(&row, environment.as_deref(), None),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        Ok(id)
    }

    async fn prepull(&self, state: &PipelineState) -> Result<(), OneError> {
        let Some(release) = state.release.as_deref() else {
            return Ok(());
        };
        let platform = crate::rollouts::Platform(self.0.clone());
        let Some(view) = platform.release(state.workspace, release).await? else {
            return Ok(());
        };
        let resource = platform
            .resource(&state.resource)
            .await?
            .filter(|r| !r.deleted && r.workspace == state.workspace);
        let Some(resource) = resource else {
            return Ok(());
        };
        let Some(target) = resource.target.as_deref() else {
            return Ok(());
        };
        let Some((row, adapter)) = platform.target(target).await? else {
            return Ok(());
        };
        let subject = resource.subject();
        adapter
            .prepull(&TargetCx::new(), &row, &subject, &view.workload)
            .await
            .map_err(OneError::from)
    }

    async fn release_images(
        &self,
        workspace: WorkspaceId,
        release: &str,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, OneError> {
        let platform = crate::rollouts::Platform(self.0.clone());
        Ok(platform
            .release(workspace, release)
            .await?
            .map(|view| images_of(&view.workload)))
    }

    async fn restore(&self, state: &PipelineState) -> Result<Vec<String>, OneError> {
        let from = {
            let mut conn = self.0.pool.acquire().await.map_err(pg)?;
            store::serving_deployment(&mut conn, &state.resource, &state.deployment).await?
        };
        let Some((from, snapshots)) = from.filter(|(_, s)| !s.is_empty()) else {
            return Err(OneError::invalid(
                "no-snapshot: the deployment this rolls back from took no pre-deploy snapshot",
            ));
        };
        let safety = self
            .0
            .snapshots
            .provider()?
            .restore(RestoreRequest {
                workspace: state.workspace,
                resource: state.resource.clone(),
                deployment: state.deployment.clone(),
                snapshots: snapshots.clone(),
                key: format!("restore:{}", state.deployment),
            })
            .await?;
        let ids: Vec<String> = safety.iter().map(|t| t.id.clone()).collect();
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        store::add_note(
            &mut tx,
            &state.deployment,
            &format!(
                "restored the snapshots {} of {from}, after the safety snapshots {}",
                snapshots.join(", "),
                ids.join(", ")
            ),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        Ok(ids)
    }

    async fn artefacts(
        &self,
        state: &PipelineState,
    ) -> Result<ever_one_deploy_api::pipeline::ArtefactVerdict, OneError> {
        let Some(release) = state.release.clone() else {
            return Ok(ever_one_deploy_api::pipeline::ArtefactVerdict::Pass);
        };
        let images = if let Some(order) = &state.private_order {
            let item = self
                .0
                .catalog
                .release(state.workspace, &release)
                .await?
                .filter(|r| {
                    r.resource_id == state.resource
                        && r.private_app.is_some()
                        && r.deployment_id.as_ref() == Some(&state.deployment)
                        && &r.config_hash == order
                })
                .ok_or_else(|| OneError::conflict("private App release changed"))?;
            images_of(&item.workload)
        } else {
            self.release_images(state.workspace, &release)
                .await?
                .unwrap_or_default()
        };
        self.0
            .artefacts
            .check(&ever_one_deploy_api::pipeline::ArtefactQuery {
                workspace: state.workspace,
                resource: state.resource.clone(),
                deployment: state.deployment.clone(),
                release,
                images,
            })
            .await
    }

    async fn requirement(
        &self,
        state: &PipelineState,
    ) -> Result<ever_one_deploy_api::pipeline::ApprovalRequirement, OneError> {
        let Some(r) = self.0.specs.get(&state.resource).await? else {
            return Ok(ever_one_deploy_api::pipeline::ApprovalRequirement::none());
        };
        let environment_name = self
            .0
            .catalog
            .environment(state.workspace, &r.environment_id)
            .await?
            .map_or_else(|| r.environment.clone(), |e| e.name);
        self.0
            .approvals
            .requirement(&ever_one_deploy_api::pipeline::ApprovalQuery {
                workspace: state.workspace,
                project: r.project_id.clone(),
                environment: r.environment_id.clone(),
                environment_name,
                resource: r.id.clone(),
                trigger: state.trigger,
                actor: None,
            })
            .await
    }

    async fn decisions(&self, state: &PipelineState) -> Result<(u32, bool), OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        store::decisions(&mut conn, &state.deployment).await
    }

    async fn awaiting(
        &self,
        state: &PipelineState,
        requirement: &ever_one_deploy_api::pipeline::ApprovalRequirement,
    ) -> Result<(), OneError> {
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        store::set_approval(
            &mut tx,
            &state.deployment,
            &json!({ "approvals": requirement.approvals, "eligible": requirement.eligible,
                     "recent_auth_minutes": requirement.recent_auth_minutes }),
        )
        .await?;
        tx.commit().await.map_err(pg)
    }

    async fn rollback_failed(&self, state: &PipelineState, why: &str) -> Result<(), OneError> {
        let environment = events::environment_of(&self.0, Some(&state.resource)).await;
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let d = store::get(&mut tx, state.workspace, &state.deployment).await?;
        let mut data = events::data(&d, environment.as_deref(), None);
        // For the platform's own consumers; a subscriber sees the allow-listed fields only.
        data["reason"] = json!(why.chars().take(500).collect::<String>());
        publish(&mut tx, state.workspace, events::ROLLBACK_FAILED, data).await?;
        tx.commit().await.map_err(pg)
    }

    async fn finish(&self, state: &PipelineState, release: &str) -> Result<(), OneError> {
        if state.private_order.is_some() {
            crate::private::bundle::check_live(&self.0, state, release).await?;
        }
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        // A delivered release is live but unobserved: `unknown`, never `ready` on faith.
        let status = if state.delivered.is_some() {
            "unknown"
        } else {
            "ready"
        };
        let moved = store::set_stage(
            &mut tx,
            &state.deployment,
            status,
            "finish",
            None,
            Some(release),
            None,
            None,
        )
        .await?;
        if let Some(how) = &state.delivered {
            store::set_delivered(&mut tx, &state.deployment, how).await?;
        }
        let rolled_back = state.trigger == DeployTrigger::Rollback
            || state.trigger == DeployTrigger::AutoRollback;
        store::set_release_pointer(
            &mut tx,
            state.workspace,
            &state.resource,
            release,
            &state.deployment,
            rolled_back,
        )
        .await?;
        // What runs now, with the pointer and in its order (spec 089 / H68 decision 6: the App
        // document in force follows it): the commit the release was built from, when it was.
        let commit = match &state.commit {
            Some(commit) => Some(commit.clone()),
            None => self
                .0
                .catalog
                .release(state.workspace, release)
                .await?
                .and_then(|r| r.commit),
        };
        publish(
            &mut tx,
            state.workspace,
            events::RELEASED,
            events::released(
                &state.deployment,
                &state.resource,
                release,
                commit.as_deref(),
                rolled_back,
            ),
        )
        .await?;
        if let Some((workspace, d, was)) = moved {
            publish(
                &mut tx,
                workspace,
                "deployment.updated",
                json!({ "id": d.id, "project_id": d.project_id, "env": d.env, "status": d.status,
                        "resource_id": state.resource }),
            )
            .await?;
            events::moved(
                &mut tx,
                &self.0,
                workspace,
                was.as_deref(),
                &d,
                Some("finish"),
            )
            .await?;
            // Once, when the row became ready now (a repeated step finds it ended). A delivered
            // release recovers nothing anyone saw.
            if state.delivered.is_none() {
                state_change(&mut tx, workspace, state, true).await?;
            }
        }
        tx.commit().await.map_err(pg)?;
        // The resource model's own pointer (spec 022 decision 17); the rollout's switch moved it
        // already, so this repeats nothing.
        if state.private_order.is_some() {
            return Ok(());
        }
        self.0.releases.set_current(release).await
    }
}

impl Platform {
    /// The resource's target, its adapter and the subject the resource runs as there.
    async fn reach(
        &self,
        state: &PipelineState,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>, Subject)>, OneError> {
        let platform = crate::rollouts::Platform(self.0.clone());
        let Some(resource) = platform.resource(&state.resource).await? else {
            return Ok(None);
        };
        let Some(target) = resource.target.clone() else {
            return Ok(None);
        };
        Ok(platform
            .target(&target)
            .await?
            .map(|(row, adapter)| (row, adapter, resource.subject())))
    }
}

/// A release's image digests by process; a one-process workload's under `""` (the resource's
/// one image, as a build or a request names it).
pub(crate) fn images_of(workload: &Workload) -> std::collections::BTreeMap<String, String> {
    if let [one] = workload.processes.as_slice() {
        return std::iter::once((String::new(), one.image.reference())).collect();
    }
    workload
        .processes
        .iter()
        .map(|p| (p.name.clone(), p.image.reference()))
        .collect()
}

/// What the verification window reads from an observation: a crash loop, restarts, readiness.
fn health_of(observed: &Observed) -> Health {
    Health {
        crash_loop: observed.processes.iter().any(|p| {
            p.state == ProcessState::Degraded
                || p.conditions
                    .iter()
                    .any(|c| c.kind == "crash-loop" && c.status)
        }),
        restarts: observed.processes.iter().map(|p| p.restarts).sum(),
        ready: observed
            .processes
            .iter()
            .all(|p| p.ready_replicas >= p.desired_replicas),
    }
}

/// The process and port name an internal smoke check calls: the route it names, the process
/// that listens on its port, or the workload's first route, else its first process's first port.
fn smoke_target(workload: &Workload, check: &SmokeCheck) -> Option<(String, String)> {
    if let Some(name) = &check.route {
        return workload
            .routes
            .iter()
            .find(|r| &r.name == name)
            .map(|r| (r.process.clone(), r.port.clone()));
    }
    if let Some(number) = check.port {
        return workload.processes.iter().find_map(|p| {
            p.ports
                .iter()
                .find(|port| port.port == number)
                .map(|port| (p.name.clone(), port.name.clone()))
        });
    }
    workload
        .routes
        .first()
        .map(|r| (r.process.clone(), r.port.clone()))
        .or_else(|| {
            workload.processes.iter().find_map(|p| {
                p.ports
                    .first()
                    .map(|port| (p.name.clone(), port.name.clone()))
            })
        })
}

/// Whether an answer passes a smoke check.
fn judge(check: &SmokeCheck, status: u16, body: &[u8]) -> SmokeResult {
    if status != check.expect_status {
        return SmokeResult::Failed(format!(
            "`{}` answered {status}, not {}",
            check.path, check.expect_status
        ));
    }
    if let Some(wanted) = &check.expect_body
        && !String::from_utf8_lossy(body).contains(wanted.as_str())
    {
        return SmokeResult::Failed(format!(
            "`{}` answered without `{wanted}` in its body",
            check.path
        ));
    }
    SmokeResult::Passed
}

/// An alert follows a change of state, not every failed deployment.
/// When a pipeline ends, compare with how the resource's last finished pipeline ended:
/// `deployment.failing` when this one failed and that one did not, `deployment.recovered` when
/// this one is ready after a failure. In the ending's transaction.
async fn state_change(
    tx: &mut sqlx::PgConnection,
    workspace: ever_one_core::WorkspaceId,
    state: &PipelineState,
    ready: bool,
) -> Result<(), OneError> {
    if state.trigger == DeployTrigger::AutoRollback {
        return Ok(());
    }
    let before = store::previous_outcome(tx, &state.resource, &state.deployment).await?;
    let failed_before = before
        .as_deref()
        .is_some_and(|s| s == "error" || s == "rolled_back");
    let event = match (ready, failed_before) {
        (false, false) => "deployment.failing",
        (true, true) => "deployment.recovered",
        _ => return Ok(()),
    };
    publish(
        tx,
        workspace,
        event,
        json!({ "id": state.deployment, "resource_id": state.resource,
                "previous": before }),
    )
    .await
}

/// The program, over the platform's ports.
pub(crate) fn program(deps: &Deps) -> Pipeline {
    Pipeline::new(Arc::new(Platform(deps.clone())))
}

/// What fills the `DeployRequests` slot.
pub(crate) struct Requester(pub(crate) Deps);

#[async_trait]
impl DeployRequester for Requester {
    async fn request(&self, order: DeployOrder) -> Result<Requested, OneError> {
        start(&self.0, order, "api").await
    }

    async fn teardown(
        &self,
        order: ever_one_deploy_api::pipeline::TeardownOrder,
    ) -> Result<String, OneError> {
        let Some(programs) = &self.0.programs else {
            return Err(OneError::NotConfigured(
                "this build runs no programs".into(),
            ));
        };
        let mut tx = self.0.pool.begin().await.map_err(pg)?;
        let started = programs
            .start::<crate::teardown::Teardown>(
                &mut tx,
                Some(&order.resource),
                &crate::teardown::TeardownState::new(order.workspace, &order.resource),
                StartOptions {
                    workspace: Some(order.workspace),
                    created_by: None,
                    on_conflict: None,
                },
            )
            .await?;
        tx.commit().await.map_err(pg)?;
        Ok(started.id.to_string())
    }
}

/// The answer to a request whose key made a deployment before.
fn replayed(deployment: String, program: Option<String>) -> Requested {
    Requested {
        deployment,
        program: program.unwrap_or_default(),
        queued: false,
        replayed: true,
    }
}

/// The audit entry and the event of a new pipeline, in its transaction. The pipeline acts for the
/// platform; who asked is in the entry's data (a request through the slot carries an account, not
/// a session).
async fn announce(
    tx: &mut sqlx::PgConnection,
    order: &DeployOrder,
    resource: &ResourceSnapshot,
    id: &str,
    started: &Started,
) -> Result<(), OneError> {
    audit(
        tx,
        &Principal::System,
        order.workspace,
        "deployment.created",
        &format!("deployment:{id}"),
        json!({ "resource": resource.id, "trigger": order.trigger.as_str(), "actor": order.actor,
                "source": order.source, "program": started.id, "queued": started.queued }),
    )
    .await?;
    publish(
        tx,
        order.workspace,
        "deployment.created",
        json!({ "id": id, "project_id": resource.project_id, "env": resource.environment,
                "resource_id": resource.id }),
    )
    .await?;
    let row = store::get(tx, order.workspace, id).await?;
    publish(
        tx,
        order.workspace,
        events::QUEUED,
        events::data(&row, Some(&resource.environment_id), None),
    )
    .await
}

/// How many of a resource's pipelines may wait to start under `queue: all` (decision 9).
pub(crate) const MAX_QUEUED: i64 = 20;

/// The queue policy of a resource in its environment (decision 9): a preview always supersedes;
/// otherwise the block's, or the environment's, or `supersede`.
pub(crate) fn queue_policy(
    policy: &DeployPolicy,
    environment: Option<&EnvironmentInfo>,
) -> QueuePolicy {
    match environment {
        Some(e) if e.kind == EnvironmentKind::Preview => QueuePolicy::Supersede,
        Some(e) => policy.queue_or(e.deploy.queue()),
        None => policy.queue_or(QueuePolicy::Supersede),
    }
}

/// Ends the older pipelines `by` supersedes, in its transaction: their rows end `superseded`;
/// a queued program ends without running, a running one is canceled at its next step boundary
/// (its build with it), except a build `cancel_building` spares, whose pipeline ends when the
/// build does. A rollout is never among them: a pipeline claims its rollout on its row first.
async fn supersede(
    tx: &mut sqlx::PgConnection,
    deps: &Deps,
    resource: &ResourceSnapshot,
    by: &str,
    cancel_building: bool,
) -> Result<(), OneError> {
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    for old in store::supersede(tx, &resource.id, by).await? {
        publish(
            tx,
            resource.workspace,
            "deployment.updated",
            json!({ "id": old.id, "project_id": resource.project_id, "env": resource.environment,
                    "status": "superseded", "resource_id": resource.id }),
        )
        .await?;
        let row = store::get(tx, resource.workspace, &old.id).await?;
        publish(
            tx,
            resource.workspace,
            "deployment.superseded",
            events::data(&row, Some(&resource.environment_id), None),
        )
        .await?;
        if old.was == "building" && !cancel_building {
            continue;
        }
        let Some(program) = old
            .program
            .as_deref()
            .and_then(|p| ProgramId::parse(p).ok())
        else {
            continue;
        };
        match programs.signal(tx, &program, CANCEL).await {
            // It ended meanwhile: nothing to stop.
            Ok(()) | Err(OneError::NotFound(_) | OneError::Invalid(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// What a pipeline's start reads before its transaction.
struct Prepared {
    resource: ResourceSnapshot,
    target: String,
    policy: DeployPolicy,
    queue: QueuePolicy,
    protected: bool,
    /// A deploy a person asked for outside every deploy window, with `outside_window` (audited).
    outside_window: bool,
}

/// The checks a start makes before its transaction: the resource is the workspace's and placed;
/// a deploy a person asks for outside every window of its environment says `outside_window`
/// (decision 11).
/// Spec 089 / H68: a deploy that names a commit asks its App document first, as a push does (a
/// push asked in `deployments.on_source`, where a hold changes nothing). A document with errors
/// refuses it as invalid with the first error's code and place; one of a newer version waits for
/// a person (`app-document.accept`), a conflict.
async fn admitted(deps: &Deps, order: &DeployOrder, resource: &str) -> Result<(), OneError> {
    let DeploySource::Commit { sha } = &order.source else {
        return Ok(());
    };
    if matches!(order.trigger, DeployTrigger::Push | DeployTrigger::Tag) {
        return Ok(());
    }
    let query = PushQuery {
        workspace: order.workspace,
        resource: resource.to_owned(),
        git_ref: String::new(),
        commit: sha.clone(),
    };
    match deps.pushes.admit(&query).await? {
        PushVerdict::Release => Ok(()),
        PushVerdict::Hold(why) => Err(OneError::invalid(why)),
        PushVerdict::Waits(why) => Err(OneError::conflict(why)),
    }
}

fn pin_upload(
    source: &mut DeploySource,
    spec: &serde_json::Value,
    generation: i64,
) -> Result<(), OneError> {
    let current = &spec["source"];
    let upload = (current["kind"] == "upload")
        .then(|| current["upload_id"].as_str())
        .flatten();
    match (source, upload) {
        (source @ DeploySource::Head, Some(id)) => {
            *source = DeploySource::Upload {
                id: id.to_owned(),
                generation,
            };
        }
        (
            DeploySource::Upload {
                id,
                generation: expected,
            },
            Some(attached),
        ) if attached == id && generation == *expected && generation > 0 => {}
        (DeploySource::Upload { .. }, _) => {
            return Err(OneError::conflict(
                "the upload or resource generation changed",
            ));
        }
        (DeploySource::Commit { .. }, Some(_)) => {
            return Err(OneError::invalid("a Git commit cannot select an upload"));
        }
        _ => {}
    }
    Ok(())
}

async fn prepare(deps: &Deps, order: &mut DeployOrder) -> Result<Prepared, OneError> {
    // Another workspace's resource answers as one that does not exist.
    let resource = deps
        .specs
        .get(&order.resource)
        .await?
        .filter(|r| r.workspace == order.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found("resource"))?;
    crate::private::ordinary_current(deps, &resource).await?;
    match &order.source {
        DeploySource::Release { id } | DeploySource::Promoted { from: id, .. } => {
            if let Some(release) = deps.catalog.release(order.workspace, id).await? {
                if matches!(order.source, DeploySource::Release { .. })
                    && release.resource_id != resource.id
                {
                    return Err(OneError::not_found("release"));
                }
                crate::private::ordinary(release)?;
            }
        }
        _ => {}
    }
    let Some(placement) = resource.placement.clone() else {
        return Err(OneError::conflict(format!(
            "not-placed: `{}` has no placement; place it on a target first",
            resource.name
        )));
    };
    // Spec 033 / H12 decision 11: a deploy hook is a secret URL of the project, and never
    // deploys an untrusted preview.
    if resource.untrusted && order.trigger == DeployTrigger::Hook {
        return Err(OneError::conflict(format!(
            "untrusted-preview: `{}` is an untrusted preview, which no deploy hook deploys",
            resource.name
        )));
    }
    pin_upload(&mut order.source, &resource.spec, resource.generation)?;
    admitted(deps, order, &resource.id).await?;
    let policy = DeployPolicy::of(&resource.spec).unwrap_or_default();
    let environment = deps
        .catalog
        .environment(order.workspace, &resource.environment_id)
        .await?;
    let queue = queue_policy(&policy, environment.as_ref());
    let protected = environment.as_ref().is_some_and(|e| e.protected);
    let settings = environment.map(|e| e.deploy).unwrap_or_default();
    let now = time::OffsetDateTime::now_utc();
    let outside = order.trigger.needs_outside_window() && !settings.open_at(now);
    if outside && !order.options.outside_window {
        let opens = settings
            .windows
            .iter()
            .map(|w| w.next_open(now).start)
            .min()
            .and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
            .unwrap_or_default();
        return Err(OneError::conflict(format!(
            "outside-window: `{}`'s environment deploys from {opens}; deploy with `outside_window` to go ahead now",
            resource.name
        )));
    }
    Ok(Prepared {
        target: placement.target,
        resource,
        policy,
        queue,
        protected,
        outside_window: outside,
    })
}

/// In the start's transaction, under the resource's queue lock: the new row's id, or (`Err`)
/// the deployment a request key made before. Refused when `queue: all` is full.
async fn insert(
    tx: &mut sqlx::PgConnection,
    p: &Prepared,
    order: &DeployOrder,
    source: &str,
) -> Result<Result<String, Requested>, OneError> {
    store::lock_resource_queue(tx, &p.resource.id).await?;
    if let Some(key) = &order.key
        && let Some((id, program, _)) = store::by_request_key(tx, &p.resource.id, key).await?
    {
        return Ok(Err(replayed(id, program)));
    }
    if p.queue == QueuePolicy::All
        && store::queued_pipelines(tx, &p.resource.id).await? >= MAX_QUEUED
    {
        return Err(OneError::too_many(format!(
            "queue-full: {MAX_QUEUED} deployments of `{}` wait already",
            p.resource.name
        )));
    }
    let id = new_id();
    let (release, commit) = match &order.source {
        // A rollback with `keep_config` deploys a new release, which its row names once cut.
        DeploySource::Release { id } if !order.options.rollback.keep_config => {
            (Some(id.as_str()), None)
        }
        DeploySource::Commit { sha } => (None, Some(sha.as_str())),
        _ => (None, None),
    };
    let inserted = store::insert_pipeline(
        tx,
        &store::NewPipeline {
            id: &id,
            workspace: order.workspace,
            project_id: &p.resource.project_id,
            env: &p.resource.environment,
            target: &p.target,
            resource_id: &p.resource.id,
            trigger: order.trigger.as_str(),
            trigger_detail: &order.trigger_detail,
            release_id: release,
            commit,
            request_key: order.key.as_deref(),
            source,
            created_by: order.actor.map(|a| a.to_string()),
        },
    )
    .await?;
    if !inserted {
        // The queue lock makes this unreachable for one resource; a retry answers the row.
        return Err(OneError::conflict(
            "a deployment with this request key was just made; ask again",
        ));
    }
    Ok(Ok(id))
}

/// In the start's transaction, once the program is in: the row names it, the older pipelines
/// the queue policy ends end, and the start is audited and announced.
async fn started(
    tx: &mut sqlx::PgConnection,
    deps: &Deps,
    p: &Prepared,
    order: &DeployOrder,
    id: &str,
    program: &Started,
) -> Result<(), OneError> {
    store::set_program(tx, id, program.id.as_str()).await?;
    // A rollback or a restart ends the older ones under either policy: it is never held behind
    // them, and none of them may run after it and undo it.
    if p.queue == QueuePolicy::Supersede || order.trigger.reuses_a_release() {
        supersede(
            tx,
            deps,
            &p.resource,
            id,
            p.policy.cancel_building_in(p.protected),
        )
        .await?;
    }
    if p.outside_window {
        audit(
            tx,
            &Principal::System,
            order.workspace,
            "deployment.outside_window",
            &format!("deployment:{id}"),
            json!({ "resource": p.resource.id, "trigger": order.trigger.as_str(),
                    "actor": order.actor }),
        )
        .await?;
    }
    announce(tx, order, &p.resource, id, program).await
}

fn state_of(order: &DeployOrder, resource: &str, id: &str) -> PipelineState {
    PipelineState::new(
        order.workspace,
        resource,
        id,
        order.trigger,
        order.source.clone(),
        order.options.clone(),
    )
}

/// Starts a pipeline: its deployment row and its program in one transaction. A pipeline of the
/// same resource that is still running is never interrupted; this one queues behind it, and the
/// queue policy ends the older ones that have not reached approval (decision 9).
pub(crate) async fn start(
    deps: &Deps,
    order: DeployOrder,
    source: &str,
) -> Result<Requested, OneError> {
    start_order(deps, order, source, None).await
}

pub(crate) async fn start_order(
    deps: &Deps,
    mut order: DeployOrder,
    source: &str,
    private: Option<&crate::private::order::Order>,
) -> Result<Requested, OneError> {
    let Some(programs) = &deps.programs else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let p = prepare(deps, &mut order).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id = match insert(&mut tx, &p, &order, source).await? {
        Ok(id) => id,
        Err(replayed) => return Ok(replayed),
    };
    let mut state = state_of(&order, &p.resource.id, &id);
    if let Some(plan) = private {
        plan.record(&mut tx, &id).await?;
        state.private_order = Some(plan.hash());
    }
    let program = programs
        .start::<Pipeline>(
            &mut tx,
            Some(&p.resource.id),
            &state,
            StartOptions {
                workspace: Some(order.workspace),
                created_by: order.actor.map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    started(&mut tx, deps, &p, &order, &id, &program).await?;
    tx.commit().await.map_err(pg)?;
    Ok(Requested {
        deployment: id,
        program: program.id.to_string(),
        queued: program.queued,
        replayed: false,
    })
}

/// Starts a pipeline as a child of the program whose step `cx` runs (a group deploy, decision
/// 6), in the step's transaction: it commits with the step, or not at all. What `prepare`
/// refuses (`not-placed`, `outside-window`) will not pass on a retry, though a conflict is
/// otherwise retryable: it ends that resource's part of the group, not the group.
pub(crate) async fn start_in_step(
    deps: &Deps,
    cx: &mut StepCx<'_>,
    mut order: DeployOrder,
) -> Result<Requested, StepError> {
    let p = prepare(deps, &mut order).await.map_err(|e| match e {
        OneError::Conflict(why) => StepError::Permanent(why),
        e => StepError::from(e),
    })?;
    let id = match insert(cx.tx().await?, &p, &order, "group").await? {
        Ok(id) => id,
        Err(replayed) => return Ok(replayed),
    };
    let child = cx
        .start_child::<Pipeline>(
            Some(&p.resource.id),
            &state_of(&order, &p.resource.id, &id),
            ChildOptions {
                handle_failure: true,
            },
        )
        .await?;
    let program = Started {
        id: child,
        queued: false,
        superseded: None,
    };
    started(cx.tx().await?, deps, &p, &order, &id, &program).await?;
    Ok(Requested {
        deployment: id,
        program: program.id.to_string(),
        queued: false,
        replayed: false,
    })
}

/// The body of `POST /v1/deployments/resources/{id}` (decision 26): at most one of `commit`,
/// `image` and `release`; none deploys the resource's head.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeployBody {
    #[serde(default)]
    upload_id: Option<String>,
    #[serde(default)]
    expected_generation: Option<i64>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    force_rebuild: bool,
    #[serde(default)]
    no_cache: bool,
    #[serde(default)]
    outside_window: bool,
    #[serde(default)]
    note: Option<String>,
}

/// The trigger of a deploy someone asked for: `manual` for a person in a session (the console,
/// the CLI), `api` for a key, the assistant and a workflow run (which acts for its saver).
pub(crate) const fn asked_by(principal: &Principal) -> DeployTrigger {
    match principal {
        Principal::Account { .. } | Principal::WorkspaceSession { .. } => DeployTrigger::Manual,
        _ => DeployTrigger::Api,
    }
}

/// The order a person's (or a key's) deploy of `resource` makes.
pub(crate) fn order_of(
    actor: &crate::Actor,
    resource: &str,
    body: DeployBody,
) -> Result<DeployOrder, OneError> {
    let source = match (body.commit, body.image, body.release) {
        (None, None, None) => DeploySource::Head,
        (Some(sha), None, None) => DeploySource::Commit { sha },
        (None, Some(reference), None) => DeploySource::Image { reference },
        (None, None, Some(id)) => DeploySource::Release { id },
        _ => {
            return Err(OneError::invalid(
                "name at most one of `commit`, `image` and `release`",
            ));
        }
    };
    let source = match (source, body.upload_id, body.expected_generation) {
        (source, None, None) => source,
        (DeploySource::Head, Some(id), Some(generation)) if generation > 0 => {
            DeploySource::Upload { id, generation }
        }
        _ => {
            return Err(OneError::invalid(
                "supply upload_id and expected_generation together without another source",
            ));
        }
    };
    let trigger = match &source {
        DeploySource::Release { .. } => DeployTrigger::Rollback,
        _ => asked_by(&actor.principal),
    };
    if body.note.as_ref().is_some_and(|n| n.chars().count() > 500) {
        return Err(OneError::invalid("a note is at most 500 characters"));
    }
    // Idempotent only for an explicitly reviewed archive. A normal resource deploy can rebuild it.
    let key = match &source {
        DeploySource::Upload { id, generation } => Some(format!("upload:{id}:{generation}")),
        _ => None,
    };
    Ok(DeployOrder {
        workspace: actor.workspace,
        resource: resource.to_owned(),
        trigger,
        trigger_detail: json!({ "actor": actor.principal.account() }),
        source,
        actor: actor.principal.account(),
        options: ever_one_deploy_api::pipeline::DeployOptions {
            force_rebuild: body.force_rebuild,
            no_cache: body.no_cache,
            outside_window: body.outside_window,
            note: body.note,
            ..ever_one_deploy_api::pipeline::DeployOptions::default()
        },
        key,
    })
}

#[cfg(test)]
mod tests {
    use ever_one_core::{AccountId, Principal, SessionId};
    use ever_one_deploy_api::pipeline::DeployTrigger;

    use super::asked_by;

    #[test]
    fn upload_selection_pins_the_generation_and_never_uses_a_commit() {
        use ever_one_deploy_api::pipeline::DeploySource;
        let spec = serde_json::json!({"source":{"kind":"upload","upload_id":"upl_one"}});
        let mut source = DeploySource::Head;
        super::pin_upload(&mut source, &spec, 3).unwrap();
        assert_eq!(
            source,
            DeploySource::Upload {
                id: "upl_one".into(),
                generation: 3
            }
        );
        super::pin_upload(&mut source, &spec, 3).unwrap();
        assert!(super::pin_upload(&mut source, &spec, 4).is_err());
        let other = serde_json::json!({"source":{"kind":"upload","upload_id":"upl_two"}});
        assert!(super::pin_upload(&mut source, &other, 3).is_err());
        let git = serde_json::json!({"source":{"kind":"git"}});
        assert!(super::pin_upload(&mut source, &git, 3).is_err());
        let mut revision = DeploySource::Commit {
            sha: "a".repeat(40),
        };
        assert!(super::pin_upload(&mut revision, &spec, 3).is_err());
        let mut head = DeploySource::Head;
        super::pin_upload(&mut head, &git, 3).unwrap();
        assert_eq!(head, DeploySource::Head);
    }

    #[test]
    fn a_person_in_a_session_deploys_by_hand_and_the_rest_through_the_api() {
        let person = Principal::Account {
            account: AccountId::new(),
            session: SessionId::new(),
        };
        assert_eq!(asked_by(&person), DeployTrigger::Manual);
        assert_eq!(asked_by(&Principal::System), DeployTrigger::Api);
        assert_eq!(asked_by(&Principal::Anonymous), DeployTrigger::Api);
    }
}
