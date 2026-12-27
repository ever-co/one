//! Spec 031 / H10: the `deployments.pipeline` program on the engine's harness (real Postgres, a
//! fake clock, crash injection) with spec 024's rollout as its child, the fake target and the fake
//! builder. The platform around them (resources, releases, deployment rows) is an in-memory
//! stand-in; the server's e2e suite runs the same programs over the real plugins.
//!
//! Without `DATABASE_URL` the tests skip.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    missing_docs,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Clock, OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    ApprovalRequirement, ArtefactVerdict, Builder, DeployOptions, DeploySource, DeployTrigger,
    Lifecycle, RollbackOptions,
};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    Applied, Capabilities, Condition, DELIVERED, ExecRequest, ExecSession, ExportArtifacts,
    HttpRequest, IdempotencyKey, LogQuery, LogStream, MetricSeries, MetricsQuery, Observed,
    PROPOSED, Plan, ProcessObserved, ProcessState, Subject, TargetCx, TargetError, TargetKind,
    TargetRow, WorkloadTarget,
};
use ever_one_plugin_deploy_fake::build::{FakeBuilder, digest_of};
use ever_one_plugin_deploy_fake::snapshot::FakeSnapshots;
use ever_one_plugin_deploy_fake::workload::WorkloadFake;
use ever_one_plugin_deployments::pipeline::{
    Health, Pipeline, PipelinePorts, PipelineResource, PipelineState, SmokeResult, Stage,
};
use ever_one_plugin_deployments::release_command::ReleaseCommandProgram;
use ever_one_plugin_deployments::rollout::{
    POLL, Progress, ReleaseView, ResourceView, Rollout, RolloutPorts, RolloutState,
};
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::{
    CANCEL, MaintenanceWindow, Point, ProgramId, StartOptions, Status, Weekday,
};
use ever_one_resources_api::deploy::{DeployPolicy, SmokeCheck, SnapshotPolicy};
use serde_json::json;

const RESOURCE: &str = "res_01jcpipeline000000000000000";
const TARGET: &str = "tgt_pipeline";
const STEPS: [&str; 5] = ["admit", "source", "build", "release", "rollout"];
/// A row's statuses that end it (sticky); `unknown` is a delivered release's.
const ENDED: [&str; 7] = [
    "ready",
    "unknown",
    "error",
    "canceled",
    "skipped",
    "superseded",
    "rejected",
];
/// A row's statuses while its pipeline works.
const ACTIVE: [&str; 3] = ["building", "releasing", "deploying"];

/// A workload of `image` whose process behaves as `behavior` on the fake target.
fn workload_as(image: &str, behavior: Option<&str>) -> Workload {
    let (registry_repo, digest) = image.split_once('@').unwrap();
    let (registry, repository) = registry_repo.split_once('/').unwrap();
    let env: Vec<serde_json::Value> = behavior
        .map(|b| json!({ "name": "EVER_CONFORMANCE_BEHAVIOR", "value": b }))
        .into_iter()
        .collect();
    serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": { "registry": registry, "repository": repository, "digest": digest },
            "replicas": 2,
            "ports": [{ "name": "http", "port": 8080 }],
            "env": env,
        }],
    }))
    .unwrap()
}

#[derive(Default)]
struct Inner {
    /// Releases by id, and the deployment each was cut for.
    releases: BTreeMap<String, (ReleaseView, String)>,
    /// The deployment row's stages, in order.
    stages: BTreeMap<String, Vec<String>>,
    /// The release pointer: release, deployment.
    pointer: Option<(String, String)>,
    /// Releases that went live (the rollout's `Running`), in order.
    live: Vec<(String, String)>,
    cuts: u64,
    refused: bool,
    /// The environment's deploy windows.
    windows: Vec<MaintenanceWindow>,
    /// Why a row waits (its deploy window), by deployment.
    reasons: BTreeMap<String, Option<String>>,
    /// Each deployment's program, for what a newer start supersedes.
    programs: BTreeMap<String, ProgramId>,
    /// Set when two rows of the resource were active at once.
    overlap: bool,
    /// The resource's deploy block.
    policy: DeployPolicy,
    /// Notes by deployment.
    notes: BTreeMap<String, Vec<String>>,
    /// Deployments whose automatic rollback failed.
    rollback_failed: Vec<String>,
    /// The snapshots each deployment took, in order.
    snapshots_of: Vec<(String, Vec<String>)>,
    /// What the approval policy answers.
    requirement: Option<ApprovalRequirement>,
    /// Decisions by deployment: approvals by others, and whether anyone rejected.
    decisions: BTreeMap<String, (u32, bool)>,
    /// What the artefact checks answer.
    verdict: Option<ArtefactVerdict>,
    /// The pre-pulls asked for (spec 026 / H05): deployment and release, in order.
    prepulled: Vec<(String, String)>,
    /// Set to make a pre-pull fail.
    prepull_fails: bool,
    /// The gate process each rollout was given, by deployment.
    gates: BTreeMap<String, Option<String>>,
}

/// A target that hands a release on and never sees it run (spec 028 decisions 28 and 29), as a
/// `GitOps` repository without an observer: an apply opens a change request, merged at once
/// unless a test holds it for a person; a merged release is `delivered`, state `unknown`.
#[derive(Default)]
struct Delivering {
    inner: Mutex<DeliveringInner>,
}

#[derive(Default)]
struct DeliveringInner {
    /// The resource is placed on this target instead of the fake one.
    placed: bool,
    /// Change requests wait for [`Delivering::merge`].
    hold: bool,
    open: Option<Workload>,
    merged: Option<Workload>,
}

impl Delivering {
    fn lock(&self) -> std::sync::MutexGuard<'_, DeliveringInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A person merges the open change request.
    fn merge(&self) {
        let mut inner = self.lock();
        let open = inner.open.take().expect("an open change request");
        inner.merged = Some(open);
    }

    fn seen(subject: &Subject, workload: &Workload, state: ProcessState, kind: &str) -> Observed {
        let hashes = workload.process_hashes();
        let mut observed = Observed::absent(subject.clone());
        observed.processes = workload
            .processes
            .iter()
            .map(|p| ProcessObserved {
                name: p.name.clone(),
                spec_hash: hashes.get(&p.name).cloned(),
                template_hash: None,
                desired_replicas: p.replicas,
                ready_replicas: 0,
                previous: None,
                image_digest: Some(p.image.digest.clone()),
                restarts: 0,
                last_exit: None,
                state,
                conditions: vec![Condition {
                    kind: kind.to_owned(),
                    status: true,
                    reason: None,
                    message: Some("merged 0a1b2c".to_owned()),
                }],
            })
            .collect();
        observed
    }
}

#[async_trait]
impl WorkloadTarget for Delivering {
    fn kind(&self) -> TargetKind {
        TargetKind::Gitops
    }

    fn capabilities(&self, _: &TargetRow) -> Capabilities {
        Capabilities::default()
    }

    async fn plan(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        Ok(Plan::diff(desired, observed))
    }

    async fn apply(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        plan: &Plan,
        _: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        let mut inner = self.lock();
        if inner.open.as_ref().or(inner.merged.as_ref()) != Some(&plan.desired) {
            if inner.hold {
                inner.open = Some(plan.desired.clone());
            } else {
                inner.merged = Some(plan.desired.clone());
            }
        }
        Ok(Applied::default())
    }

    async fn observe(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let inner = self.lock();
        Ok(match (&inner.open, &inner.merged) {
            (Some(open), _) => Self::seen(subject, open, ProcessState::Pending, PROPOSED),
            (None, Some(merged)) => Self::seen(subject, merged, ProcessState::Unknown, DELIVERED),
            (None, None) => Observed::absent(subject.clone()),
        })
    }

    async fn logs(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        _: &Subject,
        _: LogQuery,
    ) -> Result<LogStream, TargetError> {
        Err(TargetError::unsupported("logs"))
    }

    async fn exec(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        _: &Subject,
        _: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        Err(TargetError::unsupported("exec"))
    }

    async fn metrics(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        _: &Subject,
        _: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        Err(TargetError::unsupported("metrics"))
    }

    async fn destroy(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        _: &Subject,
        _: IdempotencyKey,
    ) -> Result<(), TargetError> {
        Ok(())
    }

    async fn export(
        &self,
        _: &TargetCx,
        _: &TargetRow,
        _: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        Ok(ExportArtifacts::default())
    }
}

/// The platform around the programs, in memory.
struct World {
    workspace: WorkspaceId,
    target: WorkloadFake,
    delivering: Arc<Delivering>,
    builder: FakeBuilder,
    snapshots: FakeSnapshots,
    inner: Mutex<Inner>,
}

impl World {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            workspace: WorkspaceId::new(),
            target: WorkloadFake::new(),
            delivering: Arc::new(Delivering::default()),
            builder: FakeBuilder::new(),
            snapshots: FakeSnapshots::new(),
            inner: Mutex::new(Inner::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn subject(&self) -> Subject {
        Subject::new(self.workspace, "prj_1", "env_1", RESOURCE)
    }

    fn serving(&self) -> Option<String> {
        self.target.serving(TARGET, &self.subject(), "web")
    }

    fn stages(&self, deployment: &str) -> Vec<String> {
        self.lock()
            .stages
            .get(deployment)
            .cloned()
            .unwrap_or_default()
    }

    fn state(&self, deployment: &str, source: DeploySource) -> PipelineState {
        self.state_as(deployment, DeployTrigger::Push, source)
    }

    fn state_as(
        &self,
        deployment: &str,
        trigger: DeployTrigger,
        source: DeploySource,
    ) -> PipelineState {
        PipelineState::new(
            self.workspace,
            RESOURCE,
            deployment,
            trigger,
            source,
            DeployOptions::default(),
        )
    }

    /// What `pipelines::start` does (decision 9), in memory: the new pipeline's program, then
    /// every older row that has not claimed its rollout ends `superseded`, and its program is
    /// canceled (a queued one ends without running), except a build `cancel_building` spares.
    async fn arrive(
        &self,
        h: &ProgramHarness,
        deployment: &str,
        trigger: DeployTrigger,
        source: DeploySource,
        cancel_building: bool,
    ) -> ProgramId {
        let id = start(h, &self.state_as(deployment, trigger, source)).await;
        let mut cancel = Vec::new();
        {
            let mut inner = self.lock();
            inner.programs.insert(deployment.to_owned(), id.clone());
            let older: Vec<(String, ProgramId)> = inner
                .programs
                .iter()
                .filter(|(d, _)| d.as_str() != deployment)
                .map(|(d, p)| (d.clone(), p.clone()))
                .collect();
            for (d, program) in older {
                let stages = inner.stages.entry(d).or_default();
                let was = stages.last().cloned();
                if was
                    .as_deref()
                    .is_none_or(|s| ["building", "releasing"].contains(&s))
                {
                    stages.push("superseded".into());
                    if was.as_deref() != Some("building") || cancel_building {
                        cancel.push(program);
                    }
                }
            }
        }
        for program in cancel {
            // A program that ended meanwhile has nothing to stop.
            let _ = h.signal(&program, CANCEL).await;
        }
        id
    }

    fn reason(&self, deployment: &str) -> Option<String> {
        self.lock().reasons.get(deployment).cloned().flatten()
    }

    /// The target the resource is placed on.
    fn placed(&self, id: &str) -> (TargetRow, Arc<dyn WorkloadTarget>) {
        if self.delivering.lock().placed {
            (
                TargetRow::new(id, TargetKind::Gitops, id),
                self.delivering.clone(),
            )
        } else {
            (
                TargetRow::new(id, TargetKind::Fake, id),
                Arc::new(self.target.clone()),
            )
        }
    }
}

#[async_trait]
impl PipelinePorts for World {
    async fn resource(&self, id: &str) -> Result<Option<PipelineResource>, OneError> {
        Ok((id == RESOURCE).then(|| PipelineResource {
            id: RESOURCE.to_owned(),
            workspace: self.workspace,
            deleted: false,
            placed: true,
            builds_from_source: true,
        }))
    }

    async fn admit(&self, _: WorkspaceId, _: DeployTrigger) -> Result<(), OneError> {
        if self.lock().refused {
            return Err(OneError::Forbidden("the plan has no room for this".into()));
        }
        Ok(())
    }

    async fn windows(&self, _: &str) -> Result<Vec<MaintenanceWindow>, OneError> {
        Ok(self.lock().windows.clone())
    }

    async fn head(&self, _: &str) -> Result<Option<String>, OneError> {
        Ok(Some("c0ffee".into()))
    }

    fn builder(&self) -> Option<Arc<dyn Builder>> {
        Some(Arc::new(self.builder.clone()))
    }

    async fn is_release_of(
        &self,
        _: WorkspaceId,
        resource: &str,
        id: &str,
    ) -> Result<bool, OneError> {
        Ok(self
            .lock()
            .releases
            .get(id)
            .is_some_and(|(r, _)| r.resource == resource))
    }

    async fn cut(&self, state: &PipelineState) -> Result<String, OneError> {
        let mut inner = self.lock();
        if let Some((id, _)) = inner
            .releases
            .iter()
            .find(|(_, (_, deployment))| *deployment == state.deployment)
        {
            return Ok(id.clone());
        }
        let image = state.images.get("").cloned().unwrap();
        let behavior = state
            .commit
            .as_deref()
            .filter(|c| c.starts_with("smoke-fails"))
            .map(|_| "smoke-fails");
        let id = format!("rel_{:02}", inner.releases.len() + 1);
        inner.releases.insert(
            id.clone(),
            (
                ReleaseView {
                    id: id.clone(),
                    resource: RESOURCE.to_owned(),
                    workload: workload_as(&image, behavior),
                },
                state.deployment.clone(),
            ),
        );
        inner.cuts += 1;
        Ok(id)
    }

    async fn record(&self, state: &PipelineState, at: &Stage) -> Result<bool, OneError> {
        let mut inner = self.lock();
        // Sticky ends and no repeats, as the row's rules: an ended row refuses.
        let ended = inner
            .stages
            .get(&state.deployment)
            .and_then(|s| s.last())
            .is_some_and(|s| ENDED.contains(&s.as_str()));
        if ended {
            return Ok(false);
        }
        let name = match at {
            Stage::Held { opens_at } => {
                inner.reasons.insert(
                    state.deployment.clone(),
                    Some(format!("window opens at {opens_at}")),
                );
                return Ok(true);
            }
            Stage::Admitted => {
                inner.reasons.insert(state.deployment.clone(), None);
                return Ok(true);
            }
            Stage::Building { .. } => "building",
            Stage::Releasing => "releasing",
            // A command or a snapshot keeps the status it runs in; the row's phases name it.
            Stage::Snapshot | Stage::Restore | Stage::Command { .. } => return Ok(true),
            Stage::Deploying { .. } => "deploying",
            Stage::Skipped => "skipped",
            Stage::Failed(_) => "error",
            Stage::Canceled => "canceled",
            Stage::RolledBack(_) => "rolled_back",
            Stage::WaitingApproval => "waiting_approval",
            Stage::Rejected(_) => "rejected",
        };
        if ACTIVE.contains(&name)
            && inner.stages.iter().any(|(d, s)| {
                d != &state.deployment && s.last().is_some_and(|l| ACTIVE.contains(&l.as_str()))
            })
        {
            inner.overlap = true;
        }
        let stages = inner.stages.entry(state.deployment.clone()).or_default();
        if stages.last().map(String::as_str) != Some(name) {
            stages.push(name.to_owned());
        }
        Ok(true)
    }

    async fn finish(&self, state: &PipelineState, release: &str) -> Result<(), OneError> {
        let mut inner = self.lock();
        inner.pointer = Some((release.to_owned(), state.deployment.clone()));
        let end = if state.delivered.is_some() {
            "unknown"
        } else {
            "ready"
        };
        let stages = inner.stages.entry(state.deployment.clone()).or_default();
        if stages.last().map(String::as_str) != Some(end) {
            stages.push(end.into());
        }
        Ok(())
    }

    async fn policy(&self, _: &str) -> Result<DeployPolicy, OneError> {
        Ok(self.lock().policy.clone())
    }

    async fn deployed_before(&self, _: &str, deployment: &str) -> Result<bool, OneError> {
        Ok(self.lock().stages.iter().any(|(d, s)| {
            d != deployment && s.last().is_some_and(|l| l == "ready" || l == "unknown")
        }))
    }

    async fn snapshot(
        &self,
        state: &PipelineState,
        policy: SnapshotPolicy,
    ) -> Result<Vec<String>, OneError> {
        use ever_one_deploy_api::pipeline::{SnapshotRequest, Snapshotter};
        let taken = self
            .snapshots
            .take(SnapshotRequest {
                workspace: state.workspace,
                resource: state.resource.clone(),
                deployment: state.deployment.clone(),
                volumes: policy.volumes,
                database: policy.database,
                key: format!("snapshot:{}", state.deployment),
            })
            .await?;
        let ids: Vec<String> = taken.into_iter().map(|t| t.id).collect();
        self.lock()
            .snapshots_of
            .push((state.deployment.clone(), ids.clone()));
        Ok(ids)
    }

    async fn prepull(&self, state: &PipelineState) -> Result<(), OneError> {
        let mut inner = self.lock();
        if inner.prepull_fails {
            return Err(OneError::Upstream {
                service: "target".into(),
                message: "the agent of `node-1` is not linked".into(),
            });
        }
        inner.prepulled.push((
            state.deployment.clone(),
            state.release.clone().unwrap_or_default(),
        ));
        Ok(())
    }

    async fn note(&self, state: &PipelineState, note: &str) -> Result<(), OneError> {
        let mut inner = self.lock();
        let notes = inner.notes.entry(state.deployment.clone()).or_default();
        if !notes.iter().any(|n| n == note) {
            notes.push(note.to_owned());
        }
        Ok(())
    }

    async fn live_release(&self, _: &str) -> Result<Option<String>, OneError> {
        Ok(self.lock().live.last().map(|(release, _)| release.clone()))
    }

    async fn health(&self, _: &PipelineState) -> Result<Option<Health>, OneError> {
        let (row, target) = self.placed(TARGET);
        let Ok(observed) = target
            .observe(&TargetCx::new(), &row, &self.subject())
            .await
        else {
            return Ok(None);
        };
        Ok(Some(Health {
            crash_loop: observed
                .processes
                .iter()
                .any(|p| p.state == ProcessState::Degraded),
            restarts: observed.processes.iter().map(|p| p.restarts).sum(),
            ready: observed
                .processes
                .iter()
                .all(|p| p.ready_replicas >= p.desired_replicas),
        }))
    }

    async fn smoke(&self, _: &PipelineState, check: &SmokeCheck) -> Result<SmokeResult, OneError> {
        let row = TargetRow::new(TARGET, TargetKind::Fake, TARGET);
        let request = HttpRequest {
            method: "GET".into(),
            path: check.path.clone(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        Ok(
            match self
                .target
                .http_call(
                    &TargetCx::new(),
                    &row,
                    &self.subject(),
                    "web",
                    "http",
                    request,
                )
                .await
            {
                Ok(answer) if answer.status == check.expect_status => SmokeResult::Passed,
                Ok(answer) => SmokeResult::Failed(format!("answered {}", answer.status)),
                Err(e) => SmokeResult::Failed(e.to_string()),
            },
        )
    }

    async fn rollback_row(&self, state: &PipelineState, _: &str) -> Result<String, OneError> {
        Ok(format!("{}-rb", state.deployment))
    }

    async fn rollback_failed(&self, state: &PipelineState, _: &str) -> Result<(), OneError> {
        self.lock().rollback_failed.push(state.deployment.clone());
        Ok(())
    }

    async fn artefacts(&self, _: &PipelineState) -> Result<ArtefactVerdict, OneError> {
        Ok(self.lock().verdict.clone().unwrap_or(ArtefactVerdict::Pass))
    }

    async fn requirement(&self, _: &PipelineState) -> Result<ApprovalRequirement, OneError> {
        Ok(self
            .lock()
            .requirement
            .clone()
            .unwrap_or_else(ApprovalRequirement::none))
    }

    async fn decisions(&self, state: &PipelineState) -> Result<(u32, bool), OneError> {
        Ok(self
            .lock()
            .decisions
            .get(&state.deployment)
            .copied()
            .unwrap_or_default())
    }

    async fn awaiting(&self, _: &PipelineState, _: &ApprovalRequirement) -> Result<(), OneError> {
        Ok(())
    }

    async fn release_images(
        &self,
        _: WorkspaceId,
        release: &str,
    ) -> Result<Option<BTreeMap<String, String>>, OneError> {
        Ok(self.lock().releases.get(release).map(|(r, _)| {
            r.workload
                .processes
                .iter()
                .map(|p| (String::new(), p.image.reference()))
                .collect()
        }))
    }

    async fn restore(&self, state: &PipelineState) -> Result<Vec<String>, OneError> {
        use ever_one_deploy_api::pipeline::{RestoreRequest, Snapshotter};
        let snapshots = self
            .lock()
            .snapshots_of
            .iter()
            .rev()
            .find(|(d, _)| *d != state.deployment)
            .map(|(_, s)| s.clone())
            .unwrap_or_default();
        if snapshots.is_empty() {
            return Err(OneError::invalid("no-snapshot"));
        }
        let safety = self
            .snapshots
            .restore(RestoreRequest {
                workspace: state.workspace,
                resource: state.resource.clone(),
                deployment: state.deployment.clone(),
                snapshots,
                key: format!("restore:{}", state.deployment),
            })
            .await?;
        Ok(safety.into_iter().map(|t| t.id).collect())
    }
}

#[async_trait]
impl RolloutPorts for World {
    async fn release(&self, _: WorkspaceId, id: &str) -> Result<Option<ReleaseView>, OneError> {
        Ok(self.lock().releases.get(id).map(|(r, _)| r.clone()))
    }

    async fn resource(&self, id: &str) -> Result<Option<ResourceView>, OneError> {
        Ok((id == RESOURCE).then(|| ResourceView {
            id: RESOURCE.to_owned(),
            workspace: self.workspace,
            project: "prj_1".to_owned(),
            environment: "env_1".to_owned(),
            target: Some(TARGET.to_owned()),
            generation: 1,
            deleted: false,
            instance: None,
        }))
    }

    async fn target(
        &self,
        id: &str,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>)>, OneError> {
        Ok(Some(self.placed(id)))
    }

    async fn live(&self, _: &str) -> Result<Option<(String, String)>, OneError> {
        Ok(self.lock().live.last().cloned())
    }

    async fn record(&self, rollout: &RolloutState, progress: &Progress) -> Result<(), OneError> {
        let mut inner = self.lock();
        inner
            .gates
            .insert(rollout.deployment.clone(), rollout.gate.clone());
        if let Progress::Running { .. } = progress {
            let entry = (rollout.release.clone(), TARGET.to_owned());
            if inner.live.last() != Some(&entry) {
                inner.live.push(entry);
            }
        }
        // A rollout outside a pipeline (an automatic rollback's) keeps its own row.
        if !rollout.in_pipeline {
            let name = match progress {
                Progress::Deploying => "deploying",
                Progress::Running { .. } if rollout.delivered.is_some() => "unknown",
                Progress::Running { .. } => "ready",
                Progress::Failed(_) => "error",
                Progress::Canceled => "canceled",
            };
            let stages = inner.stages.entry(rollout.deployment.clone()).or_default();
            if stages.last().map(String::as_str) != Some(name) {
                stages.push(name.to_owned());
            }
        }
        Ok(())
    }
}

async fn harness(world: &Arc<World>) -> Option<ProgramHarness> {
    let h = ProgramHarness::new().await.unwrap()?;
    h.register(Rollout::new(world.clone())).unwrap();
    h.register(ReleaseCommandProgram::new(world.clone()))
        .unwrap();
    h.register(Pipeline::new(world.clone())).unwrap();
    Some(h)
}

async fn start(h: &ProgramHarness, state: &PipelineState) -> ProgramId {
    h.start_with::<Pipeline>(Some(RESOURCE), state, StartOptions::default())
        .await
        .unwrap()
        .id
}

/// Drives until `id` has ended, one poll interval at a time.
async fn finish(h: &ProgramHarness, id: &ProgramId) -> Status {
    for _ in 0..400 {
        h.run_until_idle().await.unwrap();
        let status = h.status(id).await.unwrap();
        if status.is_final() {
            return status;
        }
        h.advance(POLL);
    }
    panic!("the pipeline never ended: {:?}", h.get(id).await.unwrap());
}

/// A-H10-2: a crash before, during and after each step; every effect (the build's start, the
/// release, the apply) happens once and the deployment ends `ready` with the build's image live.
#[tokio::test]
async fn a_crash_at_every_step_repeats_no_effect() {
    for label in STEPS {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            let world = World::new();
            let Some(mut h) = harness(&world).await else {
                return;
            };
            let id = start(&h, &world.state("dpl_1", DeploySource::Head)).await;
            h.crash_at(label, point);
            for _ in 0..30 {
                h.run_until_idle().await.unwrap();
                if h.crashes().hits().contains(&(label.to_owned(), point)) {
                    break;
                }
                h.advance(Duration::from_secs(5));
            }
            assert!(
                h.crashes().hits().contains(&(label.to_owned(), point)),
                "the crash at {label} {point:?} happened"
            );
            h = h.restart();
            let status = finish(&h, &id).await;
            assert_eq!(
                status,
                Status::Succeeded,
                "{label} {point:?}: {:?}",
                h.get(&id).await
            );
            let builds = world.builder.counts(RESOURCE);
            assert_eq!(
                builds.started, 1,
                "{label} {point:?}: one build: {builds:?}"
            );
            let inner = world.lock();
            assert_eq!(inner.cuts, 1, "{label} {point:?}: one release");
            assert_eq!(inner.live.len(), 1, "{label} {point:?}: live once");
            assert_eq!(
                inner.pointer.as_ref().map(|(r, _)| r.as_str()),
                Some("rel_01")
            );
            assert_eq!(
                inner.stages["dpl_1"],
                ["building", "releasing", "deploying", "ready"],
                "{label} {point:?}"
            );
            drop(inner);
            assert_eq!(
                world.serving(),
                Some(
                    digest_of(RESOURCE, "c0ffee")
                        .split_once('@')
                        .unwrap()
                        .1
                        .to_owned()
                ),
                "{label} {point:?}"
            );
            let effects = world.target.effects(TARGET);
            assert_eq!((effects.replaced, effects.deleted), (0, 0), "{effects:?}");
        }
    }
}

/// A build that finds no change ends the deployment `skipped`; a failed build, a refusal of the
/// gate and a release that is not the resource's end it `error`; nothing reaches the target.
#[tokio::test]
async fn deployments_that_do_not_roll_out_end_where_they_should() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let id = start(
        &h,
        &world.state(
            "dpl_skip",
            DeploySource::Commit {
                sha: "skip-1".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(world.stages("dpl_skip"), ["building", "skipped"]);

    let id = start(
        &h,
        &world.state(
            "dpl_fail",
            DeploySource::Commit {
                sha: "fail-1".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Failed);
    assert_eq!(world.stages("dpl_fail"), ["building", "error"]);
    assert!(
        h.get(&id)
            .await
            .unwrap()
            .last_error
            .unwrap()
            .starts_with("build-failed")
    );

    let id = start(
        &h,
        &world.state(
            "dpl_tag",
            DeploySource::Image {
                reference: "ghcr.io/acme/web:1.4".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Failed);
    assert_eq!(world.stages("dpl_tag"), ["error"]);

    let id = start(
        &h,
        &world.state(
            "dpl_rel",
            DeploySource::Release {
                id: "rel_99".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Failed);

    world.lock().refused = true;
    let id = start(&h, &world.state("dpl_gate", DeploySource::Head)).await;
    assert_eq!(finish(&h, &id).await, Status::Failed);
    world.lock().refused = false;

    assert_eq!(
        world.target.effects(TARGET).applies,
        0,
        "nothing was applied"
    );
    assert_eq!(world.lock().cuts, 0, "no release was cut");

    // The control: the same pipeline, a commit that builds, rolls out.
    let id = start(
        &h,
        &world.state("dpl_ok", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(world.target.effects(TARGET).applies, 1);
}

/// An image by digest needs no build; a rollback to an existing release needs no build and no
/// new release (decision 18).
#[tokio::test]
async fn images_and_releases_skip_the_build() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let image = format!("ghcr.io/acme/web@sha256:{}", "1".repeat(64));
    let id = start(
        &h,
        &world.state(
            "dpl_img",
            DeploySource::Image {
                reference: image.clone(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(world.builder.counts(RESOURCE).started, 0);
    assert_eq!(world.stages("dpl_img"), ["releasing", "deploying", "ready"]);
    let first = world.lock().pointer.clone().unwrap().0;

    let id = start(
        &h,
        &world.state("dpl_new", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(world.lock().cuts, 2);

    let mut back = world.state("dpl_back", DeploySource::Release { id: first.clone() });
    back.trigger = DeployTrigger::Rollback;
    let id = start(&h, &back).await;
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(world.lock().cuts, 2, "a rollback cuts no release");
    assert_eq!(
        world.builder.counts(RESOURCE).started,
        1,
        "and builds nothing"
    );
    assert_eq!(world.stages("dpl_back"), ["deploying", "ready"]);
    assert_eq!(world.lock().pointer.clone().unwrap().0, first);
    assert_eq!(
        world.serving().as_deref(),
        Some(image.split_once('@').unwrap().1)
    );
}

/// Decision 2: a second deployment of the resource waits for the first; a cancel during the
/// build stops it, and the next one then runs.
#[tokio::test]
async fn pipelines_queue_and_a_cancel_stops_the_build() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    h.run_until_idle().await.unwrap();
    assert_eq!(world.stages("dpl_1"), ["building"]);
    assert!(
        world.stages("dpl_2").is_empty(),
        "the second waits its turn"
    );
    h.signal(&first, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &first).await, Status::Canceled);
    assert_eq!(world.stages("dpl_1"), ["building", "canceled"]);
    assert_eq!(world.builder.counts(RESOURCE).canceled, 1);
    assert_eq!(finish(&h, &second).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_2"),
        ["building", "releasing", "deploying", "ready"]
    );
    assert_eq!(world.lock().live.len(), 1, "only the second went live");
}

/// A-H10-7: random arrivals of pushes, manual deploys and rollbacks between the steps (a seeded
/// generator, so a failure repeats): the newest deployment wins, every older one that had not
/// claimed its rollout ends `superseded`, no rollout is interrupted, and no two pipelines of the
/// resource are active at once.
#[tokio::test]
async fn the_newest_deployment_wins_and_no_rollout_is_interrupted() {
    for seed in [7_u64, 42, 1_234, 99_991] {
        let world = World::new();
        let Some(h) = harness(&world).await else {
            return;
        };
        let mut rng = seed;
        let mut next = move || {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            u32::try_from(rng >> 33).unwrap_or_default()
        };
        let mut arrived: Vec<String> = Vec::new();
        for n in 0..12 {
            let deployment = format!("dpl_{n:02}");
            let live = world.lock().live.last().map(|(r, _)| r.clone());
            let (trigger, source) = match (next() % 10, live) {
                (0..=1, Some(release)) => (
                    DeployTrigger::Rollback,
                    DeploySource::Release { id: release },
                ),
                (2..=4, _) => (
                    DeployTrigger::Manual,
                    DeploySource::Commit {
                        sha: format!("m{n}"),
                    },
                ),
                _ => (
                    DeployTrigger::Push,
                    DeploySource::Commit {
                        sha: format!("p{n}"),
                    },
                ),
            };
            let cancel_building = next() % 2 == 0;
            world
                .arrive(&h, &deployment, trigger, source, cancel_building)
                .await;
            arrived.push(deployment);
            // Some of the work runs before the next arrival.
            for _ in 0..next() % 4 {
                h.run_until_idle().await.unwrap();
                h.advance(POLL);
            }
        }
        let programs: Vec<ProgramId> = world.lock().programs.values().cloned().collect();
        for id in &programs {
            finish(&h, id).await;
        }
        let (newest, older) = arrived.split_last().unwrap();
        assert_eq!(
            world.stages(newest).last().map(String::as_str),
            Some("ready"),
            "seed {seed}: the newest wins: {:?}",
            world.lock().stages
        );
        for d in older {
            let stages = world.stages(d);
            let end = stages.last().map(String::as_str);
            if stages.iter().any(|s| s == "deploying") {
                assert_eq!(
                    end,
                    Some("ready"),
                    "seed {seed}: {d} was interrupted: {stages:?}"
                );
            } else {
                assert_eq!(end, Some("superseded"), "seed {seed}: {d}: {stages:?}");
            }
        }
        assert!(
            !world.lock().overlap,
            "seed {seed}: two pipelines were active at once"
        );
    }
}

/// A-H10-9 under the fake clock: an automatic deployment outside its environment's window waits
/// in `admit` with the reason "window opens at …" and builds nothing; a rollback is never held
/// (it supersedes the waiting one); once the window opens the next push goes on, though it
/// waited longer than the pipeline's deadline.
#[tokio::test]
async fn deploy_windows_hold_automatic_deployments() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    // A first release to roll back to, before any window.
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    world.lock().programs.insert("dpl_1".into(), first);
    let release = world.lock().live.last().unwrap().0.clone();

    // A window that opens in two hours, for an hour, every day.
    let now = h.clock().now();
    let opens = now + time::Duration::hours(2);
    let window = MaintenanceWindow::new(
        vec![
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
            Weekday::Sat,
            Weekday::Sun,
        ],
        &format!("{:02}:{:02}", opens.hour(), opens.minute()),
        60,
    )
    .unwrap();
    world.lock().windows = vec![window];
    let builds = world.builder.counts(RESOURCE).started;

    let held = world
        .arrive(
            &h,
            "dpl_2",
            DeployTrigger::Push,
            DeploySource::Commit { sha: "def".into() },
            true,
        )
        .await;
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&held).await.unwrap(), Status::Waiting);
    assert!(
        world
            .reason("dpl_2")
            .is_some_and(|r| r.starts_with("window opens at ")),
        "{:?}",
        world.reason("dpl_2")
    );
    assert!(world.stages("dpl_2").is_empty(), "it is still queued");
    assert_eq!(
        world.builder.counts(RESOURCE).started,
        builds,
        "nothing built"
    );

    // A rollback passes at once and ends the held push.
    let back = world
        .arrive(
            &h,
            "dpl_3",
            DeployTrigger::Rollback,
            DeploySource::Release {
                id: release.clone(),
            },
            true,
        )
        .await;
    assert_eq!(finish(&h, &back).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_3").last().map(String::as_str),
        Some("ready")
    );
    assert_eq!(world.stages("dpl_2"), ["superseded"]);
    assert_eq!(finish(&h, &held).await, Status::Canceled);

    // The next push waits for the window, then deploys.
    let later = world
        .arrive(
            &h,
            "dpl_4",
            DeployTrigger::Push,
            DeploySource::Commit { sha: "fed".into() },
            true,
        )
        .await;
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&later).await.unwrap(), Status::Waiting);
    h.advance(Duration::from_mins(121));
    assert_eq!(finish(&h, &later).await, Status::Succeeded);
    assert_eq!(
        world.reason("dpl_4"),
        None,
        "admitted: the reason is cleared"
    );
    assert_eq!(
        world.stages("dpl_4"),
        ["building", "releasing", "deploying", "ready"]
    );
}

/// A program's state, as the engine stored it.
async fn state_of(h: &ProgramHarness, id: &ProgramId) -> serde_json::Value {
    sqlx::query_scalar("SELECT state FROM one_program WHERE id = $1")
        .bind(id.as_str())
        .fetch_one(h.pool())
        .await
        .unwrap()
}

/// Release commands (`pre` and `post`) from a deploy block.
fn with_commands(world: &World, commands: &serde_json::Value) {
    world.lock().policy =
        DeployPolicy::of(&json!({ "deploy": { "release_commands": commands.clone() } })).unwrap();
}

/// The live image of the resource's `web` process, if any.
fn live_image(world: &World) -> Option<String> {
    world.serving()
}

/// A-H10-3: a failing `pre` command ends the deployment `error` with its log's tail before any
/// replica of the new release starts (the target still serves the old one, and the one-shot
/// process is gone); a passing one lets the deployment go on; a `first` command runs only on the
/// resource's first deployment.
#[tokio::test]
async fn a_failing_pre_command_leaves_the_target_untouched() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    with_commands(
        &world,
        &json!([
            { "name": "setup", "phase": "pre", "when": "first", "command": ["app", "setup"] },
            { "name": "migrate", "phase": "pre", "command": ["app", "migrate"] }
        ]),
    );
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1"),
        ["building", "releasing", "deploying", "ready"]
    );
    let serving = live_image(&world).expect("the first release serves");
    let ran_first = state_of(&h, &first).await;
    assert_eq!(
        ran_first["ran"],
        json!(["setup", "migrate"]),
        "both ran on the first deployment"
    );

    // The second deployment: `setup` is skipped, and `migrate` fails.
    with_commands(
        &world,
        &json!([
            { "name": "setup", "phase": "pre", "when": "first", "command": ["app", "setup"] },
            { "name": "migrate", "phase": "pre", "command": ["app", "migrate"],
              "env": { "EVER_CONFORMANCE_BEHAVIOR": "crash-loop" } }
        ]),
    );
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    finish(&h, &second).await;
    assert_eq!(world.stages("dpl_2"), ["building", "releasing", "error"]);
    let view = state_of(&h, &second).await;
    let failure = view["failure"].as_str().unwrap().to_owned();
    assert!(
        failure.starts_with("release_command_failed: migrate (exit 1)"),
        "{failure}"
    );
    assert!(
        failure.contains("exited with code 1"),
        "the log tail: {failure}"
    );
    assert_eq!(view["ran"], json!(["migrate"]), "setup was not run again");
    assert_eq!(
        live_image(&world).as_deref(),
        Some(serving.as_str()),
        "no replica of the new release started"
    );
    assert!(world.lock().live.len() == 1, "nothing new went live");
}

/// A `post` command that fails with `continue` goes to the notes and the deployment ends
/// `ready`; one that outlives its time limit is stopped and, with `fail`, rolls it back.
#[tokio::test]
async fn post_commands_note_or_fail_and_a_slow_one_is_stopped() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    with_commands(
        &world,
        &json!([
            { "name": "warm", "phase": "post", "on_failure": "continue", "command": ["warm"],
              "env": { "EVER_CONFORMANCE_BEHAVIOR": "crash-loop" } }
        ]),
    );
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("ready")
    );
    let notes = world.lock().notes.get("dpl_1").cloned().unwrap_or_default();
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with("release_command_failed: warm (exit 1)")),
        "{notes:?}"
    );

    with_commands(
        &world,
        &json!([
            { "name": "report", "phase": "post", "command": ["report"], "timeout_seconds": 30,
              "env": { "EVER_CONFORMANCE_BEHAVIOR": "runs-forever" } }
        ]),
    );
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    finish(&h, &second).await;
    // A `post` failure with `fail` rolls back to the release that served before.
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("rolled_back")
    );
    let failure = state_of(&h, &second).await["rollback_reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(failure.contains("report (timed out)"), "{failure}");
}

/// A deployment that asks for a snapshot takes one before it touches the target, once however often
/// the step runs; a provider that cannot take it ends the deployment `snapshot-failed` with nothing
/// applied; a rollback takes none.
#[tokio::test]
async fn a_snapshot_is_taken_before_the_target_is_touched() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    world.lock().policy =
        DeployPolicy::of(&json!({ "deploy": { "snapshot": { "before": true } } })).unwrap();
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(world.snapshots.taken(RESOURCE), 1);
    assert_eq!(
        state_of(&h, &first).await["snapshots"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "volumes and the database"
    );
    let serving = live_image(&world).unwrap();
    let release = world.lock().live.last().unwrap().0.clone();

    world.snapshots.set_failing(RESOURCE, true);
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    finish(&h, &second).await;
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("error")
    );
    let failure = state_of(&h, &second).await["failure"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(failure.starts_with("snapshot-failed:"), "{failure}");
    assert_eq!(live_image(&world).as_deref(), Some(serving.as_str()));
    assert_eq!(world.lock().live.len(), 1, "nothing applied");

    // A rollback takes no snapshot, even while the provider fails.
    let back = start(
        &h,
        &world.state_as(
            "dpl_3",
            DeployTrigger::Rollback,
            DeploySource::Release { id: release },
        ),
    )
    .await;
    assert_eq!(finish(&h, &back).await, Status::Succeeded);
    assert_eq!(world.snapshots.taken(RESOURCE), 1);
}

/// A smoke check on `/healthz` for `verify` seconds, with or without the automatic rollback.
fn verified(world: &World, verify: u32, auto_rollback: bool) {
    world.lock().policy = DeployPolicy::of(&json!({ "deploy": { "rollout": {
        "verify_seconds": verify, "auto_rollback": auto_rollback,
        "smoke": [{ "path": "/healthz", "via": "internal" }]
    } } }))
    .unwrap();
}

/// A-H10-4: a release whose smoke check fails twice in a row in the verification window is
/// rolled back automatically, without a build: the release that served before serves again, the
/// rollback is a child deployment that ends `ready`, the original ends `rolled_back`. A first
/// release has nothing to roll back to and ends `error`; with `auto_rollback: false` too.
#[tokio::test]
async fn a_release_failing_its_verification_is_rolled_back() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    verified(&world, 30, true);
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("ready")
    );
    let serving = live_image(&world).unwrap();
    let builds = world.builder.counts(RESOURCE).started;

    let bad = start(
        &h,
        &world.state(
            "dpl_2",
            DeploySource::Commit {
                sha: "smoke-fails-1".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &bad).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_2"),
        ["building", "releasing", "deploying", "rolled_back"]
    );
    assert_eq!(world.stages("dpl_2-rb"), ["deploying", "ready"]);
    assert_eq!(live_image(&world).as_deref(), Some(serving.as_str()));
    assert_eq!(
        world.builder.counts(RESOURCE).started,
        builds + 1,
        "the rollback built nothing"
    );

    // Without the automatic rollback the failure ends the deployment with the release live.
    verified(&world, 30, false);
    assert!(
        world.lock().gates.values().all(Option::is_none),
        "no gate was named"
    );
    let kept = start(
        &h,
        &world.state(
            "dpl_3",
            DeploySource::Commit {
                sha: "smoke-fails-2".into(),
            },
        ),
    )
    .await;
    finish(&h, &kept).await;
    assert_eq!(
        world.stages("dpl_3").last().map(String::as_str),
        Some("error")
    );
}

/// The rollout of a release gets the policy's gate process; the automatic rollback's rollout puts
/// back a release that ran and has none.
#[tokio::test]
async fn the_policy_gate_reaches_the_release_rollout_not_the_rollback() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    world.lock().policy = DeployPolicy::of(&json!({ "deploy": { "rollout": {
        "gate": "web", "verify_seconds": 30, "auto_rollback": true,
        "smoke": [{ "path": "/healthz", "via": "internal" }]
    } } }))
    .unwrap();
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    let bad = start(
        &h,
        &world.state(
            "dpl_2",
            DeploySource::Commit {
                sha: "smoke-fails-1".into(),
            },
        ),
    )
    .await;
    assert_eq!(finish(&h, &bad).await, Status::Succeeded);
    assert_eq!(world.stages("dpl_2-rb"), ["deploying", "ready"]);
    let gates = world.lock().gates.clone();
    assert_eq!(gates.get("dpl_1"), Some(&Some("web".to_owned())));
    assert_eq!(gates.get("dpl_2"), Some(&Some("web".to_owned())));
    assert_eq!(gates.get("dpl_2-rb"), Some(&None), "{gates:?}");
}

/// Spec 028 decision 29: a release that a `GitOps` target only delivered (merged, and nothing
/// observes it run) is not verified: its deployment ends `unknown`, never `ready` on faith, with
/// the release live and the pointer moved. Nothing rolls it back, though a verification would see
/// no ready replica and fail.
#[tokio::test]
async fn a_delivered_release_is_not_verified_and_ends_unknown() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    world.delivering.lock().placed = true;
    verified(&world, 30, true);
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1"),
        ["building", "releasing", "deploying", "unknown"]
    );
    assert_eq!(state_of(&h, &first).await["delivered"], "merged 0a1b2c");

    // The second has a release to roll back to, and nothing rolls it back either.
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    assert_eq!(finish(&h, &second).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_2"),
        ["building", "releasing", "deploying", "unknown"]
    );
    assert!(world.stages("dpl_2-rb").is_empty(), "no automatic rollback");
    let inner = world.lock();
    let (pointer, by) = inner.pointer.clone().unwrap();
    assert_eq!(by, "dpl_2");
    assert_eq!(
        inner.live.last().map(|(release, _)| release.clone()),
        Some(pointer),
        "the delivered release is live"
    );
    assert!(inner.rollback_failed.is_empty());
}

/// A pipeline whose release waits for a person to merge its change request (spec 028 decision 28)
/// waits past six hours, with no hard deadline; merged, it ends delivered.
#[tokio::test]
async fn a_change_request_merged_hours_later_still_ends_the_deployment() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    world.delivering.lock().placed = true;
    world.delivering.lock().hold = true;
    let id = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    for _ in 0..8 {
        h.run_until_idle().await.unwrap();
        h.advance(Duration::from_hours(1));
    }
    h.run_until_idle().await.unwrap();
    assert!(
        !h.status(&id).await.unwrap().is_final(),
        "it still waits for the merge: {:?}",
        h.get(&id).await.unwrap()
    );
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("deploying")
    );
    world.delivering.merge();
    assert_eq!(finish(&h, &id).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("unknown")
    );
}

/// A-H10-4: an automatic rollback that fails is never followed by another: the program waits for
/// a person and `deployment.rollback_failed` is said.
#[tokio::test]
async fn a_failed_automatic_rollback_waits_for_a_person() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    verified(&world, 30, true);
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    // The release to go back to disappears: its rollback cannot run.
    let previous = world.lock().live.last().unwrap().0.clone();
    let bad = start(
        &h,
        &world.state(
            "dpl_2",
            DeploySource::Commit {
                sha: "smoke-fails-1".into(),
            },
        ),
    )
    .await;
    for _ in 0..60 {
        h.run_until_idle().await.unwrap();
        if world.stages("dpl_2").last().map(String::as_str) == Some("deploying")
            && world.lock().releases.len() == 2
        {
            world.lock().releases.remove(&previous);
        }
        if !world.lock().rollback_failed.is_empty() {
            break;
        }
        h.advance(POLL);
    }
    h.run_until_idle().await.unwrap();
    assert_eq!(world.lock().rollback_failed, ["dpl_2"]);
    assert_eq!(
        h.status(&bad).await.unwrap(),
        Status::Waiting,
        "a person decides"
    );
    assert_eq!(
        world.stages("dpl_2-rb").last().map(String::as_str),
        Some("error")
    );
}

/// A rollback of `resource` to `release` with these switches.
fn rollback_to(
    world: &World,
    deployment: &str,
    release: &str,
    keep_config: bool,
    with_data: bool,
) -> PipelineState {
    let mut state = world.state_as(
        deployment,
        DeployTrigger::Rollback,
        DeploySource::Release {
            id: release.to_owned(),
        },
    );
    state.options.rollback = RollbackOptions {
        keep_config,
        with_data,
        run_release_commands: false,
    };
    state
}

/// A-H10-5: a rollback deploys the old release with no build and no new release; with
/// `keep_config` it cuts one new release of the old digests, still with no build.
#[tokio::test]
async fn a_rollback_keeps_or_renews_the_configuration() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    for (n, sha) in [(1, "abc"), (2, "def")] {
        let id = start(
            &h,
            &world.state(
                &format!("dpl_{n}"),
                DeploySource::Commit { sha: sha.into() },
            ),
        )
        .await;
        assert_eq!(finish(&h, &id).await, Status::Succeeded);
    }
    let (first, second) = {
        let inner = world.lock();
        (inner.live[0].0.clone(), inner.live[1].0.clone())
    };
    let builds = world.builder.counts(RESOURCE).started;
    let cuts = world.lock().cuts;

    let back = start(&h, &rollback_to(&world, "dpl_3", &first, false, false)).await;
    assert_eq!(finish(&h, &back).await, Status::Succeeded);
    assert_eq!(world.lock().live.last().unwrap().0, first);
    assert_eq!(world.lock().cuts, cuts, "no new release");

    let kept = start(&h, &rollback_to(&world, "dpl_4", &second, true, false)).await;
    assert_eq!(finish(&h, &kept).await, Status::Succeeded);
    let (live, cut) = {
        let inner = world.lock();
        (inner.live.last().unwrap().0.clone(), inner.cuts)
    };
    assert_eq!(cut, cuts + 1, "keep_config cuts one release");
    assert_ne!(live, second);
    let digest = |release: &str| {
        world.lock().releases[release].0.workload.processes[0]
            .image
            .digest
            .clone()
    };
    assert_eq!(digest(&live), digest(&second), "of the old digests");
    assert_eq!(world.builder.counts(RESOURCE).started, builds, "no build");
}

/// A rollback `with_data` restores the snapshots the deployment it rolls back from took, each after
/// a safety snapshot; without snapshots to restore it ends before the target changes.
#[tokio::test]
async fn a_rollback_with_data_restores_the_snapshots() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    let release = world.lock().live.last().unwrap().0.clone();

    // Nothing to restore yet: the deployment it rolls back from took no snapshot.
    let none = start(&h, &rollback_to(&world, "dpl_2", &release, false, true)).await;
    finish(&h, &none).await;
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("error")
    );
    let failure = state_of(&h, &none).await["failure"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(failure.starts_with("restore-failed"), "{failure}");

    world.lock().policy =
        DeployPolicy::of(&json!({ "deploy": { "snapshot": { "before": true } } })).unwrap();
    let second = start(
        &h,
        &world.state("dpl_3", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    assert_eq!(finish(&h, &second).await, Status::Succeeded);
    let taken = world
        .lock()
        .snapshots_of
        .iter()
        .find(|(d, _)| d == "dpl_3")
        .map(|(_, s)| s.clone())
        .unwrap();

    let back = start(&h, &rollback_to(&world, "dpl_4", &release, false, true)).await;
    assert_eq!(finish(&h, &back).await, Status::Succeeded);
    assert_eq!(world.snapshots.restored(RESOURCE), taken);
    assert_eq!(world.lock().live.last().unwrap().0, release);
}

/// A policy that needs `approvals` approvals within `timeout`.
fn needs(world: &World, approvals: u8, timeout: Duration, wait_minutes: Option<u32>) {
    world.lock().requirement = Some(ApprovalRequirement {
        approvals,
        timeout: Some(timeout),
        wait_minutes,
        ..ApprovalRequirement::none()
    });
}

/// Drives until `id` waits, with the fake clock still.
async fn settle_waiting(h: &ProgramHarness) {
    for _ in 0..20 {
        h.run_until_idle().await.unwrap();
        h.advance(POLL);
    }
}

/// Spec 026 / H05 decision 19: a new release's images are pulled onto its target once it is cut,
/// before anyone approves it; a pre-pull that fails is a note and the deployment goes on; a
/// rollback deploys a release the target keeps and pulls nothing ahead.
#[tokio::test]
async fn a_new_release_is_pulled_ahead_before_its_approvals() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    needs(&world, 1, Duration::from_hours(1), None);
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    settle_waiting(&h).await;
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("waiting_approval")
    );
    let pulled = world.lock().prepulled.clone();
    assert_eq!(pulled.len(), 1, "{pulled:?}");
    assert_eq!(pulled[0].0, "dpl_1");
    assert!(pulled[0].1.starts_with("rel_"), "{pulled:?}");
    world.lock().decisions.insert("dpl_1".into(), (1, false));
    h.signal(&first, "approve").await.unwrap();
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    let released = world.lock().live.last().unwrap().0.clone();
    assert_eq!(
        released, pulled[0].1,
        "the release pulled ahead is the one deployed"
    );

    world.lock().requirement = None;
    world.lock().prepull_fails = true;
    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    assert_eq!(finish(&h, &second).await, Status::Succeeded);
    let notes = world.lock().notes.get("dpl_2").cloned().unwrap_or_default();
    assert!(
        notes
            .iter()
            .any(|n| n.starts_with("the images were not pulled ahead: ")),
        "{notes:?}"
    );

    world.lock().prepull_fails = false;
    let back = start(&h, &rollback_to(&world, "dpl_3", &released, false, false)).await;
    assert_eq!(finish(&h, &back).await, Status::Succeeded);
    let renewed = start(&h, &rollback_to(&world, "dpl_4", &released, true, false)).await;
    assert_eq!(finish(&h, &renewed).await, Status::Succeeded);
    assert_eq!(
        world.lock().prepulled.len(),
        1,
        "a rollback pulls nothing ahead"
    );
}

/// A-H10-10: a deployment that needs two approvals waits (`waiting_approval`) until two people
/// other than its requester approved, then deploys; a rejection ends the next one `rejected`
/// before any release command ran; one nobody decides on ends `canceled` at its timeout.
#[tokio::test]
async fn approvals_hold_a_deployment_and_a_rejection_ends_it() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    with_commands(
        &world,
        &json!([{ "name": "migrate", "phase": "pre", "command": ["app", "migrate"] }]),
    );
    needs(&world, 2, Duration::from_hours(1), None);

    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    settle_waiting(&h).await;
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("waiting_approval")
    );
    world.lock().decisions.insert("dpl_1".into(), (1, false));
    h.signal(&first, "approve").await.unwrap();
    settle_waiting(&h).await;
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("waiting_approval"),
        "one of two"
    );
    world.lock().decisions.insert("dpl_1".into(), (2, false));
    h.signal(&first, "approve").await.unwrap();
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_1").last().map(String::as_str),
        Some("ready")
    );

    let second = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    settle_waiting(&h).await;
    world.lock().decisions.insert("dpl_2".into(), (0, true));
    h.signal(&second, "reject").await.unwrap();
    finish(&h, &second).await;
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("rejected")
    );
    assert_eq!(
        state_of(&h, &second).await["ran"],
        json!([]),
        "no release command ran"
    );

    let third = start(
        &h,
        &world.state("dpl_3", DeploySource::Commit { sha: "fed".into() }),
    )
    .await;
    settle_waiting(&h).await;
    h.advance(Duration::from_mins(61));
    finish(&h, &third).await;
    assert_eq!(
        world.stages("dpl_3").last().map(String::as_str),
        Some("canceled")
    );
}

/// A-H10-15 with slot fakes: a policy's `deny` ends the deployment `rejected` with no approver
/// asked; `wait_minutes` holds it after its last approval; an artefact check's block ends it
/// before approval, and a warning goes to its notes while it deploys.
#[tokio::test]
async fn a_policy_refusal_a_wait_timer_and_artefact_checks() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    world.lock().requirement = Some(ApprovalRequirement {
        deny: Some("production is frozen".into()),
        ..ApprovalRequirement::none()
    });
    let denied = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    finish(&h, &denied).await;
    assert_eq!(world.stages("dpl_1"), ["building", "releasing", "rejected"]);

    needs(&world, 1, Duration::from_hours(1), Some(10));
    let timed = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    settle_waiting(&h).await;
    world.lock().decisions.insert("dpl_2".into(), (1, false));
    h.signal(&timed, "approve").await.unwrap();
    settle_waiting(&h).await;
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("waiting_approval"),
        "the wait timer holds it"
    );
    h.advance(Duration::from_mins(10));
    assert_eq!(finish(&h, &timed).await, Status::Succeeded);
    assert_eq!(
        world.stages("dpl_2").last().map(String::as_str),
        Some("ready")
    );

    world.lock().requirement = None;
    world.lock().verdict = Some(ArtefactVerdict::Block(vec!["CVE-2026-0001".into()]));
    let blocked = start(
        &h,
        &world.state("dpl_3", DeploySource::Commit { sha: "fed".into() }),
    )
    .await;
    finish(&h, &blocked).await;
    assert_eq!(world.stages("dpl_3"), ["building", "releasing", "error"]);
    world.lock().verdict = Some(ArtefactVerdict::Warn(vec!["an old base image".into()]));
    let warned = start(
        &h,
        &world.state("dpl_4", DeploySource::Commit { sha: "cab".into() }),
    )
    .await;
    assert_eq!(finish(&h, &warned).await, Status::Succeeded);
    assert!(
        world.lock().notes["dpl_4"]
            .iter()
            .any(|n| n == "artefact check: an old base image")
    );
}

/// A lifecycle action over the current release.
fn lifecycle(world: &World, deployment: &str, release: &str, action: Lifecycle) -> PipelineState {
    let mut state = world.state_as(
        deployment,
        DeployTrigger::Restart,
        DeploySource::Release {
            id: release.to_owned(),
        },
    );
    state.options.lifecycle = Some(action);
    state
}

/// The replicas the fake target is asked to run of the resource's `web` process.
async fn web(world: &World) -> u32 {
    let observed = world
        .target
        .observe(
            &TargetCx::new(),
            &TargetRow::new(TARGET, TargetKind::Fake, TARGET),
            &world.subject(),
        )
        .await
        .unwrap();
    let p = observed.processes.iter().find(|p| p.name == "web").unwrap();
    p.desired_replicas
}

/// A-H10-14: a restart rolls the current release again with no build and no new release; a stop
/// takes every process to 0 replicas and keeps the release; a start brings them back.
#[tokio::test]
async fn restart_stop_and_start_keep_the_release() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    let release = world.lock().live.last().unwrap().0.clone();
    let (builds, cuts) = (world.builder.counts(RESOURCE).started, world.lock().cuts);

    for (n, action, replicas) in [
        (2, Lifecycle::Restart, 2),
        (3, Lifecycle::Stop, 0),
        (4, Lifecycle::Start, 2),
    ] {
        let id = start(
            &h,
            &lifecycle(&world, &format!("dpl_{n}"), &release, action),
        )
        .await;
        assert_eq!(finish(&h, &id).await, Status::Succeeded, "{action:?}");
        assert_eq!(web(&world).await, replicas, "{action:?}");
        assert_eq!(world.lock().live.last().unwrap().0, release, "{action:?}");
    }
    assert_eq!(world.builder.counts(RESOURCE).started, builds, "no build");
    assert_eq!(world.lock().cuts, cuts, "no new release");
}

/// Drives `id` until its `running` command is set (the clock moves `POLL` between rounds).
async fn until_a_command_runs(h: &ProgramHarness, id: &ProgramId) {
    for _ in 0..30 {
        h.run_until_idle().await.unwrap();
        if !state_of(h, id).await["running"].is_null() {
            return;
        }
        h.advance(POLL);
    }
    panic!("no command ran");
}

/// Decision 25: a cancel in every phase. Waiting for approvals, it ends `canceled`; in a `pre`
/// command, the command is stopped (and noted) and its one-shot process is gone; during the
/// rollout, before the switch, the rollout puts back the release that served before; after the
/// switch (in `verify`), that release is rolled out again and the deployment still ends `canceled`.
/// A cancel during the build is `pipelines_queue_and_a_cancel_stops_the_build`.
#[tokio::test]
async fn a_cancel_in_every_phase_ends_as_decision_25_says() {
    let world = World::new();
    let Some(h) = harness(&world).await else {
        return;
    };
    let first = start(
        &h,
        &world.state("dpl_1", DeploySource::Commit { sha: "abc".into() }),
    )
    .await;
    assert_eq!(finish(&h, &first).await, Status::Succeeded);
    let serving = live_image(&world).unwrap();
    let previous = world.lock().live.last().unwrap().0.clone();
    let last = |d: &str| world.stages(d).last().cloned();

    // Waiting for its approvals.
    needs(&world, 1, Duration::from_hours(1), None);
    let waiting = start(
        &h,
        &world.state("dpl_2", DeploySource::Commit { sha: "def".into() }),
    )
    .await;
    settle_waiting(&h).await;
    assert_eq!(last("dpl_2").as_deref(), Some("waiting_approval"));
    h.signal(&waiting, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &waiting).await, Status::Canceled);
    assert_eq!(last("dpl_2").as_deref(), Some("canceled"));
    world.lock().requirement = None;

    // In a `pre` command that would run for ever.
    with_commands(
        &world,
        &json!([{ "name": "migrate", "phase": "pre", "command": ["app", "migrate"],
                  "timeout_seconds": 3600,
                  "env": { "EVER_CONFORMANCE_BEHAVIOR": "runs-forever" } }]),
    );
    let destroys = world.target.effects(TARGET).destroys;
    let commanded = start(
        &h,
        &world.state("dpl_3", DeploySource::Commit { sha: "fed".into() }),
    )
    .await;
    until_a_command_runs(&h, &commanded).await;
    h.advance(POLL);
    h.run_until_idle().await.unwrap();
    h.signal(&commanded, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &commanded).await, Status::Canceled);
    assert_eq!(last("dpl_3").as_deref(), Some("canceled"));
    assert!(
        world.lock().notes["dpl_3"]
            .iter()
            .any(|n| n == "the release command `migrate` was stopped by a cancel"),
        "{:?}",
        world.lock().notes
    );
    assert!(
        world.target.effects(TARGET).destroys > destroys,
        "the one-shot process is gone"
    );
    assert_eq!(live_image(&world).as_deref(), Some(serving.as_str()));

    // During the rollout, before the switch.
    verified(&world, 30, true);
    let rolling = start(
        &h,
        &world.state("dpl_4", DeploySource::Commit { sha: "cab".into() }),
    )
    .await;
    for _ in 0..30 {
        h.run_until_idle().await.unwrap();
        if last("dpl_4").as_deref() == Some("deploying") {
            break;
        }
        h.advance(POLL);
    }
    assert_eq!(last("dpl_4").as_deref(), Some("deploying"));
    assert_eq!(
        world.lock().live.last().unwrap().0,
        previous,
        "not switched yet"
    );
    h.signal(&rolling, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &rolling).await, Status::Canceled);
    assert_eq!(last("dpl_4").as_deref(), Some("canceled"));
    // The old release is applied again; the fake target reports it once its replicas are seen
    // ready again.
    for _ in 0..3 {
        web(&world).await;
    }
    assert_eq!(live_image(&world).as_deref(), Some(serving.as_str()));
    assert!(world.stages("dpl_4-rb").is_empty(), "nothing to roll back");

    // After the switch, in `verify`.
    let switched = world.lock().live.len();
    let verifying = start(
        &h,
        &world.state("dpl_5", DeploySource::Commit { sha: "bad".into() }),
    )
    .await;
    for _ in 0..30 {
        h.run_until_idle().await.unwrap();
        if world.lock().live.len() > switched {
            break;
        }
        h.advance(POLL);
    }
    assert_ne!(
        live_image(&world).as_deref(),
        Some(serving.as_str()),
        "the new release is live"
    );
    h.signal(&verifying, CANCEL).await.unwrap();
    assert_eq!(finish(&h, &verifying).await, Status::Canceled);
    assert_eq!(last("dpl_5").as_deref(), Some("canceled"));
    assert_eq!(world.stages("dpl_5-rb"), ["deploying", "ready"]);
    assert_eq!(live_image(&world).as_deref(), Some(serving.as_str()));
    assert!(
        world.lock().notes["dpl_5"]
            .iter()
            .any(|n| *n == format!("canceled after the switch: rolled back to {previous}")),
        "{:?}",
        world.lock().notes
    );
}
