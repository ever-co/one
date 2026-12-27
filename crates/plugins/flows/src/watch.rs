//! The watch on a step's work that was still winding down when its attempt closed (spec 082 /
//! H61). A cancelled action's program, or any kind whose
//! `stopped` answers "not yet" after its cancel, keeps the run saying `work_may_still_run` only
//! while it winds down: a `flows.watch` program asks the kind, read-only, until its work has
//! stopped, then clears its part of the run's mark. Work that cannot be asked about any more (the
//! run, its version or its kind gone, a `stopped` that fails for good, the watch out of time)
//! leaves the run's mark for good, as before.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_programs::{Flow, Program, Spec, StartOptions, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::Deps;
use crate::env::RunEnv;
use crate::run::later;
use crate::runs::{self, RunRow};

/// The program's kind.
pub(crate) const KIND: &str = "flows.watch";
/// The first wait between two looks; each look waits twice as long as the one before, up to
/// [`LAST_LOOK`].
const FIRST_LOOK: Duration = Duration::from_secs(10);
/// The longest wait between two looks.
const LAST_LOOK: Duration = Duration::from_mins(10);

/// What a watch remembers: whose work, and the kind's handle on it (references only).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct WatchState {
    pub(crate) run: String,
    pub(crate) workflow: String,
    pub(crate) version: i32,
    pub(crate) step: String,
    pub(crate) handle: Value,
    #[serde(default)]
    pub(crate) looks: u32,
}

/// Starts watching `handle`, the work of `step` of `run`, in the caller's transaction: the run
/// says its work may still run until the watch sees it stop.
///
/// # Errors
/// Storage failures.
pub(crate) async fn start(
    deps: &Deps,
    conn: &mut PgConnection,
    run: &RunRow,
    step: &str,
    handle: Value,
) -> Result<(), OneError> {
    deps.starter
        .start::<WatchProgram>(
            conn,
            None,
            &WatchState {
                run: run.id.clone(),
                workflow: run.workflow.clone(),
                version: run.version,
                step: step.to_owned(),
                handle,
                looks: 0,
            },
            StartOptions {
                workspace: Some(run.workspace),
                created_by: None,
                on_conflict: None,
            },
        )
        .await?;
    runs::watch(conn, &run.id).await
}

/// The program.
#[derive(Clone)]
pub(crate) struct WatchProgram(pub(crate) Deps);

#[async_trait]
impl Program for WatchProgram {
    const KIND: &'static str = KIND;
    type State = WatchState;

    fn spec(&self) -> Spec {
        Spec {
            on_fail: Some("gave_up"),
            hard_deadline: Some(Duration::from_hours(24 * 8)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut WatchState) -> StepResult {
        match cx.label() {
            // The engine gave up (out of time or tries): the work may still run.
            "gave_up" => Self::unwatch(cx, state, true).await,
            _ => self.look(cx, state).await,
        }
    }
}

impl WatchProgram {
    /// Asks the step's kind whether its work has stopped.
    async fn look(&self, cx: &mut StepCx<'_>, state: &mut WatchState) -> StepResult {
        let now = cx.now();
        // The step asked a moment ago, when its attempt closed: the first look comes later.
        if state.looks == 0 {
            state.looks = 1;
            return Ok(Flow::until(later(now, FIRST_LOOK)));
        }
        let deps = &self.0;
        let run = runs::run_row(&deps.pool, &state.run)
            .await
            .map_err(StepError::transient)?;
        let version = match runs::version_row(&deps.pool, &state.workflow, state.version).await {
            Ok(version) => version,
            Err(e @ OneError::Upstream { .. }) => return Err(StepError::transient(e)),
            Err(_) => None,
        };
        let kind = version
            .as_ref()
            .and_then(|v| v.document.steps.get(&state.step))
            .and_then(|step| deps.steps.get(&step.kind));
        let (Some(run), Some(version), Some(kind)) = (run, version, kind) else {
            // Its run, version or kind is gone: nothing can ask about its work any more.
            return Self::unwatch(cx, state, true).await;
        };
        let env = RunEnv::new(deps.clone(), &run, &version, Some(state.step.clone()), now);
        let stopped = kind.stopped(&env, &state.handle).await;
        // Nothing the kind says while it is asked is kept.
        drop(env.take_logs());
        drop(env.take_events());
        match stopped {
            Ok(true) => Self::unwatch(cx, state, false).await,
            Ok(false) => {
                let wait = FIRST_LOOK
                    .saturating_mul(2_u32.saturating_pow(state.looks.min(16)))
                    .min(LAST_LOOK);
                state.looks = state.looks.saturating_add(1);
                Ok(Flow::until(later(now, wait)))
            }
            // The kind's words are not kept: they may quote what the step held.
            Err(fault) if fault.retryable() => Err(StepError::transient(
                "whether the step's work has stopped could not be asked now; asking again",
            )),
            Err(_) => Self::unwatch(cx, state, true).await,
        }
    }

    /// Ends the watch: its part of the run's mark goes, and the mark stays for good when the work
    /// may still run.
    async fn unwatch(cx: &mut StepCx<'_>, state: &WatchState, may_run: bool) -> StepResult {
        let conn = cx.tx().await?;
        runs::unwatch(conn, &state.run, may_run)
            .await
            .map_err(StepError::transient)?;
        Flow::done(&json!({ "stopped": !may_run }))
    }
}
