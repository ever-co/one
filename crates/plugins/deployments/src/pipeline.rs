//! `deployments.pipeline` (spec 031 / H10 decision 1): one deployment of one resource, from what
//! started it to the release running on its target.
//!
//! ```text
//! admit → source → build → release → artefacts → approve → [snapshot] → pre → rollout → post
//!   → verify → finish
//!   a refusal, a failed build, a failed command or rollout → failed
//!   a failed verification or `post` command, after the switch → rollback (decision 17)
//!   a person's cancel, at the next step boundary           → canceled
//! ```
//!
//! - **admit** asks the billing gate (a rollback or a restart always passes).
//! - **source** settles what is deployed: an existing release (a rollback, a restart), an image by
//!   digest (CI built it), a commit to build, the newest commit of the resource's source, or
//!   another environment's release (a promotion: its digests, this resource's configuration). A
//!   rollback with `keep_config` cuts a new release from the old digests (decision 18).
//! - **artefacts** (decision 22b) asks H30's checks about a new release: a block ends the
//!   deployment `error`, a warning goes to its notes.
//! - **approve** (decision 22) asks H23 what the deployment needs: a refusal ends it `rejected`
//!   before anyone is asked; otherwise it waits (`waiting_approval`) for the approvals it needs,
//!   never its requester's, until its timeout (72 h) ends it `canceled`; a rejection ends it
//!   `rejected` before any release command runs; a wait timer holds it after the last approval.
//! - **reuse** (a release deployed as it was) reads the rollout policy, and the release commands
//!   when the rollback asks to run them.
//! - **restore** (a rollback `with_data`) restores the pre-deploy snapshots of
//!   the deployment it rolls back from, each after a safety snapshot, before the target changes.
//! - **build** starts the build through the [`Builds`](ever_one_deploy_api::pipeline::Builds)
//!   slot and waits for its digests; a build that finds no watched change ends the deployment
//!   `skipped`.
//! - **release** cuts the immutable release: the resource's spec as it stands, the digests the
//!   build made, the resolved configuration (H09). Cut once per deployment, however often the
//!   step runs. A new release's images are then pulled onto the resource's target ahead of the
//!   rollout (spec 026 / H05 decision 19, changed later by H05), while the checks, approvals,
//!   snapshot and `pre` commands run; best effort, a failure is a note.
//! - **snapshot** (when `deploy.snapshot.before` asks) takes the pre-deploy
//!   snapshots through the [`Snapshots`](ever_one_deploy_api::pipeline::Snapshots) slot; none
//!   taken ends the deployment before the target is touched.
//! - **pre** runs the `pre` release commands one by one, each as a child
//!   [`ReleaseCommandProgram`] of the new release (decisions 12–14); a failing one ends the
//!   deployment `error` (`release_command_failed: <name>`) before any replica changes. `first`
//!   commands run only when the resource has no earlier `ready` deployment.
//! - **rollout** runs spec 024's `deployments.rollout` as a child and waits for it. A running
//!   rollout is never interrupted (decision 2): a newer deployment queues behind this pipeline.
//! - **post** runs the `post` commands; a failure with `on_failure: continue` goes to the row's
//!   notes, with `fail` it rolls back like a failed verification.
//! - **verify** (decision 16) watches the new release for `deploy.rollout.verify_seconds`: every
//!   2 s it reads the target, and fails on a crash loop, more than two restarts, or fewer ready
//!   replicas than desired for more than 15 s; the smoke checks run at the start and every 15 s,
//!   each must pass once and never fail twice in a row. A release the target only **delivered**
//!   (handed on and merged, with nothing observing it run: spec 028 decision 29) is not verified:
//!   there is nothing to watch, and 0 ready replicas would read as a failure.
//! - **rollback** (decision 17, when `auto_rollback` and an earlier release exist) rolls the
//!   release that served before out again as a child deployment (`trigger: auto-rollback`,
//!   `parent_id`; no build, no commands, no verification): the original ends `rolled_back`, its
//!   program's outcome saying why (`reason`; spec 033). An automatic rollback never starts
//!   another; when it fails the program waits for a person (`NeedsHuman`) and
//!   `deployment.rollback_failed` is emitted.
//! - **canceled** (decision 25) asks a running build to stop, and the release command or rollout
//!   that runs to stop (a stopped command is noted): a rollout stopped before its switch puts
//!   back what ran before. Once the new release is live (a cancel after the switch, in `post` or
//!   `verify`), the release that served before is rolled out again as in **rollback**, and the
//!   deployment still ends `canceled`.
//! - **finish** writes the resource's release pointer and the deployment's `ready` in one
//!   transaction; a delivered release's deployment ends `unknown` instead, with its `ready_at` and
//!   how it was delivered, and says no `succeeded`.
//!
//! Rollbacks and restarts run no commands, take no snapshot and are not verified.
//! The rollout's time limit is `deploy.rollout.timeout_seconds`.
//!
//! The program reaches the platform through [`PipelinePorts`], so the steps run on the engine's
//! harness with in-memory ports, the fake target and the fake builder.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    ApprovalRequirement, ArtefactVerdict, BuildInput, BuildOrder, BuildState, Builder,
    DeployOptions, DeploySource, DeployTrigger, Lifecycle,
};
use ever_one_programs::{
    CANCEL, Child, ChildOptions, Flow, MaintenanceWindow, OnConflict, Program, ProgramId,
    SignalSpec, Spec, Status, StepCx, StepError, StepResult,
};
use ever_one_resources_api::deploy::{
    CommandPhase, CommandWhen, DeployPolicy, OnFailure, ReleaseCommand, RolloutPolicy, SmokeCheck,
    SnapshotPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::release_command::{CommandState, ReleaseCommandProgram, failure_of};
use crate::rollout::{DEFAULT_TIMEOUT, MAX_TIMEOUT, Rollout, RolloutState};

/// How often the verification window reads the target.
pub const VERIFY_POLL: Duration = Duration::from_secs(2);
/// How often the smoke checks run.
pub const SMOKE_EVERY: i64 = 15;
/// How long a process may have fewer ready replicas than desired before verification fails.
pub const NOT_READY_LIMIT: i64 = 15;
/// The restarts a verification tolerates.
pub const RESTART_LIMIT: u32 = 2;

/// How the resource's processes stand on its target, for the verification window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Health {
    /// A process is in a crash loop.
    pub crash_loop: bool,
    /// Restarts so far, over every process.
    pub restarts: u32,
    /// Every process has its desired replicas ready.
    pub ready: bool,
}

/// What a smoke check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmokeResult {
    /// It answered as expected.
    Passed,
    /// It did not, in words for a person.
    Failed(String),
    /// It could not run here (a target that cannot call a process), in words for a person.
    Skipped(String),
}

/// The verification window's progress (decision 16).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyState {
    /// When it began (Unix seconds).
    pub started_at: i64,
    /// The restarts counted when it began.
    #[serde(default)]
    pub restarts_at_start: Option<u32>,
    /// Since when fewer replicas than desired are ready.
    #[serde(default)]
    pub not_ready_since: Option<i64>,
    /// When the smoke checks last ran.
    #[serde(default)]
    pub smoked_at: Option<i64>,
    /// Per check: whether it passed once.
    #[serde(default)]
    pub passed: Vec<bool>,
    /// Per check: its failures in a row.
    #[serde(default)]
    pub fails_in_a_row: Vec<u32>,
    /// Per check: whether it could not run.
    #[serde(default)]
    pub skipped: Vec<bool>,
}

/// The permission that cancels a pipeline.
pub const WRITE: &str = "deployments:write";
/// How often a running build is asked where it stands.
pub const BUILD_POLL: Duration = Duration::from_secs(5);

/// A resource, as the pipeline needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineResource {
    /// `res_<ULID>`.
    pub id: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Whether it is deleted.
    pub deleted: bool,
    /// Whether it is placed on a target.
    pub placed: bool,
    /// Whether its spec names a source to build (H08) rather than an image by digest.
    pub builds_from_source: bool,
}

/// Where a pipeline stands, for its deployment row (decision 3's statuses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// An automatic deployment waits in `admit` for its environment's deploy window (decision 11):
    /// `queued`, with the reason "window opens at …".
    Held {
        /// When the earliest window opens (RFC 3339).
        opens_at: String,
    },
    /// The window opened: the held deployment goes on (its reason is cleared).
    Admitted,
    /// Building the images.
    Building {
        /// The build's id.
        build: String,
    },
    /// Cutting the release.
    Releasing,
    /// Taking the pre-deploy snapshots (`releasing`).
    Snapshot,
    /// Restoring the snapshots a rollback `with_data` goes back to (`releasing`).
    Restore,
    /// Waiting for its approvals (decision 22).
    WaitingApproval,
    /// Refused by its approval policy or an approver, and why (decision 22).
    Rejected(String),
    /// Running a release command: a `pre` one while `releasing`, a `post` one while `deploying`.
    Command {
        /// `pre` or `post`.
        phase: CommandPhase,
        /// The command's name.
        name: String,
    },
    /// The release is rolling out (recorded before the rollout program starts: the step's
    /// transaction holds the plugin's connection from then on).
    Deploying {
        /// The release.
        release: String,
    },
    /// The build found no change the resource watches.
    Skipped,
    /// It failed, in words for a person.
    Failed(String),
    /// A person canceled it.
    Canceled,
    /// It was rolled back automatically after the switch (decision 17), and why.
    RolledBack(String),
}

/// What the pipeline needs of the rest of the platform. Every method may be called again with
/// the same arguments (a step that crashed is run again), so each is idempotent.
#[async_trait]
pub trait PipelinePorts: Send + Sync + 'static {
    /// The resource `id`.
    async fn resource(&self, id: &str) -> Result<Option<PipelineResource>, OneError>;

    /// The billing gate for `trigger` in `workspace`: `Err` refuses the deployment.
    async fn admit(&self, workspace: WorkspaceId, trigger: DeployTrigger) -> Result<(), OneError>;

    /// The deploy windows of the resource's environment (decision 11; empty: always open).
    async fn windows(&self, resource: &str) -> Result<Vec<MaintenanceWindow>, OneError>;

    /// The newest commit of the resource's source, when it has one (H08).
    async fn head(&self, resource: &str) -> Result<Option<String>, OneError>;

    /// The builder; `None` when no builder is installed.
    fn builder(&self) -> Option<Arc<dyn Builder>>;

    /// Whether `release` is a release of `resource` in `workspace`.
    async fn is_release_of(
        &self,
        workspace: WorkspaceId,
        resource: &str,
        release: &str,
    ) -> Result<bool, OneError>;

    /// Cuts the deployment's release from the resource's spec as it stands, the images the build
    /// made and the resolved configuration. Cut once per deployment: called again, it answers
    /// the release it cut.
    async fn cut(&self, state: &PipelineState) -> Result<String, OneError>;

    /// Records where the pipeline stands on its deployment row: `false` when the row has ended
    /// under it (a newer pipeline superseded it, or a person canceled it), and the pipeline stops.
    async fn record(&self, state: &PipelineState, at: &Stage) -> Result<bool, OneError>;

    /// The end: the resource's release pointer and the deployment's `ready`, in one transaction.
    async fn finish(&self, state: &PipelineState, release: &str) -> Result<(), OneError>;

    /// The resource's deploy block as its spec states it (release commands, snapshot).
    async fn policy(&self, resource: &str) -> Result<DeployPolicy, OneError>;

    /// Whether `resource` has a deployment other than `deployment` that went live (`ready`, or
    /// delivered).
    async fn deployed_before(&self, resource: &str, deployment: &str) -> Result<bool, OneError>;

    /// Takes the pre-deploy snapshots `policy` asks for; their ids. Taken once per deployment.
    async fn snapshot(
        &self,
        state: &PipelineState,
        policy: SnapshotPolicy,
    ) -> Result<Vec<String>, OneError>;

    /// Adds a note to the deployment row.
    async fn note(&self, state: &PipelineState, note: &str) -> Result<(), OneError>;

    /// Pulls the new release's images onto the resource's target ahead of its rollout (spec 026
    /// / H05 decision 19): the target starts the pulls and answers. Best effort: an error is
    /// noted and the rollout pulls as before. Nothing by default.
    async fn prepull(&self, state: &PipelineState) -> Result<(), OneError> {
        let _ = state;
        Ok(())
    }

    /// The release the resource ran before this deployment (its last `ready` one).
    async fn live_release(&self, resource: &str) -> Result<Option<String>, OneError>;

    /// How the resource's processes stand on its target; `None` when it cannot be reached.
    async fn health(&self, state: &PipelineState) -> Result<Option<Health>, OneError>;

    /// Runs one smoke check against the new release.
    async fn smoke(
        &self,
        state: &PipelineState,
        check: &SmokeCheck,
    ) -> Result<SmokeResult, OneError>;

    /// The automatic rollback's deployment row (trigger `auto-rollback`, parent this one) for
    /// `release`; its id. Made once per deployment.
    async fn rollback_row(&self, state: &PipelineState, release: &str) -> Result<String, OneError>;

    /// Says that the automatic rollback failed (`deployment.rollback_failed`).
    async fn rollback_failed(&self, state: &PipelineState, why: &str) -> Result<(), OneError>;

    /// The image digests of `release` by process (`""` for a one-process workload).
    async fn release_images(
        &self,
        workspace: WorkspaceId,
        release: &str,
    ) -> Result<Option<BTreeMap<String, String>>, OneError>;

    /// Restores the pre-deploy snapshots of the deployment this rollback rolls back from; the
    /// safety snapshots taken first.
    async fn restore(&self, state: &PipelineState) -> Result<Vec<String>, OneError>;

    /// H30's verdict on the new release (a pass with no checker installed).
    async fn artefacts(&self, state: &PipelineState) -> Result<ArtefactVerdict, OneError>;

    /// What the deployment needs before it rolls out (none with no policy installed).
    async fn requirement(&self, state: &PipelineState) -> Result<ApprovalRequirement, OneError>;

    /// The decisions so far: approvals by others than the requester, and whether anyone
    /// rejected.
    async fn decisions(&self, state: &PipelineState) -> Result<(u32, bool), OneError>;

    /// Keeps what the approvals need on the deployment row, for the approve and reject actions.
    async fn awaiting(
        &self,
        state: &PipelineState,
        requirement: &ApprovalRequirement,
    ) -> Result<(), OneError>;
}

/// The signal an approval sends (permission `deployments:approve`).
pub const APPROVE: &str = "approve";
/// The signal a rejection sends.
pub const REJECT: &str = "reject";
/// How long a deployment waits for its approvals unless the policy says otherwise (Q-H10-6).
pub const APPROVAL_TIMEOUT: Duration = Duration::from_hours(72);

/// How far a cancel has gone (decision 25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Canceling {
    /// The build was asked to stop.
    Begun,
    /// The running command or rollout was asked to stop too (or a running rollback waited for).
    Stopping,
    /// The release that served before is rolled out again.
    RollingBack,
}

/// The approvals a deployment waits for (decision 22).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalState {
    /// How many it needs.
    pub needed: u8,
    /// When it gives up (Unix seconds).
    pub deadline: i64,
    /// The wait after the last needed approval.
    #[serde(default)]
    pub wait_minutes: Option<u32>,
    /// When the needed approvals were in.
    #[serde(default)]
    pub approved_at: Option<i64>,
}

/// What a pipeline remembers between steps: ids and choices, never a workload or a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The deployment row.
    pub deployment: String,
    /// What started it.
    pub trigger: DeployTrigger,
    /// What to deploy.
    pub source: DeploySource,
    /// How.
    #[serde(default)]
    pub options: DeployOptions,
    /// Internal controller digest of a private order saved with this pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) private_order: Option<String>,
    /// The commit being deployed, once known.
    #[serde(default)]
    pub commit: Option<String>,
    /// The build, once started.
    #[serde(default)]
    pub build: Option<String>,
    /// Image digests by process (`""`: the resource's one image), from the build or the request.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// The release, once cut (or the existing one a rollback deploys).
    #[serde(default)]
    pub release: Option<String>,
    /// The rollout's program, once started.
    #[serde(default)]
    pub rollout: Option<String>,
    /// Why it failed, when a step said so.
    #[serde(default)]
    pub failure: Option<String>,
    /// Whether `admit` held it for a deploy window.
    #[serde(default)]
    pub held: bool,
    /// The release commands, as the spec stated them when the release was cut.
    #[serde(default)]
    pub commands: Vec<ReleaseCommand>,
    /// The pre-deploy snapshot, when the spec asks for one.
    #[serde(default)]
    pub snapshot: Option<SnapshotPolicy>,
    /// Whether this is the resource's first deployment to end `ready` (`first` commands).
    #[serde(default)]
    pub first: bool,
    /// The commands that ran, by name.
    #[serde(default)]
    pub ran: Vec<String>,
    /// The command running now: its program and name.
    #[serde(default)]
    pub running: Option<(String, String)>,
    /// The snapshots taken.
    #[serde(default)]
    pub snapshots: Vec<String>,
    /// The rollout policy, as the spec stated it when the release was cut.
    #[serde(default)]
    pub rollout_policy: Option<RolloutPolicy>,
    /// The release that served before the switch.
    #[serde(default)]
    pub previous: Option<String>,
    /// The verification window, once begun.
    #[serde(default)]
    pub verify: Option<VerifyState>,
    /// Why it is rolled back, once it is.
    #[serde(default)]
    pub rollback_reason: Option<String>,
    /// The automatic rollback: its program and deployment.
    #[serde(default)]
    pub rolling_back: Option<(String, String)>,
    /// The approvals it waits for, once asked.
    #[serde(default)]
    pub approval: Option<ApprovalState>,
    /// How far a cancel has gone, once one came.
    #[serde(default)]
    pub canceling: Option<Canceling>,
    /// How the target delivered the release when it handed it on and nothing observes it run
    /// (spec 028 decision 29, `merged <sha>`): the release is live but unverified.
    #[serde(default)]
    pub delivered: Option<String>,
}

impl PipelineState {
    /// A pipeline of `deployment` for `resource`.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        resource: &str,
        deployment: &str,
        trigger: DeployTrigger,
        source: DeploySource,
        options: DeployOptions,
    ) -> Self {
        Self {
            workspace,
            resource: resource.to_owned(),
            deployment: deployment.to_owned(),
            trigger,
            source,
            options,
            private_order: None,
            commit: None,
            build: None,
            images: BTreeMap::new(),
            release: None,
            rollout: None,
            failure: None,
            held: false,
            commands: Vec::new(),
            snapshot: None,
            first: false,
            ran: Vec::new(),
            running: None,
            snapshots: Vec::new(),
            rollout_policy: None,
            previous: None,
            verify: None,
            rollback_reason: None,
            rolling_back: None,
            approval: None,
            canceling: None,
            delivered: None,
        }
    }

    /// The rollout's time limit.
    #[must_use]
    pub fn rollout_timeout(&self) -> Duration {
        self.rollout_policy
            .as_ref()
            .map_or(DEFAULT_TIMEOUT, |p| {
                Duration::from_secs(u64::from(p.timeout_seconds))
            })
            .min(MAX_TIMEOUT)
    }
}

/// Whether `reference` names an image by digest: the deploy contract's, which previews share.
pub use ever_one_deploy_api::pipeline::is_digest;

/// The program.
#[derive(Clone)]
pub struct Pipeline {
    ports: Arc<dyn PipelinePorts>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline").finish_non_exhaustive()
    }
}

const SIGNALS: &[SignalSpec] = &[
    SignalSpec::new(CANCEL, WRITE),
    SignalSpec::new(APPROVE, APPROVER),
    SignalSpec::new(REJECT, APPROVER),
];

/// The permission that approves or rejects a deployment (decision 22).
pub const APPROVER: &str = "deployments:approve";

/// Ends the pipeline as failed, keeping the reason for its deployment row.
#[allow(
    clippy::unnecessary_wraps,
    reason = "returned where a step's result is expected"
)]
fn fail(state: &mut PipelineState, why: impl Into<String>) -> StepResult {
    let why = why.into();
    state.failure = Some(why.clone());
    Ok(Flow::fail(why))
}

/// Whether a rollout child left its release live: one stopped before its switch says
/// `live: false`.
fn went_live(child: &Child) -> bool {
    child
        .outcome
        .as_ref()
        .and_then(|o| o.get("live"))
        .is_none_or(|l| l.as_bool() != Some(false))
}

/// How a rollout child delivered its release, when its target handed it on and nothing observes
/// it run (its outcome's `delivered`).
fn delivered_by(child: &Child) -> Option<String> {
    child
        .outcome
        .as_ref()
        .and_then(|o| o.get("delivered"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Ends a pipeline whose row ended under it: a newer pipeline superseded it (decision 9).
fn ended(state: &PipelineState) -> StepResult {
    Flow::done(&json!({ "deployment": state.deployment, "superseded": true }))
}

/// A port's refusal that will not pass on a retry ends the pipeline; the rest the engine retries.
fn refused(state: &mut PipelineState, error: OneError) -> StepResult {
    if error.is_retryable() {
        Err(StepError::transient(error))
    } else {
        fail(state, error.to_string())
    }
}

impl Pipeline {
    /// The program over `ports`.
    #[must_use]
    pub fn new(ports: Arc<dyn PipelinePorts>) -> Self {
        Self { ports }
    }

    /// Whether an automatic deployment waits for a deploy window (decision 11): rollbacks and
    /// restarts are never held, and a deployment a person asked for was checked when it was
    /// asked (`outside_window`, audited). A deploy hook waits like an event.
    async fn window(
        &self,
        cx: &StepCx<'_>,
        state: &mut PipelineState,
    ) -> Result<Option<Flow>, StepError> {
        if !state.trigger.waits_for_a_window() {
            return Ok(None);
        }
        let windows = self.ports.windows(&state.resource).await?;
        let now = cx.now();
        if windows.is_empty() || windows.iter().any(|w| w.contains(now)) {
            if state.held {
                self.ports.record(state, &Stage::Admitted).await?;
                state.held = false;
            }
            return Ok(None);
        }
        let Some(first) = windows.into_iter().min_by_key(|w| w.next_open(now).start) else {
            return Ok(None);
        };
        let opens_at = first
            .next_open(now)
            .start
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        self.ports.record(state, &Stage::Held { opens_at }).await?;
        state.held = true;
        Ok(Some(Flow::window(first)))
    }

    async fn admit(&self, cx: &StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let resource = self
            .ports
            .resource(&state.resource)
            .await?
            .filter(|r| !r.deleted && r.workspace == state.workspace);
        let Some(resource) = resource else {
            return fail(state, "the resource is gone");
        };
        if !resource.placed {
            return fail(
                state,
                "not-placed: the resource has no placement; place it on a target first",
            );
        }
        if let Err(e) = self.ports.admit(state.workspace, state.trigger).await {
            return refused(state, e);
        }
        if let Some(wait) = self.window(cx, state).await? {
            return Ok(wait);
        }
        Ok(Flow::next("source"))
    }

    async fn source(&self, state: &mut PipelineState) -> StepResult {
        if state.private_order.is_some() {
            return Ok(Flow::next("release"));
        }
        match state.source.clone() {
            DeploySource::Release { id } => {
                if !self
                    .ports
                    .is_release_of(state.workspace, &state.resource, &id)
                    .await?
                {
                    return fail(state, format!("release `{id}` is not one of this resource"));
                }
                if state.options.rollback.keep_config {
                    // The old digests, the current configuration: a new release (decision 18).
                    let Some(images) = self.ports.release_images(state.workspace, &id).await?
                    else {
                        return fail(state, format!("the release `{id}` is gone"));
                    };
                    state.images = images;
                    return Ok(Flow::next("release"));
                }
                state.release = Some(id);
                Ok(Flow::next("reuse"))
            }
            DeploySource::Promoted { images, .. } => {
                // Another environment's digests with this resource's configuration (decision 19).
                state.images = images;
                Ok(Flow::next("release"))
            }
            DeploySource::Image { reference } => {
                if !is_digest(&reference) {
                    return fail(
                        state,
                        "image-not-a-digest: name the image by digest (`…@sha256:…`)",
                    );
                }
                state.images.insert(String::new(), reference);
                Ok(Flow::next("release"))
            }
            DeploySource::Commit { sha } => {
                state.commit = Some(sha);
                Ok(Flow::next("build"))
            }
            DeploySource::Head => {
                let builds = self
                    .ports
                    .resource(&state.resource)
                    .await?
                    .is_some_and(|r| r.builds_from_source);
                if !builds {
                    // The spec names its image by digest: the release is cut as it stands.
                    return Ok(Flow::next("release"));
                }
                match self.ports.head(&state.resource).await? {
                    Some(sha) => {
                        state.commit = Some(sha);
                        Ok(Flow::next("build"))
                    }
                    None => fail(state, "no-commit: the resource's source has no commit yet"),
                }
            }
            DeploySource::Upload { generation, .. } if generation > 0 => Ok(Flow::next("build")),
            DeploySource::Upload { .. } => {
                fail(state, "the upload needs a pinned resource generation")
            }
        }
    }

    async fn build(&self, cx: &StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let Some(builder) = self.ports.builder() else {
            return fail(
                state,
                "no-builder: this installation builds nothing; deploy an image by digest",
            );
        };
        let Some(build) = state.build.clone() else {
            let input = match &state.source {
                DeploySource::Upload { id, generation } => BuildInput::Upload {
                    id: id.clone(),
                    generation: *generation,
                },
                _ => match state.commit.clone() {
                    Some(commit) => BuildInput::Commit(commit),
                    None => return fail(state, "no commit to build"),
                },
            };
            let order = BuildOrder {
                workspace: state.workspace,
                resource: state.resource.clone(),
                input,
                deployment: state.deployment.clone(),
                force: state.options.force_rebuild,
                no_cache: state.options.no_cache,
                // The step's key: a crash after the start finds the same build again.
                key: cx.idempotency_key(),
            };
            let id = match builder.start(order).await {
                Ok(id) => id,
                Err(e) => return refused(state, e),
            };
            let recorded = self
                .ports
                .record(state, &Stage::Building { build: id.clone() })
                .await?;
            if !recorded {
                if let Err(e) = builder.cancel(&id).await {
                    tracing::warn!(deployment = %state.deployment, error = %e,
                        "deployments: the build of a superseded pipeline did not stop");
                }
                return ended(state);
            }
            state.build = Some(id);
            return Ok(Flow::sleep(cx.now(), BUILD_POLL));
        };
        match builder.state(&build).await? {
            BuildState::Running => Ok(Flow::sleep(cx.now(), BUILD_POLL)),
            BuildState::Built { images, .. } => {
                state.images = images;
                Ok(Flow::next("release"))
            }
            BuildState::Skipped => {
                self.ports.record(state, &Stage::Skipped).await?;
                Flow::done(&json!({ "deployment": state.deployment, "skipped": true }))
            }
            BuildState::Failed(why) => fail(state, format!("build-failed: {why}")),
        }
    }

    async fn release(&self, state: &mut PipelineState) -> StepResult {
        if !self.ports.record(state, &Stage::Releasing).await? {
            return ended(state);
        }
        match self.ports.cut(state).await {
            Ok(release) => state.release = Some(release),
            Err(e) => return refused(state, e),
        }
        if state.private_order.is_some() {
            // No ordinary pre-pull, release commands or snapshot jobs. The
            // private controller reconciles the signed package under approval.
            return Ok(Flow::next("artefacts"));
        }
        // What runs around the switch is read with the release (a rollback or a restart runs
        // none of it).
        let policy = match self.ports.policy(&state.resource).await {
            Ok(policy) => policy,
            Err(e) => return refused(state, e),
        };
        state.rollout_policy = Some(policy.rollout);
        let reuses = state.trigger.reuses_a_release();
        if !reuses || state.options.rollback.run_release_commands {
            state.first = !self
                .ports
                .deployed_before(&state.resource, &state.deployment)
                .await?;
            state.commands = policy.release_commands;
        }
        if !reuses {
            state.snapshot = policy.snapshot.wanted().then_some(policy.snapshot);
            // Spec 026 / H05 decision 19: the target pulls the images while the
            // checks, approvals, snapshot and `pre` commands run, so the rollout does not wait on
            // them. A release deployed again is in the target's keep set and pulls nothing.
            if let Err(e) = self.ports.prepull(state).await {
                self.ports
                    .note(state, &format!("the images were not pulled ahead: {e}"))
                    .await?;
            }
        }
        Ok(Flow::next("artefacts"))
    }

    /// What follows the checks and the approvals: the snapshot, a rollback's restore, or the
    /// `pre` commands.
    fn after_release(state: &PipelineState) -> &'static str {
        if state.snapshot.is_some() {
            "snapshot"
        } else if state.options.rollback.with_data && state.trigger.reuses_a_release() {
            "restore"
        } else {
            "pre"
        }
    }

    /// A release deployed as it was (a rollback, a restart): its rollout policy, and its
    /// commands when the rollback asks to run them (decision 18).
    async fn reuse(&self, state: &mut PipelineState) -> StepResult {
        let policy = match self.ports.policy(&state.resource).await {
            Ok(policy) => policy,
            Err(e) => return refused(state, e),
        };
        state.rollout_policy = Some(policy.rollout);
        if state.options.rollback.run_release_commands {
            state.first = !self
                .ports
                .deployed_before(&state.resource, &state.deployment)
                .await?;
            state.commands = policy.release_commands;
        }
        Ok(Flow::next("artefacts"))
    }

    /// H30's checks of a new release (decision 22b); a release deployed again is not checked.
    async fn artefacts(&self, state: &mut PipelineState) -> StepResult {
        if state.trigger.reuses_a_release() {
            return Ok(Flow::next("approve"));
        }
        match self.ports.artefacts(state).await {
            Ok(ArtefactVerdict::Pass) => Ok(Flow::next("approve")),
            Ok(ArtefactVerdict::Warn(findings)) => {
                for finding in findings.iter().take(20) {
                    self.ports
                        .note(state, &format!("artefact check: {finding}"))
                        .await?;
                }
                Ok(Flow::next("approve"))
            }
            Ok(ArtefactVerdict::Block(findings)) => {
                fail(state, format!("artefacts-blocked: {}", findings.join("; ")))
            }
            Err(e) => refused(state, e),
        }
    }

    /// The approvals (decision 22, 22a).
    async fn approve(&self, cx: &mut StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let now = cx.now().unix_timestamp();
        // Signals only wake the step; the decisions are rows.
        while cx.take(APPROVE) {}
        while cx.take(REJECT) {}
        if state.approval.is_none() {
            let requirement = self.ports.requirement(state).await?;
            if let Some(why) = requirement.deny.clone() {
                return self.rejected(state, why).await;
            }
            if requirement.approvals == 0 {
                return Ok(Flow::next(Self::after_release(state)));
            }
            let timeout = requirement.timeout.unwrap_or(APPROVAL_TIMEOUT);
            self.ports.awaiting(state, &requirement).await?;
            if !self.ports.record(state, &Stage::WaitingApproval).await? {
                return ended(state);
            }
            state.approval = Some(ApprovalState {
                needed: requirement.approvals,
                deadline: now + i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX / 2),
                wait_minutes: requirement.wait_minutes,
                approved_at: None,
            });
        }
        let Some(mut approval) = state.approval.clone() else {
            return Ok(Flow::next(Self::after_release(state)));
        };
        let (approvals, rejected) = self.ports.decisions(state).await?;
        if rejected {
            return self
                .rejected(state, "rejected by an approver".to_owned())
                .await;
        }
        if approvals >= u32::from(approval.needed) {
            let at = *approval.approved_at.get_or_insert(now);
            state.approval = Some(approval.clone());
            let ready_at = at + i64::from(approval.wait_minutes.unwrap_or(0)) * 60;
            if now < ready_at {
                return Ok(Flow::until(
                    cx.now() + time::Duration::seconds(ready_at - now),
                ));
            }
            return Ok(Flow::next(Self::after_release(state)));
        }
        if now >= approval.deadline {
            self.ports
                .note(state, "the approvals did not come in time")
                .await?;
            self.ports.record(state, &Stage::Canceled).await?;
            return Flow::done(&json!({ "deployment": state.deployment, "canceled": true }));
        }
        Ok(Flow::until(
            cx.now() + time::Duration::seconds(approval.deadline - now),
        ))
    }

    async fn rejected(&self, state: &mut PipelineState, why: String) -> StepResult {
        self.ports.record(state, &Stage::Rejected(why)).await?;
        Flow::done(&json!({ "deployment": state.deployment, "rejected": true }))
    }

    /// A rollback `with_data`: the data first, before the target changes.
    async fn restore(&self, state: &mut PipelineState) -> StepResult {
        if !self.ports.record(state, &Stage::Restore).await? {
            return ended(state);
        }
        match self.ports.restore(state).await {
            Ok(_) => Ok(Flow::next("pre")),
            Err(e) if e.is_retryable() => Err(StepError::transient(e)),
            Err(e) => fail(state, format!("restore-failed: {e}")),
        }
    }

    async fn snapshot(&self, state: &mut PipelineState) -> StepResult {
        let Some(policy) = state.snapshot else {
            return Ok(Flow::next("pre"));
        };
        if !self.ports.record(state, &Stage::Snapshot).await? {
            return ended(state);
        }
        match self.ports.snapshot(state, policy).await {
            Ok(ids) => {
                state.snapshots = ids;
                Ok(Flow::next("pre"))
            }
            Err(e) if e.is_retryable() => Err(StepError::transient(e)),
            // Nothing on the target has changed.
            Err(e) => fail(state, format!("snapshot-failed: {e}")),
        }
    }

    /// The `phase` commands, one child at a time; `then` when none is left.
    async fn commands(
        &self,
        cx: &mut StepCx<'_>,
        state: &mut PipelineState,
        phase: CommandPhase,
        then: &'static str,
    ) -> StepResult {
        if let Some((program, name)) = state.running.clone() {
            let children = cx.children().await?;
            let Some(child) = children.iter().find(|c| c.id.as_str() == program) else {
                return fail(
                    state,
                    format!("the release command `{name}`'s program is gone"),
                );
            };
            let failure = match child.status {
                Status::Running | Status::Waiting => return Ok(Flow::WaitChildren),
                Status::Succeeded => failure_of(&name, child.outcome.as_ref()),
                Status::Canceled => Some(format!("release_command_failed: {name} (canceled)")),
                Status::Failed => Some(format!(
                    "release_command_failed: {name} ({})",
                    child
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "it did not run".to_owned())
                )),
            };
            state.running = None;
            state.ran.push(name.clone());
            if let Some(why) = failure {
                let continues = phase == CommandPhase::Post
                    && state
                        .commands
                        .iter()
                        .any(|c| c.name == name && c.on_failure == OnFailure::Continue);
                if !continues {
                    return if phase == CommandPhase::Post {
                        Self::after_switch(state, why)
                    } else {
                        fail(state, why)
                    };
                }
                self.ports.note(state, &why).await?;
            }
        }
        let next = state
            .commands
            .iter()
            .find(|c| {
                c.phase == phase
                    && !state.ran.contains(&c.name)
                    && (c.when == CommandWhen::Every || state.first)
            })
            .cloned();
        let Some(command) = next else {
            return Ok(Flow::next(then));
        };
        let Some(release) = state.release.clone() else {
            return fail(state, "the pipeline has no release to run a command of");
        };
        // Recorded before the child starts: `start_child` takes this plugin's connection for the
        // step's transaction.
        if !self
            .ports
            .record(
                state,
                &Stage::Command {
                    phase,
                    name: command.name.clone(),
                },
            )
            .await?
        {
            return ended(state);
        }
        let name = command.name.clone();
        let child = CommandState::new(
            state.workspace,
            &state.resource,
            &state.deployment,
            &release,
            command,
        );
        let id = cx
            .start_child::<ReleaseCommandProgram>(
                Some(&state.resource),
                &child,
                ChildOptions {
                    handle_failure: true,
                },
            )
            .await?;
        state.running = Some((id.to_string(), name));
        Ok(Flow::WaitChildren)
    }

    async fn rollout(&self, cx: &mut StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let Some(release) = state.release.clone() else {
            return fail(state, "the pipeline has no release to roll out");
        };
        let Some(program) = state.rollout.clone() else {
            // The claim, before the rollout starts: once the row says `deploying`, no newer
            // pipeline supersedes this one. It comes first too because `start_child` begins the
            // step's transaction on this plugin's pool, which under per-plugin roles may hold a
            // single connection.
            if state.previous.is_none() {
                state.previous = self
                    .ports
                    .live_release(&state.resource)
                    .await?
                    .filter(|r| *r != release);
            }
            if !self
                .ports
                .record(
                    state,
                    &Stage::Deploying {
                        release: release.clone(),
                    },
                )
                .await?
            {
                return ended(state);
            }
            if let Some(order) = &state.private_order {
                let id = crate::private::bundle::start(cx, state, release, order).await?;
                state.rollout = Some(id);
                return Ok(Flow::WaitChildren);
            }
            let mut child = RolloutState::new(
                state.workspace,
                &state.resource,
                &release,
                &state.deployment,
                state.rollout_timeout(),
            );
            // The pipeline owns its deployment row's end (decision 3); the rollout reports the
            // resource's status and moves its current release.
            child.in_pipeline = true;
            // A release's gate process rolls out first. A restart, a stop or a
            // start moves the release that runs, and a rollback puts back one that ran: at once.
            if state.options.lifecycle.is_none() {
                child.gate = state.rollout_policy.as_ref().and_then(|p| p.gate.clone());
            }
            match state.options.lifecycle {
                Some(Lifecycle::Restart) => child.restart = Some(state.deployment.clone()),
                Some(Lifecycle::Stop) => child.scale_to = Some(0),
                Some(Lifecycle::Start) | None => {}
            }
            let id = cx
                .start_child::<Rollout>(
                    Some(&state.resource),
                    &child,
                    ChildOptions {
                        handle_failure: true,
                    },
                )
                .await?;
            state.rollout = Some(id.to_string());
            return Ok(Flow::WaitChildren);
        };
        let children = cx.children().await?;
        let Some(child) = children.iter().find(|c| c.id.as_str() == program) else {
            return fail(state, "the rollout's program is gone");
        };
        match child.status {
            Status::Succeeded if state.private_order.is_some() => {
                if crate::private::bundle::confirmed(child.outcome.as_ref(), state, &release) {
                    // Verification and the acknowledged switch live inside the
                    // private controller. Never fall through to a public probe.
                    Ok(Flow::next("finish"))
                } else {
                    fail(state, "private App has no confirmed live receipt")
                }
            }
            Status::Succeeded => {
                if went_live(child) {
                    state.delivered = delivered_by(child);
                    Ok(Flow::next("post"))
                } else {
                    fail(state, "the rollout did not go live")
                }
            }
            Status::Failed => fail(
                state,
                format!(
                    "rollout-failed: {}",
                    child
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "the release did not become ready".to_owned())
                ),
            ),
            Status::Canceled => fail(state, "the rollout was canceled"),
            Status::Running | Status::Waiting => Ok(Flow::WaitChildren),
        }
    }

    /// After the switch, a failure rolls back when the policy says so and an earlier release
    /// exists; otherwise the deployment ends `error` with the new release live.
    #[allow(
        clippy::unnecessary_wraps,
        reason = "returned where a step's result is expected"
    )]
    fn after_switch(state: &mut PipelineState, why: String) -> StepResult {
        let auto = state
            .rollout_policy
            .as_ref()
            .is_none_or(|p| p.auto_rollback);
        if auto && state.previous.is_some() && !state.trigger.reuses_a_release() {
            state.rollback_reason = Some(why);
            return Ok(Flow::next("rollback"));
        }
        let why = if state.previous.is_none() {
            format!("{why} (no earlier release to roll back to)")
        } else {
            why
        };
        fail(state, why)
    }

    async fn verify(&self, cx: &StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let policy = state.rollout_policy.clone().unwrap_or_default();
        // Delivered, nothing observes it run: nothing to verify, and no rollback on faith.
        if state.delivered.is_some()
            || state.trigger.reuses_a_release()
            || (policy.verify_seconds == 0 && policy.smoke.is_empty())
        {
            return Ok(Flow::next("finish"));
        }
        let now = cx.now().unix_timestamp();
        let checks = policy.smoke.len();
        let mut v = state.verify.take().unwrap_or_else(|| VerifyState {
            started_at: now,
            passed: vec![false; checks],
            fails_in_a_row: vec![0; checks],
            skipped: vec![false; checks],
            ..VerifyState::default()
        });
        let found = self.watch(state, &policy, &mut v, now).await;
        state.verify = Some(v.clone());
        if let Some(why) = found? {
            return Self::after_switch(state, format!("verification-failed: {why}"));
        }
        if now >= v.started_at + i64::from(policy.verify_seconds) {
            if let Some(i) = (0..checks).find(|&i| !v.passed[i] && !v.skipped[i]) {
                return Self::after_switch(
                    state,
                    format!(
                        "verification-failed: the smoke check `{}` never passed",
                        policy.smoke[i].path
                    ),
                );
            }
            return Ok(Flow::next("finish"));
        }
        Ok(Flow::sleep(cx.now(), VERIFY_POLL))
    }

    /// One look of the verification window: what failed, if anything.
    async fn watch(
        &self,
        state: &PipelineState,
        policy: &RolloutPolicy,
        v: &mut VerifyState,
        now: i64,
    ) -> Result<Option<String>, StepError> {
        // An unreachable target is looked at again; the window goes on.
        if let Some(health) = self.ports.health(state).await? {
            if health.crash_loop {
                return Ok(Some("a process is in a crash loop".into()));
            }
            let base = *v.restarts_at_start.get_or_insert(health.restarts);
            if health.restarts.saturating_sub(base) > RESTART_LIMIT {
                return Ok(Some(format!(
                    "processes restarted {} times",
                    health.restarts - base
                )));
            }
            if health.ready {
                v.not_ready_since = None;
            } else {
                let since = *v.not_ready_since.get_or_insert(now);
                if now - since > NOT_READY_LIMIT {
                    return Ok(Some(format!(
                        "fewer replicas than desired were ready for {} s",
                        now - since
                    )));
                }
            }
        }
        if !policy.smoke.is_empty() && v.smoked_at.is_none_or(|t| now - t >= SMOKE_EVERY) {
            v.smoked_at = Some(now);
            for (i, check) in policy.smoke.iter().enumerate() {
                match self.ports.smoke(state, check).await? {
                    SmokeResult::Passed => {
                        v.passed[i] = true;
                        v.fails_in_a_row[i] = 0;
                    }
                    SmokeResult::Failed(why) => {
                        v.fails_in_a_row[i] += 1;
                        if v.fails_in_a_row[i] >= 2 {
                            return Ok(Some(format!(
                                "the smoke check `{}` failed twice in a row: {why}",
                                check.path
                            )));
                        }
                    }
                    SmokeResult::Skipped(why) => {
                        if !v.skipped[i] {
                            v.skipped[i] = true;
                            self.ports.note(state, &why).await?;
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    async fn rollback(&self, cx: &mut StepCx<'_>, state: &mut PipelineState) -> StepResult {
        let reason = state
            .rollback_reason
            .clone()
            .unwrap_or_else(|| "the new release failed".to_owned());
        let Some(previous) = state.previous.clone() else {
            return fail(state, reason);
        };
        let Some((program, _)) = state.rolling_back.clone() else {
            // The row first: `start_child` takes this plugin's connection for the step's
            // transaction.
            let child_row = self.ports.rollback_row(state, &previous).await?;
            let child = RolloutState::new(
                state.workspace,
                &state.resource,
                &previous,
                &child_row,
                state.rollout_timeout(),
            );
            let id = cx
                .start_child::<Rollout>(
                    Some(&state.resource),
                    &child,
                    ChildOptions {
                        handle_failure: true,
                    },
                )
                .await?;
            state.rolling_back = Some((id.to_string(), child_row));
            return Ok(Flow::WaitChildren);
        };
        let children = cx.children().await?;
        let Some(child) = children.iter().find(|c| c.id.as_str() == program) else {
            return fail(state, "the automatic rollback's program is gone");
        };
        let live = went_live(child);
        match child.status {
            Status::Running | Status::Waiting => Ok(Flow::WaitChildren),
            Status::Succeeded if live => {
                let migrated: Vec<&str> = state
                    .commands
                    .iter()
                    .filter(|c| c.phase == CommandPhase::Pre && state.ran.contains(&c.name))
                    .map(|c| c.name.as_str())
                    .collect();
                if !migrated.is_empty() {
                    self.ports
                        .note(
                            state,
                            &format!(
                                "rolled back to {previous}; the pre-deploy commands it ran were \
                                 not reverted ({})",
                                migrated.join(", ")
                            ),
                        )
                        .await?;
                }
                self.ports
                    .record(state, &Stage::RolledBack(reason.clone()))
                    .await?;
                Flow::done(&json!({
                    "deployment": state.deployment,
                    "rolled_back": true,
                    "to": previous,
                    "reason": reason,
                }))
            }
            _ => {
                let why = format!(
                    "the automatic rollback to {previous} failed: {}",
                    child
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "it did not go live".to_owned())
                );
                self.ports.rollback_failed(state, &why).await?;
                self.ports.note(state, &why).await?;
                // An automatic rollback never starts another (decision 17): a person decides.
                Err(StepError::NeedsHuman(why))
            }
        }
    }

    async fn finish(&self, state: &mut PipelineState) -> StepResult {
        let Some(release) = state.release.clone() else {
            return fail(state, "the pipeline has no release");
        };
        self.ports.finish(state, &release).await?;
        Flow::done(&json!({
            "deployment": state.deployment,
            "release": release,
            "build": state.build,
        }))
    }

    /// A cancel (decision 25): the build, a running command or rollout stopped; the release that
    /// served before back when the new one went live.
    async fn canceled(&self, cx: &mut StepCx<'_>, state: &mut PipelineState) -> StepResult {
        if state.canceling.is_none() {
            state.canceling = Some(Canceling::Begun);
            if let (Some(build), Some(builder)) = (&state.build, self.ports.builder())
                && let Err(e) = builder.cancel(build).await
            {
                tracing::warn!(deployment = %state.deployment, error = %e,
                    "deployments: the build did not stop");
            }
        }
        let children = cx.children().await?;
        let running: Vec<ProgramId> = children
            .iter()
            .filter(|c| matches!(c.status, Status::Running | Status::Waiting))
            .map(|c| c.id.clone())
            .collect();
        if !running.is_empty() {
            if state.canceling == Some(Canceling::Begun) {
                state.canceling = Some(Canceling::Stopping);
                if let Some((program, name)) = &state.running
                    && running.iter().any(|r| r.as_str() == program)
                {
                    self.ports
                        .note(
                            state,
                            &format!("the release command `{name}` was stopped by a cancel"),
                        )
                        .await?;
                }
                // The signals last: they take this plugin's connection for the step's
                // transaction. An automatic rollback is never stopped; it is waited for.
                let rolling_back = state.rolling_back.as_ref().map(|(p, _)| p.as_str());
                for program in running.iter().filter(|r| Some(r.as_str()) != rolling_back) {
                    cx.signal(program, CANCEL).await?;
                }
            }
            return Ok(Flow::WaitChildren);
        }
        if let Some((program, _)) = &state.rolling_back {
            // A rollback this cancel started or waited for; one that had failed before it came
            // was reported by `rollback`.
            let back = children
                .iter()
                .find(|c| c.id.as_str() == program)
                .is_some_and(|c| c.status == Status::Succeeded && went_live(c));
            if !back && state.canceling != Some(Canceling::Begun) {
                let why = "the rollback after the cancel did not go live";
                self.ports.rollback_failed(state, why).await?;
                self.ports.note(state, why).await?;
            }
        } else if let Some(previous) = self.to_roll_back(state).await? {
            state.canceling = Some(Canceling::RollingBack);
            // The new release went live before the cancel reached it: the one before comes back.
            self.ports
                .note(
                    state,
                    &format!("canceled after the switch: rolled back to {previous}"),
                )
                .await?;
            let child_row = self.ports.rollback_row(state, &previous).await?;
            let child = RolloutState::new(
                state.workspace,
                &state.resource,
                &previous,
                &child_row,
                state.rollout_timeout(),
            );
            let id = cx
                .start_child::<Rollout>(
                    Some(&state.resource),
                    &child,
                    ChildOptions {
                        handle_failure: true,
                    },
                )
                .await?;
            state.rolling_back = Some((id.to_string(), child_row));
            return Ok(Flow::WaitChildren);
        }
        self.ports.record(state, &Stage::Canceled).await?;
        Flow::done(&json!({ "deployment": state.deployment, "canceled": true }))
    }

    /// The release to roll back to after a cancel: the one that served before, when the new
    /// release is live.
    async fn to_roll_back(&self, state: &PipelineState) -> Result<Option<String>, StepError> {
        if state.rollout.is_none() || state.trigger.reuses_a_release() {
            return Ok(None);
        }
        let (Some(previous), Some(release)) = (&state.previous, &state.release) else {
            return Ok(None);
        };
        let live = self.ports.live_release(&state.resource).await?;
        Ok((live.as_ref() == Some(release)).then(|| previous.clone()))
    }
}

#[async_trait]
impl Program for Pipeline {
    const KIND: &'static str = "deployments.pipeline";
    type State = PipelineState;

    fn spec(&self) -> Spec {
        Spec {
            start: "admit",
            group: Some("resource-deploy"),
            on_conflict: OnConflict::Queue,
            signals: SIGNALS,
            on_cancel: Some("canceled"),
            on_fail: Some("failed"),
            // A rollout of up to an hour and a verification of up to 30 minutes: past that
            // the program says `program.overdue`, once.
            deadline: Some(Duration::from_hours(2)),
            // No hard deadline: it counts from the start, through waits for people that
            // run longer than any fixed bound fits (approvals up to 30 days and a 24-hour wait
            // timer, a change request a person merges). Every wait has its own bound instead: the
            // approval's timeout, the build program's 6 hours, each release command's 2 hours,
            // the rollout's and the automatic rollback's 24 hours, a verification's 30 minutes.
            hard_deadline: None,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut PipelineState) -> StepResult {
        match cx.label() {
            "admit" => self.admit(cx, state).await,
            "source" => self.source(state).await,
            "build" => self.build(cx, state).await,
            "release" => self.release(state).await,
            "snapshot" => self.snapshot(state).await,
            "reuse" => self.reuse(state).await,
            "artefacts" => self.artefacts(state).await,
            "approve" => self.approve(cx, state).await,
            "restore" => self.restore(state).await,
            "pre" => self.commands(cx, state, CommandPhase::Pre, "rollout").await,
            "rollout" => self.rollout(cx, state).await,
            "post" => self.commands(cx, state, CommandPhase::Post, "verify").await,
            "verify" => self.verify(cx, state).await,
            "rollback" => self.rollback(cx, state).await,
            "finish" => self.finish(state).await,
            "canceled" => self.canceled(cx, state).await,
            "failed" => {
                let why = state
                    .failure
                    .clone()
                    .unwrap_or_else(|| "the deployment did not finish".to_owned());
                self.ports.record(state, &Stage::Failed(why)).await?;
                Flow::done(&json!({ "deployment": state.deployment, "failed": true }))
            }
            other => Err(StepError::permanent(format!(
                "deployments.pipeline has no step `{other}`"
            ))),
        }
    }
}
