//! `jobs.run` (spec 040 decision 19): a one-off run on the target its resource runs on.
//!
//! ```text
//! start → wait → done
//!   cancel (a person's, or the program's) → stop → done
//!   a failed program (tries ran out, the hard deadline) → lost → done
//! ```
//!
//! - **start** asks the target to start the run, its key the run's id, so a step run twice starts
//!   it once. A target that cannot be reached is waited for; a refusal (no `jobs_one_off`, a
//!   process that does not run there, a bad request) ends the run `failed` with the target's
//!   words.
//! - **wait** reads the run's status every [`POLL`] until it ends, then records how (`succeeded`,
//!   `failed`, `timed_out`, `canceled`), its exit code, reason and the last lines of its output.
//!   A target that says nothing for [`GRACE`] past the run's deadline ends it `unknown`.
//! - **stop** (the program's cancel) asks the target to stop the run and records it `canceled`,
//!   or as it ended when it ended before the cancel reached it.
//! - **lost** (the program failed: a step's tries ran out, or its hard deadline passed) asks the
//!   target to stop the run, as far as it can be reached, and records it `failed` (never started)
//!   or `unknown`, so no run stays `pending` or `running` behind a program that ended.
//!
//! The state holds the run's id, where it runs and its deadline: never a variable or an input.

use std::sync::Arc;
use std::time::Duration;

use crate::{Deps, store};
use async_trait::async_trait;
use ever_one_core::{PendingEvent, WorkspaceId};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, RunHandle, RunRequest, RunState, RunStatus, Subject, TargetCx, TargetError,
    TargetRow, WorkloadTarget,
};
use ever_one_programs::{CANCEL, Flow, Program, SignalSpec, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// How often a running run is looked at.
pub const POLL: Duration = Duration::from_secs(2);
/// How long past its deadline a run's target may stay silent before the run reads `unknown`.
pub const GRACE: Duration = Duration::from_secs(300);
/// How long an unreachable target is waited for between two tries.
pub const UNREACHABLE_POLL: Duration = Duration::from_secs(15);

/// What a run remembers between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProgramState {
    /// The run (`jrn_…`): its row and its key on the target.
    pub run: String,
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The target it runs on.
    pub target: String,
    /// Its subject there.
    pub subject: Subject,
    /// The process whose image and configuration it uses.
    pub process: String,
    /// The command.
    pub command: Vec<String>,
    /// Seconds it may take.
    pub deadline_s: u32,
    /// CPU (thousandths of a core) and memory (MiB) for it; 0 is the process's.
    #[serde(default)]
    pub cpu_millis: u32,
    /// See [`RunProgramState::cpu_millis`].
    #[serde(default)]
    pub memory_mib: u32,
    /// The target's reference for it, once started.
    #[serde(default)]
    pub target_ref: Option<String>,
    /// When it started (Unix seconds), once it did.
    #[serde(default)]
    pub started_at: Option<i64>,
    /// Inside a ready replica of its process (spec 040 decision 16) instead of a container of
    /// its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exec: bool,
    /// The job it is a run now of (`jobs.trigger`): its own variables are read from its release
    /// when it starts, so no value is kept here (A-H19-14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// A host task's run (spec 040 decision 27): on the server itself, as this host user. Its
    /// end moves its job's failure count and sends its job events, as a scheduled run's does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_as: Option<String>,
}

/// The program.
#[derive(Clone)]
pub struct Run {
    deps: Deps,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run").finish_non_exhaustive()
    }
}

/// What a target's refusal means for the run.
enum Refusal {
    /// Wait and ask again.
    Wait,
    /// Try the step again.
    Retry(String),
    /// It will not happen: the run ends.
    Never(String),
}

fn refusal(e: TargetError) -> Refusal {
    match e {
        TargetError::Unreachable(_) => Refusal::Wait,
        TargetError::Transient(why) => Refusal::Retry(why),
        other => Refusal::Never(other.to_string()),
    }
}

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "jobs:run")];

impl Run {
    pub(crate) fn new(deps: Deps) -> Self {
        Self { deps }
    }

    /// The target `state` runs on and its adapter; `None` when the target is gone.
    async fn target(
        &self,
        state: &RunProgramState,
    ) -> Result<Option<(TargetRow, Arc<dyn WorkloadTarget>)>, StepError> {
        let Some(row) = self
            .deps
            .directory
            .resolve(&state.target)
            .await
            .map_err(|e| StepError::transient(e.to_string()))?
        else {
            return Ok(None);
        };
        Ok(self
            .deps
            .targets
            .get(row.kind)
            .map(|adapter| (row, adapter)))
    }

    fn handle(state: &RunProgramState) -> RunHandle {
        RunHandle {
            run_key: state.run.clone(),
            target_ref: state.target_ref.clone(),
        }
    }

    /// Records the end of the run and its event, in the step's transaction.
    async fn end(
        cx: &mut StepCx<'_>,
        state: &RunProgramState,
        end: &store::Ended<'_>,
    ) -> Result<(), StepError> {
        let tx = cx.tx().await?;
        if store::ended(tx, &state.run, end)
            .await
            .map_err(|e| StepError::transient(e.to_string()))?
        {
            let fields = store::event(tx, &state.run)
                .await
                .map_err(|e| StepError::transient(e.to_string()))?;
            // A host task is a job of its server: its runs move the count, as scheduled ones do.
            let job_events = if state.host_as.is_some() {
                crate::outcome::ended(tx, &state.run)
                    .await
                    .map_err(|e| StepError::transient(e.to_string()))?
            } else {
                Vec::new()
            };
            cx.emit(PendingEvent::new(
                store::topic(state.workspace),
                "job.run.ended",
                fields,
            ));
            for event in job_events {
                cx.emit(event);
            }
        }
        Ok(())
    }

    /// The plain variables of the job `job` as its release has them (a run now, `jobs.trigger`);
    /// none when its release or the job is gone.
    async fn job_env(&self, workspace: WorkspaceId, job: &str) -> Vec<(String, String)> {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT name, release_id FROM p_jobs.jobs WHERE id = $1 AND workspace_id = $2",
        )
        .bind(job)
        .bind(workspace.to_string())
        .fetch_optional(&self.deps.pool)
        .await
        .ok()
        .flatten();
        let Some((name, Some(release))) = row else {
            return Vec::new();
        };
        let Ok(Some(info)) = self.deps.catalog.release(workspace, &release).await else {
            return Vec::new();
        };
        info.workload
            .jobs
            .iter()
            .find(|j| j.name == name)
            .map(|j| {
                j.env_overrides
                    .iter()
                    .filter_map(|e| Some((e.name.clone(), e.value.clone()?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn start(&self, cx: &mut StepCx<'_>, state: &mut RunProgramState) -> StepResult {
        let Some((row, adapter)) = self.target(state).await? else {
            Self::end(
                cx,
                state,
                &store::Ended {
                    status: "failed",
                    exit_code: None,
                    reason: Some("start_error"),
                    error: Some("the target the resource runs on is gone"),
                    tail: None,
                    started_at_ms: None,
                },
            )
            .await?;
            return Flow::done(&json!({ "run": state.run, "status": "failed" }));
        };
        let mut request = match &state.host_as {
            Some(user) => RunRequest::new(state.command.clone()).on_host(user.clone()),
            None => RunRequest::new(state.command.clone()).in_process(state.process.clone()),
        }
        .with_deadline(state.deadline_s);
        if state.exec {
            request = request.in_replica();
        }
        if let Some(job) = &state.job {
            for (name, value) in self.job_env(state.workspace, job).await {
                request = request.with_env(name, value);
            }
        }
        if state.cpu_millis > 0 || state.memory_mib > 0 {
            request.resources = Some(ever_one_deploy_api::workload::ResourceLimits {
                cpu_millis: state.cpu_millis,
                memory_mib: state.memory_mib,
                ..Default::default()
            });
        }
        let key = IdempotencyKey::derived(&state.run);
        match adapter
            .run(&TargetCx::new(), &row, &state.subject, request, key)
            .await
            .map_err(refusal)
        {
            Ok(handle) => {
                state.target_ref.clone_from(&handle.target_ref);
                state.started_at = Some(cx.now().unix_timestamp());
                let tx = cx.tx().await?;
                if store::started(tx, &state.run, handle.target_ref.as_deref())
                    .await
                    .map_err(|e| StepError::transient(e.to_string()))?
                {
                    let fields = store::event(tx, &state.run)
                        .await
                        .map_err(|e| StepError::transient(e.to_string()))?;
                    cx.emit(PendingEvent::new(
                        store::topic(state.workspace),
                        "job.run.started",
                        fields,
                    ));
                }
                Ok(Flow::next("wait"))
            }
            Err(Refusal::Wait) => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
            Err(Refusal::Never(why)) => {
                Self::end(
                    cx,
                    state,
                    &store::Ended {
                        status: "failed",
                        exit_code: None,
                        reason: Some("start_error"),
                        error: Some(&why),
                        tail: None,
                        started_at_ms: None,
                    },
                )
                .await?;
                Flow::done(&json!({ "run": state.run, "status": "failed" }))
            }
        }
    }

    async fn wait(&self, cx: &mut StepCx<'_>, state: &RunProgramState) -> StepResult {
        let Some((row, adapter)) = self.target(state).await? else {
            Self::end(
                cx,
                state,
                &store::Ended {
                    status: "unknown",
                    exit_code: None,
                    reason: None,
                    error: Some("the target the run ran on is gone"),
                    tail: None,
                    started_at_ms: None,
                },
            )
            .await?;
            return Flow::done(&json!({ "run": state.run, "status": "unknown" }));
        };
        let status = match adapter
            .run_status(&TargetCx::new(), &row, &state.subject, &Self::handle(state))
            .await
            .map_err(refusal)
        {
            Ok(status) => status,
            Err(Refusal::Wait | Refusal::Retry(_)) => RunStatus::default(),
            Err(Refusal::Never(why)) => {
                Self::end(
                    cx,
                    state,
                    &store::Ended {
                        status: "unknown",
                        exit_code: None,
                        reason: None,
                        error: Some(&why),
                        tail: None,
                        started_at_ms: None,
                    },
                )
                .await?;
                return Flow::done(&json!({ "run": state.run, "status": "unknown" }));
            }
        };
        if status.state.ended() {
            let (name, reason) = ended_as(&status);
            Self::end(
                cx,
                state,
                &store::Ended {
                    status: name,
                    exit_code: status.exit_code,
                    reason: reason.as_deref(),
                    error: None,
                    tail: status.tail.as_deref(),
                    started_at_ms: status.started_at_ms,
                },
            )
            .await?;
            return Flow::done(&json!({ "run": state.run, "status": name }));
        }
        let limit =
            i64::from(state.deadline_s) + i64::try_from(GRACE.as_secs()).unwrap_or(i64::MAX);
        if state
            .started_at
            .is_some_and(|at| cx.now().unix_timestamp() - at > limit)
        {
            Self::end(
                cx,
                state,
                &store::Ended {
                    status: "unknown",
                    exit_code: None,
                    reason: None,
                    error: Some("the target did not report the run's end"),
                    tail: None,
                    started_at_ms: None,
                },
            )
            .await?;
            return Flow::done(&json!({ "run": state.run, "status": "unknown" }));
        }
        Ok(Flow::sleep(cx.now(), POLL))
    }

    async fn stop(&self, cx: &mut StepCx<'_>, state: &RunProgramState) -> StepResult {
        if let Some((row, adapter)) = self.target(state).await? {
            let key = IdempotencyKey::derived(&format!("{}:cancel", state.run));
            match adapter
                .run_cancel(
                    &TargetCx::new(),
                    &row,
                    &state.subject,
                    &Self::handle(state),
                    key,
                )
                .await
                .map_err(refusal)
            {
                Ok(()) | Err(Refusal::Never(_)) => {}
                Err(Refusal::Wait) => return Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
                Err(Refusal::Retry(why)) => return Err(StepError::transient(why)),
            }
            // A run that ended before the cancel reached it stays as it ended.
            if let Ok(status) = adapter
                .run_status(&TargetCx::new(), &row, &state.subject, &Self::handle(state))
                .await
                && status.state.ended()
            {
                let (name, reason) = ended_as(&status);
                Self::end(
                    cx,
                    state,
                    &store::Ended {
                        status: name,
                        exit_code: status.exit_code,
                        reason: reason.as_deref(),
                        error: None,
                        tail: status.tail.as_deref(),
                        started_at_ms: status.started_at_ms,
                    },
                )
                .await?;
                return Flow::done(&json!({ "run": state.run, "status": name }));
            }
        }
        Self::end(
            cx,
            state,
            &store::Ended {
                status: "canceled",
                exit_code: None,
                reason: Some("killed"),
                error: None,
                tail: None,
                started_at_ms: None,
            },
        )
        .await?;
        Flow::done(&json!({ "run": state.run, "status": "canceled" }))
    }

    async fn lost(&self, cx: &mut StepCx<'_>, state: &RunProgramState) -> StepResult {
        let why = format!(
            "the run's program failed: {}",
            cx.ending()
                .and_then(|(_, why)| why)
                .unwrap_or("no reason given")
        );
        // As far as the target can be reached: a run left going would hold no row that ends.
        if let Ok(Some((row, adapter))) = self.target(state).await {
            let key = IdempotencyKey::derived(&format!("{}:cancel", state.run));
            let _ = adapter
                .run_cancel(
                    &TargetCx::new(),
                    &row,
                    &state.subject,
                    &Self::handle(state),
                    key,
                )
                .await;
        }
        let (status, reason) = if state.started_at.is_some() {
            ("unknown", None)
        } else {
            ("failed", Some("start_error"))
        };
        Self::end(
            cx,
            state,
            &store::Ended {
                status,
                exit_code: None,
                reason,
                error: Some(&why),
                tail: None,
                started_at_ms: None,
            },
        )
        .await?;
        Flow::done(&json!({ "run": state.run, "status": status }))
    }
}

/// The run's status name and reason, as a row keeps them.
fn ended_as(status: &RunStatus) -> (&'static str, Option<String>) {
    let name = match status.state {
        RunState::Succeeded => "succeeded",
        RunState::TimedOut => "timed_out",
        RunState::Canceled => "canceled",
        RunState::Failed => "failed",
        _ => "unknown",
    };
    let reason = status
        .reason
        .and_then(|r| serde_json::to_value(r).ok())
        .and_then(|v| v.as_str().map(str::to_owned));
    (name, reason)
}

#[async_trait]
impl Program for Run {
    const KIND: &'static str = "jobs.run";
    type State = RunProgramState;

    fn spec(&self) -> Spec {
        Spec {
            start: "start",
            signals: SIGNALS,
            on_cancel: Some("stop"),
            on_fail: Some("lost"),
            // A day's run, its grace, and an unreachable target's wait.
            hard_deadline: Some(Duration::from_hours(26)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RunProgramState) -> StepResult {
        match cx.label() {
            "start" => self.start(cx, state).await,
            "wait" => self.wait(cx, state).await,
            "stop" => self.stop(cx, state).await,
            "lost" => self.lost(cx, state).await,
            other => Err(StepError::permanent(format!(
                "jobs.run has no step `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{RunReason, RunState, RunStatus};

    use super::ended_as;

    #[test]
    fn a_status_reads_as_a_row_keeps_it() {
        let status = |state, reason| RunStatus {
            state,
            reason,
            ..RunStatus::default()
        };
        assert_eq!(
            ended_as(&status(RunState::Succeeded, Some(RunReason::Completed))),
            ("succeeded", Some("completed".into()))
        );
        assert_eq!(
            ended_as(&status(RunState::TimedOut, Some(RunReason::Timeout))),
            ("timed_out", Some("timeout".into()))
        );
        assert_eq!(
            ended_as(&status(RunState::Failed, Some(RunReason::StartError))),
            ("failed", Some("start_error".into()))
        );
        assert_eq!(
            ended_as(&status(RunState::Unknown, None)),
            ("unknown", None)
        );
    }
}
