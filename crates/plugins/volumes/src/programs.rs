//! The volume programs (spec 023's durable programs): what the `volumes.*` actions start, so a
//! request never acts on a target itself (spec 023 decision 10a).
//!
//! - **`volumes.snapshot`** (decision 25): one step, `take`, asks the volume's target
//!   for the snapshot the action named and records it ([`crate::snapshots::Snapshots::take_as`],
//!   so a step run again takes it once and never counts it twice). A target that cannot be
//!   reached is waited for; a refusal ends the program with the target's words and leaves no row.
//! - **`volumes.snapshot_delete`**: one step, `delete`, deletes the snapshot through the volume's
//!   target and forgets it. A target that cannot be reached is waited for; until it is, the
//!   snapshot is `deleting` and no longer counts against the limit.
//! - **`volumes.restore`** (decision 26): into the same volume. `stop` stops
//!   each consumer through H03's lifecycle and `stopped` waits until nothing mounts the volume;
//!   `snapshot` takes the automatic snapshot before the restore, of the volume at rest (never
//!   setting aside the one restored); `restore` checks once more and `replace` replaces the
//!   content through the target; `start` starts the consumers again. `start` is also the
//!   compensation of a failure or a cancel, except once the content was being replaced.
//! - **`volumes.reset`** (decision 27): a restore whose content is emptied rather than
//!   replaced, through the target's `wipe`: the same steps (the automatic snapshot before it is a
//!   `pre-reset` one) and the same compensation.
//!
//! All four run in the volume's `volume-lifecycle` group (plan §4): a snapshot or a deletion
//! queues behind what runs there; a restore or a reset refuses to start beside anything.
//!
//! The state holds ids only: never a key or a path.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_deploy_api::pipeline::{
    DeployOptions, DeployOrder, DeployRequests, DeploySource, DeployTrigger, Lifecycle,
};
use ever_one_deploy_api::volume_target::{
    Consistency, ConsumerMount, RestoreSpec, SnapshotKind, SnapshotLocation, SnapshotReason,
};
use ever_one_deploy_api::workload_target::{TargetCx, TargetError, TargetKind};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::placed::{Lookup, Placed, Through};
use crate::snapshots::{SnapshotRow, Snapshots};

/// How long an unreachable target is waited for between two tries.
pub const UNREACHABLE_POLL: Duration = Duration::from_secs(15);

/// The volume's exclusivity group (plan §4): one lifecycle program per volume at a time.
pub const LIFECYCLE: &str = "volume-lifecycle";

/// A step that copies a volume's files (a snapshot that archives, a restore): the longest a step
/// may run.
const COPY_BUDGET: Duration = ever_one_programs::MAX_STEP_BUDGET;

/// The longest a restore runs: the snapshot it reads is kept at least this long
/// ([`Snapshots::hold`]).
pub const RESTORE_DEADLINE: Duration = Duration::from_hours(24);

/// How long a restore waits for its consumers to be down before it fails (and starts them again).
pub const STOP_WAIT: Duration = Duration::from_mins(30);

/// How often a restore looks whether its consumers are down.
const STOP_POLL: Duration = Duration::from_secs(5);

/// What a snapshot program remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeState {
    /// The snapshot (`snap_…`), named when it was asked for.
    pub snapshot: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The `volume` resource (`res_…`).
    pub volume: String,
    /// Why (`manual` for a person's).
    pub reason: SnapshotReason,
    /// `crash` or `app`.
    pub consistency: Consistency,
    /// Who asked (an account), for the row.
    #[serde(default)]
    pub by: Option<String>,
}

/// What a snapshot deletion remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteState {
    /// The snapshot (`snap_…`).
    pub snapshot: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// Its volume (`res_…`).
    pub volume: String,
}

/// What a restore (or a reset) remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreState {
    /// The snapshot restored (`snap_…`); empty for a reset.
    pub snapshot: String,
    /// The automatic snapshot taken before it (`snap_…`), named when the restore was asked for.
    pub before: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The volume (`res_…`).
    pub volume: String,
    /// Who asked (an account), for the snapshot before it and the consumers' history.
    #[serde(default)]
    pub by: Option<String>,
    /// The consumers this restore stopped, in order: started again after it.
    #[serde(default)]
    pub stopped: Vec<Stopped>,
    /// When the consumers must be down by (Unix seconds), from the first stop.
    #[serde(default)]
    pub stop_by: Option<i64>,
    /// The content is being replaced: a failure from here leaves the consumers stopped.
    #[serde(default)]
    pub replacing: bool,
    /// A reset (decision 27): the content is emptied, not replaced by a snapshot's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

impl RestoreState {
    /// What it does to the volume, for its messages: `restore` or `reset`.
    const fn verb(&self) -> &'static str {
        if self.reset { "reset" } else { "restore" }
    }
}

/// A consumer a restore stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopped {
    /// The resource (`res_…`).
    pub resource: String,
    /// The release it ran, started again (`rel_…`).
    pub release: String,
    /// A per-ref instance's ref (H12), empty for a base resource.
    #[serde(default)]
    pub ref_key: String,
}

/// What a step does with a failure: an unreachable target is waited for, a passing failure is
/// tried again, anything else ends the program with its words.
fn failed(e: &OneError, target: Option<TargetError>, cx: &StepCx<'_>) -> StepResult {
    match target {
        Some(TargetError::Unreachable(_)) => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
        Some(TargetError::Transient(why)) => Err(StepError::transient(why)),
        _ if e.is_retryable() => Err(StepError::transient(e.to_string())),
        _ => Err(StepError::permanent(e.to_string())),
    }
}

/// What a step does with a target verb's failure: as [`failed`], a refusal's words after `what`.
pub(crate) fn refused(e: TargetError, what: &str, cx: &StepCx<'_>) -> StepResult {
    match e {
        TargetError::Unreachable(_) => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
        TargetError::Transient(why) => Err(StepError::transient(why)),
        other => Err(StepError::permanent(format!("{what}: {other}"))),
    }
}

/// A storage failure in a step: tried again when it may pass.
pub(crate) fn storage(e: &OneError) -> StepError {
    if e.is_retryable() {
        StepError::transient(e.to_string())
    } else {
        StepError::permanent(e.to_string())
    }
}

/// The volume's target, or how the step fails without it.
async fn placed(
    lookup: &Lookup,
    workspace: WorkspaceId,
    volume: &str,
) -> Result<Placed, StepError> {
    lookup
        .placed(Some(workspace), volume)
        .await
        .map_err(|e| storage(&e))
}

/// Takes the snapshot `state` names of `placed` through its target and records it with
/// `snapshots`: the row, or what the step answers instead (a wait, a retry, an end).
async fn take(
    snapshots: &Snapshots,
    placed: &Placed,
    state: &TakeState,
    cx: &StepCx<'_>,
) -> Result<SnapshotRow, StepResult> {
    let through = Through::new(placed);
    // The kind and place the target answers are recorded when it answers; until then the row
    // reads as the target's first kind, where the target keeps it.
    let first = placed
        .adapter
        .capabilities(&placed.row)
        .snapshots
        .first()
        .copied()
        .unwrap_or(SnapshotKind::Native);
    let location = if placed.row.kind == TargetKind::Kubernetes {
        SnapshotLocation::Cluster
    } else {
        SnapshotLocation::Node
    };
    snapshots
        .take_as(
            &state.snapshot,
            state.workspace,
            &placed.volume,
            state.reason,
            state.consistency,
            state.by.as_deref(),
            (first, location),
            &through,
        )
        .await
        .map_err(|e| failed(&e, through.failure(), cx))
}

/// The consumers a restore stopped, in a failure's words.
fn names(stopped: &[Stopped]) -> String {
    let names: Vec<String> = stopped
        .iter()
        .map(|s| format!("`{}`", s.resource))
        .collect();
    format!(
        "{} {}",
        names.join(", "),
        if names.len() == 1 { "stays" } else { "stay" }
    )
}

/// Who mounts `volume` still, in a refusal's words: each process once.
pub(crate) fn mounted_by(volume: &str, consumers: &[ConsumerMount]) -> String {
    let who: BTreeSet<String> = consumers
        .iter()
        .map(|c| format!("`{}` of `{}`", c.process, c.resource))
        .collect();
    format!(
        "`{volume}` is still mounted by {}",
        who.into_iter().collect::<Vec<_>>().join(", ")
    )
}

/// `volumes.snapshot`.
#[derive(Clone)]
pub struct Take {
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
}

impl std::fmt::Debug for Take {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Take").finish_non_exhaustive()
    }
}

impl Take {
    async fn take(&self, cx: &StepCx<'_>, state: &TakeState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        match take(&self.snapshots, &placed, state, cx).await {
            Ok(row) => Flow::done(&json!({
                "snapshot": row.snapshot.id,
                "volume": row.volume_id,
                "kind": row.snapshot.kind,
                "size_bytes": row.snapshot.size_bytes,
            })),
            Err(answer) => answer,
        }
    }
}

#[async_trait]
impl Program for Take {
    const KIND: &'static str = "volumes.snapshot";
    type State = TakeState;

    fn spec(&self) -> Spec {
        Spec {
            start: "take",
            group: Some(LIFECYCLE),
            on_conflict: OnConflict::Queue,
            label_budgets: &[("take", COPY_BUDGET)],
            // A node that stays away for a day: the snapshot is not taken (its row goes with the
            // next expiry pass).
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut TakeState) -> StepResult {
        match cx.label() {
            "take" => self.take(cx, state).await,
            other => Err(StepError::permanent(format!(
                "volumes.snapshot has no step `{other}`"
            ))),
        }
    }
}

/// `volumes.snapshot_delete`.
#[derive(Clone)]
pub struct Delete {
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
}

impl std::fmt::Debug for Delete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delete").finish_non_exhaustive()
    }
}

impl Delete {
    async fn delete(&self, cx: &StepCx<'_>, state: &DeleteState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        let through = Through::new(&placed);
        match self
            .snapshots
            .delete(state.workspace, &state.volume, &state.snapshot, &through)
            .await
        {
            Ok(deleted) => Flow::done(&json!({ "snapshot": state.snapshot, "deleted": deleted })),
            Err(e) => failed(&e, through.failure(), cx),
        }
    }
}

#[async_trait]
impl Program for Delete {
    const KIND: &'static str = "volumes.snapshot_delete";
    type State = DeleteState;

    fn spec(&self) -> Spec {
        Spec {
            start: "delete",
            group: Some(LIFECYCLE),
            on_conflict: OnConflict::Queue,
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut DeleteState) -> StepResult {
        match cx.label() {
            "delete" => self.delete(cx, state).await,
            other => Err(StepError::permanent(format!(
                "volumes.snapshot_delete has no step `{other}`"
            ))),
        }
    }
}

/// `volumes.restore`.
#[derive(Clone)]
pub struct Restore {
    pub(crate) lookup: Lookup,
    pub(crate) snapshots: Snapshots,
    pub(crate) deploys: DeployRequests,
}

impl std::fmt::Debug for Restore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restore").finish_non_exhaustive()
    }
}

/// Who mounts the volume now, or what the step answers instead (an unreachable target is waited
/// for).
async fn consumers(
    placed: &Placed,
    state: &RestoreState,
    cx: &StepCx<'_>,
) -> Result<Vec<ConsumerMount>, StepResult> {
    placed
        .adapter
        .inspect(&TargetCx::new(), &placed.row, &placed.volume)
        .await
        .map(|info| info.consumers)
        .map_err(|e| refused(e, &format!("`{}` could not be inspected", state.volume), cx))
}

impl Restore {
    /// Stops one consumer the restore has not stopped yet through H03's lifecycle (decision 8 of
    /// H10: its current release at 0 replicas), then comes back for the next; with none left,
    /// waits for them to be down. One per step, so each stop is remembered before the next is
    /// asked.
    async fn stop(&self, cx: &StepCx<'_>, state: &mut RestoreState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        let mounted = match consumers(&placed, state, cx).await {
            Ok(mounted) => mounted,
            Err(answer) => return answer,
        };
        let Some(resource) = mounted
            .iter()
            .map(|c| c.resource.as_str())
            .find(|r| !state.stopped.iter().any(|s| s.resource == *r))
        else {
            return Ok(Flow::next("stopped"));
        };
        let running = self
            .lookup
            .specs
            .get(resource)
            .await
            .map_err(|e| storage(&e))?
            .filter(|r| r.workspace == state.workspace && !r.deleted);
        let Some((release, ref_key)) =
            running.and_then(|r| r.current_release_id.map(|id| (id, r.ref_key)))
        else {
            return Err(StepError::permanent(format!(
                "`{}` is mounted by `{resource}`, which runs no release One can stop: stop it, \
                 {} the volume, then start it again",
                state.volume,
                state.verb()
            )));
        };
        let consumer = Stopped {
            resource: resource.to_owned(),
            release,
            ref_key,
        };
        self.lifecycle(cx, state, &consumer, Lifecycle::Stop)
            .await
            .map_err(|e| storage(&e))?;
        state.stopped.push(consumer);
        if state.stop_by.is_none() {
            state.stop_by = Some((cx.now() + STOP_WAIT).unix_timestamp());
        }
        Ok(Flow::next("stop"))
    }

    /// Waits until nothing mounts the volume: a consumer started since is stopped too; past
    /// [`STOP_WAIT`] the restore fails, and its consumers start again.
    async fn stopped(&self, cx: &StepCx<'_>, state: &RestoreState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        let mounted = match consumers(&placed, state, cx).await {
            Ok(mounted) => mounted,
            Err(answer) => return answer,
        };
        if mounted.is_empty() {
            return Ok(Flow::next("snapshot"));
        }
        if mounted
            .iter()
            .any(|c| !state.stopped.iter().any(|s| s.resource == c.resource))
        {
            return Ok(Flow::next("stop"));
        }
        if state
            .stop_by
            .is_some_and(|by| cx.now().unix_timestamp() >= by)
        {
            return Err(StepError::permanent(format!(
                "{} {} minutes after it was asked to stop",
                mounted_by(&state.volume, &mounted),
                STOP_WAIT.as_secs() / 60
            )));
        }
        Ok(Flow::sleep(cx.now(), STOP_POLL))
    }

    /// The automatic snapshot before the restore (decision 25), of the volume at rest, never
    /// setting aside the snapshot restored to make room.
    async fn snapshot(&self, cx: &StepCx<'_>, state: &RestoreState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        let before = TakeState {
            snapshot: state.before.clone(),
            workspace: state.workspace,
            volume: state.volume.clone(),
            reason: if state.reset {
                SnapshotReason::PreReset
            } else {
                SnapshotReason::PreRestore
            },
            consistency: Consistency::Crash,
            by: state.by.clone(),
        };
        match take(
            &self.snapshots.sparing(&state.snapshot),
            &placed,
            &before,
            cx,
        )
        .await
        {
            Ok(_) => Ok(Flow::next("restore")),
            Err(answer) => answer,
        }
    }

    /// What the restore needs once more before the content is touched: the snapshot still there,
    /// nothing mounting the volume (a consumer deployed meanwhile). From here a failure leaves
    /// the consumers stopped (`replacing`).
    async fn restore(&self, cx: &StepCx<'_>, state: &mut RestoreState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        if !state.reset {
            self.restorable(state).await?;
        }
        match consumers(&placed, state, cx).await {
            Ok(mounted) if mounted.is_empty() => {}
            Ok(mounted) => {
                return Err(StepError::permanent(format!(
                    "{}: it started while the {} ran",
                    mounted_by(&state.volume, &mounted),
                    state.verb()
                )));
            }
            Err(answer) => return answer,
        }
        state.replacing = true;
        Ok(Flow::next("replace"))
    }

    /// The snapshot's row, still available.
    async fn restorable(&self, state: &RestoreState) -> Result<SnapshotRow, StepError> {
        self.snapshots
            .list(state.workspace, &state.volume)
            .await
            .map_err(|e| storage(&e))?
            .into_iter()
            .find(|r| r.snapshot.id == state.snapshot && r.state == "available")
            .ok_or_else(|| {
                StepError::permanent(format!(
                    "`{}` has no snapshot `{}` to restore any more",
                    state.volume, state.snapshot
                ))
            })
    }

    /// Replaces the volume's content with the snapshot's, through its target; a reset empties it
    /// (the target's `wipe`).
    async fn replace(&self, cx: &StepCx<'_>, state: &mut RestoreState) -> StepResult {
        let placed = placed(&self.lookup, state.workspace, &state.volume).await?;
        if state.reset {
            return match placed
                .adapter
                .wipe(&TargetCx::new(), &placed.row, &placed.volume)
                .await
            {
                Ok(()) => {
                    state.replacing = false;
                    Ok(Flow::next("start"))
                }
                Err(e) => refused(e, &format!("`{}` was not emptied", state.volume), cx),
            };
        }
        let row = self.restorable(state).await?;
        let spec = RestoreSpec {
            snapshot: row.snapshot,
            into: None,
        };
        match placed
            .adapter
            .restore(&TargetCx::new(), &placed.row, &placed.volume, &spec)
            .await
        {
            Ok(()) => {
                state.replacing = false;
                Ok(Flow::next("start"))
            }
            Err(e) => refused(
                e,
                &format!(
                    "`{}` was not restored from `{}`",
                    state.volume, state.snapshot
                ),
                cx,
            ),
        }
    }

    /// Starts again every consumer the restore stopped (their release, as it ran), also when the
    /// restore fails or is canceled before the content is touched. Once the content was being
    /// replaced, a failure leaves them stopped: a half-replaced volume is not handed back to
    /// them.
    async fn start(&self, cx: &StepCx<'_>, state: &RestoreState) -> StepResult {
        // While the program ends: why, to keep in what it ends with when that has to say more.
        let ending = cx
            .ending()
            .map(|(_, why)| why.unwrap_or("it ended").to_owned());
        if let Some(why) = &ending
            && state.replacing
            && !state.stopped.is_empty()
        {
            return Ok(Flow::fail(if state.reset {
                format!(
                    "{why}; {} stopped: `{}` was being emptied, so reset it again (or restore it \
                     from `{}`) before starting them",
                    names(&state.stopped),
                    state.volume,
                    state.before
                )
            } else {
                format!(
                    "{why}; {} stopped: `{}` was being restored, so restore it again (or from \
                     `{}`) before starting them",
                    names(&state.stopped),
                    state.volume,
                    state.before
                )
            }));
        }
        let mut started = Vec::new();
        let mut not_started = Vec::new();
        for consumer in &state.stopped {
            match self.lifecycle(cx, state, consumer, Lifecycle::Start).await {
                Ok(()) => started.push(consumer.resource.clone()),
                Err(e) if e.is_retryable() => return Err(StepError::transient(e.to_string())),
                Err(e) => not_started.push((consumer.resource.clone(), e.to_string())),
            }
        }
        if let Some(why) = &ending
            && !not_started.is_empty()
        {
            return Ok(Flow::fail(format!(
                "{why}; {} could not be started again: {}",
                not_started
                    .iter()
                    .map(|(r, _)| format!("`{r}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                not_started
                    .iter()
                    .map(|(_, e)| e.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }
        let not_started: Vec<_> = not_started
            .into_iter()
            .map(|(resource, why)| json!({ "resource": resource, "why": why }))
            .collect();
        if state.reset {
            return Flow::done(&json!({
                "volume": state.volume,
                "reset": true,
                "before": state.before,
                "started": started,
                "not_started": not_started,
            }));
        }
        Flow::done(&json!({
            "volume": state.volume,
            "restored": state.snapshot,
            "before": state.before,
            "started": started,
            "not_started": not_started,
        }))
    }

    /// Asks H03 to stop or start `consumer`'s release, once per restore (the key). Its deployment
    /// says who asked for the restore and which restore it is, as a person's stop or start says
    /// who asked (`actor` and `action`, H03).
    async fn lifecycle(
        &self,
        cx: &StepCx<'_>,
        state: &RestoreState,
        consumer: &Stopped,
        action: Lifecycle,
    ) -> Result<(), OneError> {
        let actor = state
            .by
            .as_deref()
            .and_then(|a| a.parse::<AccountId>().ok());
        self.deploys
            .request(DeployOrder {
                workspace: state.workspace,
                resource: consumer.resource.clone(),
                trigger: DeployTrigger::Restart,
                trigger_detail: if state.reset {
                    json!({
                        "actor": actor,
                        "action": action.as_str(),
                        "program": cx.id().to_string(),
                        "volume": state.volume,
                        "reset": true,
                    })
                } else {
                    json!({
                        "actor": actor,
                        "action": action.as_str(),
                        "program": cx.id().to_string(),
                        "volume": state.volume,
                        "snapshot": state.snapshot,
                    })
                },
                source: DeploySource::Release {
                    id: consumer.release.clone(),
                },
                actor,
                options: DeployOptions {
                    preview_ref: (!consumer.ref_key.is_empty()).then(|| consumer.ref_key.clone()),
                    lifecycle: Some(action),
                    ..DeployOptions::default()
                },
                key: Some(format!(
                    "{}:{}:{}",
                    state.before,
                    action.as_str(),
                    consumer.resource
                )),
            })
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl Program for Restore {
    const KIND: &'static str = "volumes.restore";
    type State = RestoreState;

    fn spec(&self) -> Spec {
        Spec {
            start: "stop",
            group: Some(LIFECYCLE),
            on_conflict: OnConflict::Refuse,
            on_fail: Some("start"),
            on_cancel: Some("start"),
            label_budgets: &[("snapshot", COPY_BUDGET), ("replace", COPY_BUDGET)],
            hard_deadline: Some(RESTORE_DEADLINE),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RestoreState) -> StepResult {
        match cx.label() {
            // `check`: where a restore asked for before consumers were stopped begins (4h).
            "stop" | "check" => self.stop(cx, state).await,
            "stopped" => self.stopped(cx, state).await,
            "snapshot" => self.snapshot(cx, state).await,
            "restore" => self.restore(cx, state).await,
            "replace" => self.replace(cx, state).await,
            "start" => self.start(cx, state).await,
            other => Err(StepError::permanent(format!(
                "volumes.restore has no step `{other}`"
            ))),
        }
    }
}

/// `volumes.reset` (decision 27): [`Restore`]'s steps over a [`RestoreState`] whose
/// `reset` is set, so the content is emptied through the target's `wipe` and the automatic
/// snapshot before it is a `pre-reset` one.
pub struct Reset(pub Restore);

impl std::fmt::Debug for Reset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reset").finish_non_exhaustive()
    }
}

#[async_trait]
impl Program for Reset {
    const KIND: &'static str = "volumes.reset";
    type State = RestoreState;

    fn spec(&self) -> Spec {
        Program::spec(&self.0)
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RestoreState) -> StepResult {
        // A reset's state says so whatever started it.
        state.reset = true;
        Program::step(&self.0, cx, state).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(resource: &str, process: &str) -> ConsumerMount {
        ConsumerMount {
            resource: resource.to_owned(),
            process: process.to_owned(),
            path: "/data".to_owned(),
            read_only: false,
        }
    }

    #[test]
    fn a_mounted_volume_names_each_process_that_mounts_it_once() {
        let why = mounted_by(
            "res_v",
            &[
                mount("res_b", "web"),
                mount("res_a", "db"),
                mount("res_b", "web"),
            ],
        );
        assert_eq!(
            why,
            "`res_v` is still mounted by `db` of `res_a`, `web` of `res_b`"
        );
    }

    #[test]
    fn a_restore_started_before_its_consumers_were_stopped_reads_as_one_that_stopped_none() {
        let fresh = RestoreState {
            snapshot: "snap_a".to_owned(),
            before: "snap_b".to_owned(),
            workspace: WorkspaceId::new(),
            volume: "res_v".to_owned(),
            by: None,
            stopped: Vec::new(),
            stop_by: None,
            replacing: false,
            reset: false,
        };
        let mut asked = serde_json::to_value(&fresh).unwrap();
        assert!(
            asked.get("reset").is_none(),
            "a restore's state reads as before"
        );
        for key in ["stopped", "stop_by", "replacing"] {
            asked.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(
            serde_json::from_value::<RestoreState>(asked).unwrap(),
            fresh
        );
    }
}
