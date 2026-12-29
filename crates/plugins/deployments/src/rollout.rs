//! `deployments.rollout` (spec 024 / H03 decisions 11–13): the durable program that takes one
//! release of one resource onto its target.
//!
//! ```text
//! resolve → plan → apply → wait_ready → switch → retire → done
//!     a refusal that will never pass, the readiness timeout → failed
//!     a person's cancel, at the next step boundary          → canceled
//! ```
//!
//! - **resolve** reads the release, the resource and its target, and notes where the resource
//!   runs now (the release that last went live and the target it went live on).
//! - **plan** asks the adapter what applying the release would change.
//! - **apply** carries it out under the step's idempotency key. A transient failure is retried
//!   with the same key; an unreachable target is waited for, never failed.
//! - **`wait_ready`** polls `observe` until the target runs exactly the release, all of it ready
//!   ([`Observed::converged`]), or the rollout's timeout passes. A target that ends the rollout
//!   itself (a process of the release carries `rollout-failed`: a node agent's crash loop or a
//!   replica that cannot start, spec 026 decision 16) fails it at once with the target's cause
//!   and evidence ([`Observed::failed`]; changed later by H05).
//! - **switch** makes the release the resource's current one and reports `running` with the
//!   generation the rollout started from.
//! - **retire** is the second half of a placement move (decision 11): only once the release is
//!   ready on the new target is the workload removed from the old one, so the two are never
//!   both stopped.
//!
//! A rollout whose policy names a **gate process** (`deploy.rollout.gate`)
//! runs `apply` and `wait_ready` twice. The first time the target gets [`first_wave`]: the gate
//! on the release's definition, every other process as it ran before. Once the gate is ready on
//! the release, the second `apply` takes the whole release. A gate that fails or is not ready in
//! time fails the rollout before any other process moved; the failure puts back what ran before,
//! as below. A restart or a scale has no gate.
//!
//! One rollout runs per resource at a time (group `resource-lifecycle`); a release that arrives
//! meanwhile queues behind it and never interrupts it. A person's cancel ends the rollout at its
//! next boundary and puts back what ran before: the previous release applied again on the same
//! target, or (a first deploy, a move) whatever the rollout started is removed. A cancel that
//! arrives after the switch has nothing to undo: the release is live.
//!
//! A rollout that fails (a refusal that will never pass, the readiness timeout) also puts back
//! what ran before, until spec H10 brings the rollback policy. A first deploy that fails has
//! nothing to go back to: what it started stays on the target for a person to look at.
//!
//! A target that hands the release on to another system (a `GitOps` repository, spec 028
//! decisions 28 and 29; changed later by H07) adds two things, and nothing else changes:
//! - while the release waits for a person ([`Observed::proposed`]: a change request to merge),
//!   `wait_ready` looks every [`PROPOSAL_POLL`] and its readiness clock does not run; once it is
//!   merged and nothing observes it run ([`Observed::delivered`]), the rollout switches with the
//!   release **delivered**: current, but its deployment says `unknown`, never `ready` on faith;
//! - a cancel or a failure before the switch first asks the target to withdraw what it was handed
//!   ([`WorkloadTarget::withdraw`]: close the change request); when it did, nothing reached the
//!   target and there is nothing to put back. Targets that act at once answer `false` and the
//!   rollout puts back what ran before, as above.
//!
//! The program reaches the rest of the platform through [`RolloutPorts`], so the same steps run
//! on the engine's test harness with in-memory ports and the fake target.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload::{Process, Workload};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Observed, Subject, TargetCx, TargetError, TargetRow, WorkloadTarget,
};
use ever_one_programs::{
    CANCEL, Flow, OnConflict, Program, SignalSpec, Spec, StepCx, StepError, StepResult,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The permission that starts and cancels a rollout.
pub const WRITE: &str = "deployments:write";
/// How long a rollout waits for readiness unless its start says otherwise (decision 12).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(10);
/// The longest wait a start may ask for.
pub const MAX_TIMEOUT: Duration = Duration::from_hours(1);
/// The pause between two looks at a target that is rolling out.
pub const POLL: Duration = Duration::from_secs(2);
/// The pause before asking an unreachable target again.
pub const UNREACHABLE_POLL: Duration = Duration::from_secs(10);
/// The pause between two looks at a release that waits for a person (spec 028 decision 28).
pub const PROPOSAL_POLL: Duration = Duration::from_mins(1);

/// A release, as the rollout needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseView {
    /// `rel_<ULID>`.
    pub id: String,
    /// The resource it belongs to.
    pub resource: String,
    /// What to run.
    pub workload: Workload,
}

/// A resource, as the rollout needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceView {
    /// `res_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The project.
    pub project: String,
    /// The environment (`env_<ULID>`).
    pub environment: String,
    /// The target its placement names, if it is placed.
    pub target: Option<String>,
    /// The generation of its spec and placement now.
    pub generation: i64,
    /// Whether it is deleted.
    pub deleted: bool,
    /// A per-ref instance's ref label (`pr-42`, `feature-x`; spec 033 / H12), `None` for a base
    /// resource.
    pub instance: Option<String>,
}

impl ResourceView {
    /// The resource's subject on its target. A per-ref instance carries its ref's label, which
    /// names its hosts `<resource>-<ref>-<project>` (H06 decision 12).
    #[must_use]
    pub fn subject(&self) -> Subject {
        let subject = Subject::new(
            self.workspace,
            self.project.clone(),
            self.environment.clone(),
            self.id.clone(),
        );
        match &self.instance {
            Some(label) => subject.with_instance(label.clone()),
            None => subject,
        }
    }
}

/// Where a rollout stands, for the resource's status and the deployment row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Applying, or waiting for readiness.
    Deploying,
    /// The release runs, all of it ready, at this generation.
    Running {
        /// The generation the target has converged to.
        generation: i64,
    },
    /// The rollout failed. What ran before, if anything did, still runs.
    Failed(String),
    /// A person canceled it. What ran before, if anything did, still runs.
    Canceled,
}

/// What the rollout needs of the rest of the platform. Every method may be called again with
/// the same arguments (a step that crashed is run again), so each is idempotent.
#[async_trait]
pub trait RolloutPorts: Send + Sync + 'static {
    /// The release `id` of `workspace`.
    async fn release(
        &self,
        workspace: WorkspaceId,
        id: &str,
    ) -> Result<Option<ReleaseView>, OneError>;

    /// The resource `id`.
    async fn resource(&self, id: &str) -> Result<Option<ResourceView>, OneError>;

    /// The target `id` and the adapter of its kind; `None` when the target is gone.
    async fn target(
        &self,
        id: &str,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>)>, OneError>;

    /// The release that last went live for `resource`, and the target it went live on.
    async fn live(&self, resource: &str) -> Result<Option<(String, String)>, OneError>;

    /// Records where the rollout stands: its deployment row, the resource's status and, once
    /// it is `Running`, the resource's current release.
    async fn record(&self, rollout: &RolloutState, progress: &Progress) -> Result<(), OneError>;
}

/// What a rollout remembers between steps: ids and counters, never a workload or a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The release to roll out.
    pub release: String,
    /// The deployment row of this rollout.
    pub deployment: String,
    /// How long to wait for readiness, in seconds.
    pub timeout_seconds: u64,
    /// The target, once resolved.
    #[serde(default)]
    pub target: Option<String>,
    /// The resource's generation when the rollout resolved it.
    #[serde(default)]
    pub generation: i64,
    /// The release that was live before, and the target it was live on.
    #[serde(default)]
    pub previous: Option<(String, String)>,
    /// The workload's subject on the target.
    #[serde(default)]
    pub subject: Option<Subject>,
    /// What the plan said, for the timeline.
    #[serde(default)]
    pub plan: Option<String>,
    /// When the wait for readiness began (Unix seconds).
    #[serde(default)]
    pub waiting_since: Option<i64>,
    /// Whether the release went live (after it there is nothing to undo).
    #[serde(default)]
    pub switched: bool,
    /// Why it failed, when a step said so.
    #[serde(default)]
    pub failure: Option<String>,
    /// A pipeline (spec 031 / H10) runs this rollout and owns its deployment row's status: the
    /// rollout then reports the resource's status and moves its current release only.
    #[serde(default)]
    pub in_pipeline: bool,
    /// How the release was delivered when the target handed it on and nothing observes it run
    /// (spec 028 decision 29, `merged <sha>`): it went live as `unknown`, not `ready`.
    #[serde(default)]
    pub delivered: Option<String>,
    /// A rolling restart of the release (spec 031 decision 8): every process carries
    /// [`RESTART_ENV`] with this value, so the target replaces its replicas.
    #[serde(default)]
    pub restart: Option<String>,
    /// Every process at this many replicas (`0`: a stop, spec 031 decision 8).
    #[serde(default)]
    pub scale_to: Option<u32>,
    /// The process that rolls out first (`deploy.rollout.gate`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// Whether the gate process is ready on the release, so the rest of it may follow.
    #[serde(default)]
    pub gate_ready: bool,
}

/// The variable a rolling restart sets on every process.
pub const RESTART_ENV: &str = "EVER_RESTART";

impl RolloutState {
    /// What the target is asked to run: the release, restarted or scaled when asked.
    #[must_use]
    pub fn desired(&self, workload: &Workload) -> Workload {
        let mut w = workload.clone();
        for p in &mut w.processes {
            if let Some(nonce) = &self.restart {
                p.env.retain(|e| e.name != RESTART_ENV);
                p.env.push(ever_one_deploy_api::workload::EnvVar {
                    name: RESTART_ENV.to_owned(),
                    value: Some(nonce.clone()),
                    secret_ref: None,
                    resource_ref: None,
                });
            }
            if let Some(n) = self.scale_to {
                p.replicas = n;
                p.autoscale = None;
            }
        }
        w
    }

    /// A rollout of `release` for `resource`, recorded as `deployment`.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        resource: &str,
        release: &str,
        deployment: &str,
        timeout: Duration,
    ) -> Self {
        Self {
            workspace,
            resource: resource.to_owned(),
            release: release.to_owned(),
            deployment: deployment.to_owned(),
            timeout_seconds: timeout.min(MAX_TIMEOUT).as_secs(),
            target: None,
            generation: 0,
            previous: None,
            subject: None,
            plan: None,
            waiting_since: None,
            switched: false,
            failure: None,
            in_pipeline: false,
            delivered: None,
            restart: None,
            scale_to: None,
            gate: None,
            gate_ready: false,
        }
    }

    /// The gate process this rollout still waits for: it names one, the release has it and other
    /// processes besides, and it rolls out a release (a restart or a scale has no gate). A release
    /// cut before the gate was named has no such process and rolls out at once.
    #[must_use]
    pub fn gating<'a>(&self, workload: &'a Workload) -> Option<&'a Process> {
        let gate = self.gate.as_deref()?;
        if self.gate_ready
            || self.restart.is_some()
            || self.scale_to.is_some()
            || workload.processes.len() < 2
        {
            return None;
        }
        workload.processes.iter().find(|p| p.name == gate)
    }

    /// The target the resource ran on before, when this rollout moves it to another.
    fn moved_from(&self) -> Option<&str> {
        let target = self.target.as_deref()?;
        self.previous
            .as_ref()
            .map(|(_, old)| old.as_str())
            .filter(|old| *old != target)
    }

    /// The release that ran on this rollout's own target before it.
    fn previous_here(&self) -> Option<&str> {
        let target = self.target.as_deref()?;
        self.previous
            .as_ref()
            .filter(|(_, old)| old == target)
            .map(|(release, _)| release.as_str())
    }

    /// How long a wait for readiness may last, in seconds.
    const fn timeout(&self) -> u64 {
        if self.timeout_seconds == 0 {
            DEFAULT_TIMEOUT.as_secs()
        } else {
            self.timeout_seconds
        }
    }

    /// How long the wait for readiness has lasted at `now` (Unix seconds).
    fn waited(&self, now: i64) -> u64 {
        u64::try_from(now.saturating_sub(self.waiting_since.unwrap_or(now))).unwrap_or(0)
    }
}

/// What the target runs while `gate` rolls out first: what ran there
/// before (`before`, the release that was live on this target) with the gate on the release's
/// definition, and the volumes the release adds. Without anything before (a first deploy, a
/// move), the gate alone with its own routes. Processes the release adds, changes or removes,
/// and its other routes, wait for the second wave.
#[must_use]
pub fn first_wave(release: &Workload, gate: &Process, before: Option<&Workload>) -> Workload {
    let mut wave = before.cloned().unwrap_or_else(|| Workload {
        processes: Vec::new(),
        routes: release
            .routes
            .iter()
            .filter(|r| r.process == gate.name)
            .cloned()
            .collect(),
        // The gate's layer-4 routes too (spec 027 / H06), as its HTTP routes.
        l4_routes: release
            .l4_routes
            .iter()
            .filter(|r| r.process == gate.name)
            .cloned()
            .collect(),
        volumes: Vec::new(),
        jobs: Vec::new(),
        depends_on: release.depends_on.clone(),
        render: release.render.clone(),
        // An operator's objects are one unit (spec 035 / H14 decision 11): they go with the
        // first wave, which a cluster target then applies whole.
        cluster_objects: release.cluster_objects.clone(),
        internal_host: None,
    });
    match wave.processes.iter_mut().find(|p| p.name == gate.name) {
        Some(p) => p.clone_from(gate),
        None => wave.processes.push(gate.clone()),
    }
    // Spec 026 / H05 decision 5: the release's host, for a process the wave runs.
    wave.internal_host = release
        .internal_host
        .clone()
        .filter(|h| wave.processes.iter().any(|p| p.name == h.process));
    for v in &release.volumes {
        if !wave.volumes.iter().any(|w| w.name == v.name) {
            wave.volumes.push(v.clone());
        }
    }
    wave
}

/// Whether the target runs `gate`'s definition (`hash`), every replica of it ready.
fn gate_is_ready(observed: &Observed, gate: &Process, hash: Option<&str>) -> bool {
    observed.process(&gate.name).is_some_and(|now| {
        now.spec_hash.as_deref() == hash && now.desired_replicas == gate.replicas && now.is_ready()
    })
}

/// The program.
#[derive(Clone)]
pub struct Rollout {
    ports: Arc<dyn RolloutPorts>,
}

impl std::fmt::Debug for Rollout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rollout").finish_non_exhaustive()
    }
}

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, WRITE)];

/// What a target's refusal means for a step.
pub(crate) enum Refusal {
    /// The target cannot be reached: wait, then run the same step again.
    Wait,
    /// It may pass: the engine retries with the same key.
    Retry(String),
    /// It never will.
    Never(String),
}

pub(crate) fn refusal(e: TargetError) -> Refusal {
    match e {
        TargetError::Unreachable(_) => Refusal::Wait,
        TargetError::Transient(why) => Refusal::Retry(why),
        other => Refusal::Never(OneError::from(other).to_string()),
    }
}

/// Ends the rollout as failed, keeping the reason for its deployment row.
#[allow(
    clippy::unnecessary_wraps,
    reason = "returned where a step's result is expected"
)]
fn fail(state: &mut RolloutState, why: impl Into<String>) -> StepResult {
    let why = why.into();
    state.failure = Some(why.clone());
    Ok(Flow::fail(why))
}

/// What a step does with a refusal: wait for an unreachable target, let the engine retry a
/// transient one, fail on the rest.
fn refused(cx: &StepCx<'_>, state: &mut RolloutState, refusal: Refusal) -> StepResult {
    match refusal {
        Refusal::Wait => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
        Refusal::Retry(why) => Err(StepError::transient(why)),
        Refusal::Never(why) => fail(state, why),
    }
}

impl Rollout {
    /// The program over `ports`.
    #[must_use]
    pub fn new(ports: Arc<dyn RolloutPorts>) -> Self {
        Self { ports }
    }

    async fn release_of(&self, state: &RolloutState) -> Result<Option<ReleaseView>, StepError> {
        Ok(self.ports.release(state.workspace, &state.release).await?)
    }

    /// The target and subject a resolved rollout works on.
    fn placed(state: &RolloutState) -> Result<(String, Subject), StepError> {
        match (&state.target, &state.subject) {
            (Some(target), Some(subject)) => Ok((target.clone(), subject.clone())),
            _ => Err(StepError::permanent(
                "the rollout has not resolved its target",
            )),
        }
    }

    async fn resolve(&self, state: &mut RolloutState) -> StepResult {
        let Some(release) = self.release_of(state).await? else {
            return fail(state, format!("the release `{}` is gone", state.release));
        };
        let resource = self
            .ports
            .resource(&state.resource)
            .await?
            .filter(|r| !r.deleted && r.workspace == state.workspace);
        let Some(resource) = resource else {
            return fail(state, "the resource is gone");
        };
        if release.resource != resource.id {
            return fail(state, "the release belongs to another resource");
        }
        let Some(target) = resource.target.clone() else {
            return fail(
                state,
                "the resource is not placed: give it a placement first",
            );
        };
        // The target must exist and have an adapter before anything is called deploying.
        if self.ports.target(&target).await?.is_none() {
            return fail(state, format!("the target `{target}` is gone"));
        }
        state.previous = self.ports.live(&resource.id).await?;
        state.subject = Some(resource.subject());
        state.target = Some(target);
        state.generation = resource.generation;
        self.ports.record(state, &Progress::Deploying).await?;
        Ok(Flow::next("plan"))
    }

    async fn observe(
        adapter: &dyn WorkloadTarget,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, Refusal> {
        adapter
            .observe(&TargetCx::new(), target, subject)
            .await
            .map_err(refusal)
    }

    /// The release and the adapter a step works with, or the failure when one is gone.
    async fn parts(
        &self,
        state: &RolloutState,
        target: &str,
    ) -> Result<Result<(ReleaseView, TargetRow, Arc<dyn WorkloadTarget>), String>, StepError> {
        let Some(release) = self.release_of(state).await? else {
            return Ok(Err(format!("the release `{}` is gone", state.release)));
        };
        let Some((row, adapter)) = self.ports.target(target).await? else {
            return Ok(Err(format!("the target `{target}` is gone")));
        };
        Ok(Ok((release, row, adapter)))
    }

    /// What the target is asked to run now: the first wave while a gate process rolls out,
    /// otherwise the release ([`RolloutState::desired`]).
    async fn wanted(
        &self,
        state: &RolloutState,
        release: &ReleaseView,
    ) -> Result<Workload, StepError> {
        let Some(gate) = state.gating(&release.workload) else {
            return Ok(state.desired(&release.workload));
        };
        let before = match state.previous_here() {
            Some(id) => self.ports.release(state.workspace, id).await?,
            None => None,
        };
        Ok(first_wave(
            &release.workload,
            gate,
            before.as_ref().map(|b| &b.workload),
        ))
    }

    async fn plan(&self, cx: &StepCx<'_>, state: &mut RolloutState) -> StepResult {
        let (target_id, subject) = Self::placed(state)?;
        let (release, target, adapter) = match self.parts(state, &target_id).await? {
            Ok(parts) => parts,
            Err(why) => return fail(state, why),
        };
        let wanted = self.wanted(state, &release).await?;
        let planned = async {
            let observed = Self::observe(adapter.as_ref(), &target, &subject).await?;
            adapter
                .plan(&TargetCx::new(), &target, &wanted, &observed)
                .await
                .map_err(refusal)
        }
        .await;
        match planned {
            Ok(plan) => {
                state.plan = Some(match state.gating(&release.workload) {
                    Some(gate) => format!("`{}` first: {}", gate.name, plan.summary()),
                    None => plan.summary(),
                });
                Ok(Flow::next("apply"))
            }
            Err(refusal) => refused(cx, state, refusal),
        }
    }

    async fn apply(&self, cx: &StepCx<'_>, state: &mut RolloutState) -> StepResult {
        let (target_id, subject) = Self::placed(state)?;
        let (release, target, adapter) = match self.parts(state, &target_id).await? {
            Ok(parts) => parts,
            Err(why) => return fail(state, why),
        };
        let key = IdempotencyKey::derived(&cx.idempotency_key());
        let wanted = self.wanted(state, &release).await?;
        let applied = async {
            let observed = Self::observe(adapter.as_ref(), &target, &subject).await?;
            let plan = adapter
                .plan(&TargetCx::new(), &target, &wanted, &observed)
                .await
                .map_err(refusal)?;
            // The release is named so a target that fetches its secrets itself (a node, spec
            // 025 / H04) can ask for them (changed later by H04).
            adapter
                .apply(
                    &TargetCx::new().with_release(state.release.clone()),
                    &target,
                    &plan,
                    key,
                )
                .await
                .map_err(refusal)
        }
        .await;
        match applied {
            Ok(_) => {
                state.waiting_since = Some(cx.now().unix_timestamp());
                Ok(Flow::next("wait_ready"))
            }
            Err(refusal) => refused(cx, state, refusal),
        }
    }

    async fn wait_ready(&self, cx: &StepCx<'_>, state: &mut RolloutState) -> StepResult {
        let (target_id, subject) = Self::placed(state)?;
        let (release, target, adapter) = match self.parts(state, &target_id).await? {
            Ok(parts) => parts,
            Err(why) => return fail(state, why),
        };
        let now = cx.now().unix_timestamp();
        // A target waiting for approval needs to distinguish this release from a previous
        // one of the same workload. Planning still reads what is live before this rollout.
        let expected = TargetCx::new().with_release(state.release.clone());
        let observed = match adapter
            .observe(&expected, &target, &subject)
            .await
            .map_err(refusal)
        {
            Ok(observed) => observed,
            // An unreachable target pauses the rollout: its readiness clock does not run.
            Err(Refusal::Wait) => {
                state.waiting_since = Some(now);
                return Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL));
            }
            Err(refusal) => return refused(cx, state, refusal),
        };
        if let Some(gate) = state.gating(&release.workload) {
            let gate = gate.clone();
            return self.wait_gate(cx, state, &release, &gate, &observed).await;
        }
        let desired = state.desired(&release.workload);
        if observed.converged(&desired) {
            return Ok(Flow::next("switch"));
        }
        // Handed on and merged, with nothing observing it run (spec 028 decision 29): delivered.
        if let Some(how) = observed.delivered(&desired) {
            state.delivered = Some(how);
            return Ok(Flow::next("switch"));
        }
        // Waiting for a person (a change request to merge, spec 028 decision 28): the readiness
        // clock starts once it is merged.
        if observed.proposed(&desired).is_some() {
            state.waiting_since = Some(now);
            return Ok(Flow::sleep(cx.now(), PROPOSAL_POLL));
        }
        // The target ended the rollout itself (spec 026 decision 16, changed later by H05): a
        // crash loop or a replica that cannot start fails it now, not at the timeout, and the
        // earlier definition keeps serving there.
        if let Some(why) = observed.failed(&desired) {
            return fail(state, why);
        }
        let timeout = state.timeout();
        if state.waited(now) >= timeout {
            let stuck: Vec<String> = observed
                .processes
                .iter()
                .filter(|p| !p.is_ready())
                .map(|p| {
                    format!(
                        "`{}` has {} of {} ready",
                        p.name, p.ready_replicas, p.desired_replicas
                    )
                })
                .collect();
            let what = if stuck.is_empty() {
                "the target does not run the release yet".to_owned()
            } else {
                stuck.join(", ")
            };
            return fail(state, format!("not ready after {timeout} s: {what}"));
        }
        Ok(Flow::sleep(cx.now(), POLL))
    }

    /// `wait_ready` while the gate process rolls out first: on to the second `apply` once it is
    /// ready on the release; the rollout fails when the target ends the gate's rollout or the
    /// gate is not ready in time.
    async fn wait_gate(
        &self,
        cx: &StepCx<'_>,
        state: &mut RolloutState,
        release: &ReleaseView,
        gate: &Process,
        observed: &Observed,
    ) -> StepResult {
        let now = cx.now().unix_timestamp();
        let alone = Workload {
            processes: vec![gate.clone()],
            routes: Vec::new(),
            l4_routes: Vec::new(),
            volumes: Vec::new(),
            jobs: Vec::new(),
            depends_on: Vec::new(),
            render: None,
            cluster_objects: Vec::new(),
            internal_host: None,
        };
        let hashes = alone.process_hashes();
        let wave = self.wanted(state, release).await?;
        // Handed on and merged with nothing observing it (spec 028 decision 29): that it was
        // delivered is all that can be known of the gate.
        if gate_is_ready(observed, gate, hashes.get(&gate.name).map(String::as_str))
            || observed.delivered(&wave).is_some()
        {
            state.gate_ready = true;
            return Ok(Flow::next("apply"));
        }
        if observed.proposed(&wave).is_some() {
            state.waiting_since = Some(now);
            return Ok(Flow::sleep(cx.now(), PROPOSAL_POLL));
        }
        if let Some(why) = observed.failed(&alone) {
            return fail(state, format!("the gate process failed: {why}"));
        }
        let timeout = state.timeout();
        if state.waited(now) >= timeout {
            let what = observed.process(&gate.name).map_or_else(
                || "the target does not run it yet".to_owned(),
                |p| format!("{} of {} ready", p.ready_replicas, p.desired_replicas),
            );
            return fail(
                state,
                format!(
                    "the gate process `{}` is not ready after {timeout} s: {what}",
                    gate.name
                ),
            );
        }
        Ok(Flow::sleep(cx.now(), POLL))
    }

    async fn switch(&self, state: &mut RolloutState) -> StepResult {
        self.ports
            .record(
                state,
                &Progress::Running {
                    generation: state.generation,
                },
            )
            .await?;
        state.switched = true;
        Ok(Flow::next("retire"))
    }

    /// A move's second half: the release is live on the new target, so the old one lets go.
    /// Returns a wait while the old target cannot be reached.
    async fn retire(
        &self,
        cx: &StepCx<'_>,
        state: &RolloutState,
    ) -> Result<Option<Flow>, StepError> {
        let (Some(old), Some(subject)) = (state.moved_from(), &state.subject) else {
            return Ok(None);
        };
        // A target that is gone has nothing left to remove.
        let Some((target, adapter)) = self.ports.target(old).await? else {
            return Ok(None);
        };
        let key = IdempotencyKey::derived(&cx.idempotency_key());
        match adapter
            .destroy(&TargetCx::new(), &target, subject, key)
            .await
            .map_err(refusal)
        {
            Ok(()) => Ok(None),
            Err(Refusal::Wait) => Ok(Some(Flow::sleep(cx.now(), UNREACHABLE_POLL))),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
            // The release is live; what the old target would not remove is said in the log, and
            // the rollout does not fail for it.
            Err(Refusal::Never(why)) => {
                tracing::warn!(deployment = %state.deployment, target = old, error = %why,
                    "deployments: the old target kept the workload after a move");
                Ok(None)
            }
        }
    }

    /// Asks the rollout's target to drop what it was handed and has not delivered (spec 028
    /// decision 28): `Ok(true)` when it did, so nothing is left to put back; `Err` with a wait
    /// while the target cannot be reached.
    async fn withdraw(
        &self,
        cx: &StepCx<'_>,
        state: &RolloutState,
        why: &str,
    ) -> Result<Result<bool, Flow>, StepError> {
        let (Some(target_id), Some(subject)) = (&state.target, &state.subject) else {
            return Ok(Ok(false));
        };
        let Some((target, adapter)) = self.ports.target(target_id).await? else {
            return Ok(Ok(false));
        };
        match adapter
            .withdraw(
                &TargetCx::new().with_release(state.release.clone()),
                &target,
                subject,
                why,
            )
            .await
            .map_err(refusal)
        {
            Ok(dropped) => Ok(Ok(dropped)),
            Err(Refusal::Wait) => Ok(Err(Flow::sleep(cx.now(), UNREACHABLE_POLL))),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
            // What the target would not drop is left to the undo, as before.
            Err(Refusal::Never(_)) => Ok(Ok(false)),
        }
    }

    /// Puts back what ran before the rollout touched its target: the previous release applied
    /// again when it ran on the same target, otherwise (a first deploy, a move) whatever the
    /// rollout started there is removed. The target the resource ran on before a move is never
    /// touched. Returns a wait while the target cannot be reached.
    async fn undo(&self, cx: &StepCx<'_>, state: &RolloutState) -> Result<Option<Flow>, StepError> {
        let (Some(target_id), Some(subject)) = (&state.target, &state.subject) else {
            // It never resolved: it touched nothing.
            return Ok(None);
        };
        let Some((target, adapter)) = self.ports.target(target_id).await? else {
            return Ok(None);
        };
        let key = IdempotencyKey::derived(&cx.idempotency_key());
        let previous = match state.previous_here() {
            Some(id) => self.ports.release(state.workspace, id).await?,
            None => None,
        };
        let undone = match previous {
            Some(previous) => {
                async {
                    let observed = Self::observe(adapter.as_ref(), &target, subject).await?;
                    let plan = adapter
                        .plan(&TargetCx::new(), &target, &previous.workload, &observed)
                        .await
                        .map_err(refusal)?;
                    adapter
                        .apply(
                            &TargetCx::new().with_release(previous.id.clone()),
                            &target,
                            &plan,
                            key,
                        )
                        .await
                        .map(|_| ())
                        .map_err(refusal)
                }
                .await
            }
            // A release that ran here and is gone (pruned) cannot be put back: leave the target.
            None if state.previous_here().is_some() => Ok(()),
            None => adapter
                .destroy(&TargetCx::new(), &target, subject, key)
                .await
                .map_err(refusal),
        };
        match undone {
            // What cannot be undone is left as it is; the deployment row says what happened.
            Ok(()) | Err(Refusal::Never(_)) => Ok(None),
            Err(Refusal::Wait) => Ok(Some(Flow::sleep(cx.now(), UNREACHABLE_POLL))),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
        }
    }
}

#[async_trait]
impl Program for Rollout {
    const KIND: &'static str = "deployments.rollout";
    type State = RolloutState;

    fn spec(&self) -> Spec {
        Spec {
            start: "resolve",
            group: Some("resource-lifecycle"),
            on_conflict: OnConflict::Queue,
            signals: SIGNALS,
            on_cancel: Some("canceled"),
            on_fail: Some("failed"),
            // Readiness has its own timeout; this bounds a rollout whose target never comes back.
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RolloutState) -> StepResult {
        match cx.label() {
            "resolve" => self.resolve(state).await,
            "plan" => self.plan(cx, state).await,
            "apply" => self.apply(cx, state).await,
            "wait_ready" => self.wait_ready(cx, state).await,
            "switch" => self.switch(state).await,
            "retire" => {
                if let Some(wait) = self.retire(cx, state).await? {
                    return Ok(wait);
                }
                Flow::done(&json!({
                    "deployment": state.deployment,
                    "release": state.release,
                    "target": state.target,
                    "delivered": state.delivered,
                    "gate": state.gate,
                }))
            }
            "canceled" => {
                if state.switched {
                    // Too late to cancel: the release is live. Finish the move it was part of.
                    if let Some(wait) = self.retire(cx, state).await? {
                        return Ok(wait);
                    }
                } else {
                    let why = format!(
                        "Canceled in Ever One: the rollout of {} ended before it went live; a \
                         later release supersedes this change.",
                        state.release
                    );
                    let withdrawn = match self.withdraw(cx, state, &why).await? {
                        Ok(withdrawn) => withdrawn,
                        Err(wait) => return Ok(wait),
                    };
                    if !withdrawn && let Some(wait) = self.undo(cx, state).await? {
                        return Ok(wait);
                    }
                    self.ports.record(state, &Progress::Canceled).await?;
                }
                Flow::done(&json!({ "deployment": state.deployment, "live": state.switched }))
            }
            "failed" => {
                // Until spec H10's rollback policy: what ran before is put back, so the target
                // does not finish on its own a release the platform calls failed. A first deploy
                // has nothing to go back to and is left as it is, for a person to look at.
                if !state.switched {
                    let why = state
                        .failure
                        .clone()
                        .unwrap_or_else(|| "the rollout did not finish".to_owned());
                    let withdrawn = match self
                        .withdraw(cx, state, &format!("The rollout failed in Ever One: {why}"))
                        .await?
                    {
                        Ok(withdrawn) => withdrawn,
                        Err(wait) => return Ok(wait),
                    };
                    if !withdrawn
                        && state.previous.is_some()
                        && let Some(wait) = self.undo(cx, state).await?
                    {
                        return Ok(wait);
                    }
                    self.ports.record(state, &Progress::Failed(why)).await?;
                }
                Flow::done(&json!({ "deployment": state.deployment, "live": state.switched }))
            }
            other => Err(StepError::permanent(format!(
                "deployments.rollout has no step `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_core::WorkspaceId;
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::{ResourceView, RolloutState, first_wave};

    /// A workload of `(process, image tag)`, a route to each process and the named volumes.
    fn workload(processes: &[(&str, u8)], volumes: &[&str]) -> Workload {
        let digest = |n: u8| format!("sha256:{}", format!("{n:02x}").repeat(32));
        serde_json::from_value(json!({
            "processes": processes.iter().map(|(name, n)| json!({
                "name": name,
                "image": { "registry": "registry.ever.test", "repository": "app", "digest": digest(*n) },
                "replicas": 1,
                "ports": [{ "name": "http", "port": 8080 }],
            })).collect::<Vec<_>>(),
            "routes": processes.iter().map(|(name, _)| json!({
                "name": name, "hosts": [format!("{name}.ever.test")], "process": name, "port": "http",
            })).collect::<Vec<_>>(),
            "volumes": volumes.iter().map(|v| json!({ "name": v, "size_mib": 64 })).collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn names(w: &Workload) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = w
            .processes
            .iter()
            .map(|p| (p.name.clone(), p.image.digest[7..9].to_owned()))
            .collect();
        out.sort();
        out
    }

    fn state(gate: Option<&str>) -> RolloutState {
        let mut s = RolloutState::new(
            WorkspaceId::new(),
            "res_1",
            "rel_2",
            "dpl_1",
            std::time::Duration::from_mins(10),
        );
        s.gate = gate.map(str::to_owned);
        s
    }

    #[test]
    fn the_first_wave_moves_the_gate_alone() {
        let before = workload(&[("migrate", 1), ("api", 1), ("old", 1)], &["data"]);
        let release = workload(
            &[("migrate", 2), ("api", 2), ("new", 2)],
            &["data", "cache"],
        );
        let gate = &release.processes[0];
        let wave = first_wave(&release, gate, Some(&before));
        // The gate on the release; the rest as it ran, a removed process still there and an
        // added one not yet.
        assert_eq!(
            names(&wave),
            [
                ("api".to_owned(), "01".to_owned()),
                ("migrate".to_owned(), "02".to_owned()),
                ("old".to_owned(), "01".to_owned()),
            ]
        );
        assert_eq!(wave.routes, before.routes);
        let volumes: Vec<&str> = wave.volumes.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            volumes,
            ["data", "cache"],
            "the release's new volume is there"
        );
        assert!(wave.problems().is_empty(), "{:?}", wave.problems());

        // Nothing before (a first deploy, a move): the gate alone, with its own route.
        let wave = first_wave(&release, gate, None);
        assert_eq!(names(&wave), [("migrate".to_owned(), "02".to_owned())]);
        assert_eq!(wave.routes.len(), 1);
        assert_eq!(wave.routes[0].process, "migrate");
        assert!(wave.problems().is_empty(), "{:?}", wave.problems());
    }

    /// Spec 033 / H12: a per-ref instance's subject carries its ref's label (its hosts are
    /// `<resource>-<ref>-<project>`); a base resource's carries none.
    #[test]
    fn an_instances_subject_names_its_ref() {
        let view = |instance: Option<&str>| ResourceView {
            id: "res_1".into(),
            workspace: WorkspaceId::new(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            target: Some("tgt_1".into()),
            generation: 1,
            deleted: false,
            instance: instance.map(str::to_owned),
        };
        let subject = view(Some("pr-42")).subject();
        assert_eq!(subject.instance.as_deref(), Some("pr-42"));
        assert_eq!(subject.key(), "res_1@pr-42");
        assert_eq!(view(None).subject().instance, None);
        assert_eq!(view(None).subject().key(), "res_1");
    }

    #[test]
    fn only_a_release_with_the_gate_and_more_waits_for_it() {
        let release = workload(&[("migrate", 2), ("api", 2)], &[]);
        assert_eq!(
            state(Some("migrate"))
                .gating(&release)
                .map(|p| p.name.as_str()),
            Some("migrate")
        );
        assert!(state(None).gating(&release).is_none(), "no gate named");
        assert!(
            state(Some("worker")).gating(&release).is_none(),
            "a release cut before the gate was named"
        );
        let alone = workload(&[("migrate", 2)], &[]);
        assert!(
            state(Some("migrate")).gating(&alone).is_none(),
            "nothing else to hold"
        );
        let mut ready = state(Some("migrate"));
        ready.gate_ready = true;
        assert!(ready.gating(&release).is_none(), "the gate is ready");
        let mut restart = state(Some("migrate"));
        restart.restart = Some("dpl_1".to_owned());
        assert!(restart.gating(&release).is_none(), "a restart has no gate");
        let mut stop = state(Some("migrate"));
        stop.scale_to = Some(0);
        assert!(stop.gating(&release).is_none(), "a scale has no gate");
    }
}
