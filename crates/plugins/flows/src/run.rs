//! The run program `flows.run` (spec 082 / H61 plan §6): one durable program per run, one step per
//! phase of a workflow step, so a crash anywhere resumes at the phase that did not commit and the
//! idempotency key `wfr_…:<step>:<attempt>` makes a re-sent start the same start (A-H61-3).
//!
//! | Label | Does |
//! |---|---|
//! | `start` | load the pinned version; every kind registered (else the run fails `needs_plugin`); the saver may still do every step (else the run is `refused` and the workflow pauses `saver_lost_access`) |
//! | `next` | the ready set: a step is ready when an incoming edge fired and every incoming edge's source settled; one whose sources all settled without firing is `skipped`; the first ready step in topological order (ties by id), else `finish` |
//! | `call` | wait for a retry; resolve placeholders; start the kind (an `if` evaluates; `run_workflow` starts a child run; `approve` parks) |
//! | `poll` | look at a running step until it ends or its timeout passes |
//! | `settle` | record the outcome; a retryable failure with attempts left tries again after the back-off; otherwise fire the edges the outcome selects; a failure no edge handles ends the run |
//! | `finish` | `failed` when a step failed (`handled` when every failure had an edge, plan D3), else `succeeded` |
//! | `cancel` | cancel the running step's work, then the run ends `canceled` |
//! | `fail` | the engine ended the program failed (its hard deadline, a step out of tries, a step's permanent error): stop the running step's work, then the run ends `failed` with the reason |
//!
//! State holds references only; outputs and logs live in `p_flows.run_steps` and `run_logs`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_flow_api::doc::{Document, Step, When};
use ever_one_flow_api::placeholder::{self, MapScope};
use ever_one_flow_api::{Condition, Lookup, Polled, RunRef, Started, StepFault, StepInput, Target};
use ever_one_programs::{
    CANCEL, ChildOptions, Flow, Program, SignalSpec, Spec, Status, StepCx, StepError, StepResult,
    WAKE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::Deps;
use crate::env::{FilterCache, LogFilter, RunEnv, run_filter, write_logs};
use crate::reach::{self, Chooser};
use crate::runs::{self, RunRow, VersionRow};
use crate::watch;

/// The program's kind.
pub(crate) const KIND: &str = "flows.run";
/// How deep `run_workflow` may nest runs.
pub(crate) const MAX_DEPTH: u32 = 3;
/// How long after it starts a run's program is ended whatever it waits for.
pub(crate) const HARD_DEADLINE: Duration = Duration::from_hours(24 * 8);
/// The wait before a retry when a step names none.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(30);
/// How long an approval waits when its step names no timeout, from the approval step's own start.
/// A `run_workflow` step after it starts its child only within seven days of the run's start
/// ([`runs::REPLAY_WITHIN`]), so one answered late in its wait, more than seven days after the run
/// began, then a child run, fails with `replay_too_old`.
const APPROVAL_WAIT: Duration = Duration::from_hours(24 * 7);
/// How often a `run_workflow` step looks at its child run (the child also wakes it as it ends).
const CHILD_LOOK: Duration = Duration::from_mins(1);
/// How often a step that timed out is looked at while its cancelled work winds down.
const STOP_LOOK: Duration = Duration::from_secs(10);
/// How often, at most, a running step's saver is looked at again:
/// a look costs two to four tenancy queries, and a step polled every few seconds for days would
/// otherwise make one each poll.
const SAVER_LOOK: Duration = Duration::from_mins(1);

const SIGNALS: &[SignalSpec] = &[SignalSpec::new(CANCEL, "flows:run")];
/// A step's phases may take this long before the engine counts them stuck.
const BUDGETS: &[(&str, Duration)] = &[
    ("call", Duration::from_mins(2)),
    ("poll", Duration::from_mins(1)),
];

/// What the program's phases may take: their budgets, and how often one that fails for now is
/// tried. A harness test shortens them (`Fixture::short_steps`), so a start past its budget needs
/// no loaded machine.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StepLimits {
    pub(crate) budgets: &'static [(&'static str, Duration)],
    pub(crate) attempts: u32,
}

impl StepLimits {
    /// [`BUDGETS`], and the engine's attempts.
    pub(crate) const DEFAULT: Self = Self {
        budgets: BUDGETS,
        attempts: Spec::DEFAULT.max_attempts,
    };
}

fn ts(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// What a step's last phase decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Outcome {
    /// `succeeded`, `failed`, `true`, `false`.
    pub(crate) status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    #[serde(default)]
    pub(crate) retryable: bool,
}

impl Outcome {
    fn ok() -> Self {
        Self {
            status: "succeeded".into(),
            reason: None,
            retryable: false,
        }
    }

    fn branch(yes: bool) -> Self {
        Self {
            status: if yes { "true" } else { "false" }.into(),
            reason: None,
            retryable: false,
        }
    }

    fn failed(reason: impl Into<String>, retryable: bool) -> Self {
        Self {
            status: "failed".into(),
            reason: Some(reason.into()),
            retryable,
        }
    }

    fn from_fault(fault: &StepFault) -> Self {
        Self::failed(fault.to_string(), fault.retryable())
    }
}

/// The step being worked on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Current {
    pub(crate) step: String,
    pub(crate) attempt: u32,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub(crate) retry_at: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub(crate) started_at: Option<OffsetDateTime>,
    #[serde(default)]
    pub(crate) handle: Option<Value>,
    #[serde(default)]
    pub(crate) outcome: Option<Outcome>,
    /// The target with its placeholders filled (an id, never a value): what the attempt's log
    /// lines are redacted for, in `poll` as in `call`.
    #[serde(default)]
    pub(crate) on: Option<Target>,
    /// How long the attempt may take, from its filled-in `with`: a `wait` whose `for` an
    /// input gives lasts what the input says. Absent for a run started before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) timeout_ms: Option<u64>,
    /// The attempt timed out and its cancel went through; its work is winding down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stopping: bool,
    /// When the saver was last seen allowed to do this step: at `call`, then while it runs at most
    /// once every [`SAVER_LOOK`].
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub(crate) checked_at: Option<OffsetDateTime>,
}

/// `at` plus `by`, or the last date there is when that is later still: a duration filled in at
/// run time never overflows a date.
pub(crate) fn later(at: OffsetDateTime, by: Duration) -> OffsetDateTime {
    time::Duration::try_from(by)
        .ok()
        .and_then(|by| at.checked_add(by))
        .unwrap_or_else(|| time::PrimitiveDateTime::MAX.assume_utc())
}

/// What the program remembers between steps: references only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunState {
    pub(crate) run: String,
    pub(crate) workflow: String,
    pub(crate) version: i32,
    #[serde(default)]
    pub(crate) depth: u32,
    #[serde(default)]
    pub(crate) current: Option<Current>,
    /// Each settled step: `succeeded`, `failed`, `true`, `false`, `skipped`, `canceled`.
    #[serde(default)]
    pub(crate) settled: BTreeMap<String, String>,
    /// The edges that fired (indexes into the canonical document's edges).
    #[serde(default)]
    pub(crate) fired: BTreeSet<usize>,
    /// A step failed with no edge to handle it: the rest is skipped.
    #[serde(default)]
    pub(crate) unhandled: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub(crate) started_at: Option<OffsetDateTime>,
    /// Who chose this run's inputs, with the step kinds' permissions each held then: whoever
    /// started it, and for a child run the savers and starters above it. What a child run
    /// is given is checked against them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) choosers: Vec<Chooser>,
}

/// The program.
#[derive(Clone)]
pub(crate) struct RunProgram(pub(crate) Deps);

#[async_trait]
impl Program for RunProgram {
    const KIND: &'static str = KIND;
    type State = RunState;

    fn spec(&self) -> Spec {
        Spec {
            group: Some("workflow"),
            signals: SIGNALS,
            on_cancel: Some("cancel"),
            on_fail: Some("fail"),
            label_budgets: self.0.limits.budgets,
            max_attempts: self.0.limits.attempts,
            hard_deadline: Some(HARD_DEADLINE),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        match cx.label() {
            "start" => self.start(cx, state).await,
            "next" => self.next(cx, state).await,
            "call" => self.call(cx, state).await,
            "poll" => self.poll(cx, state).await,
            "settle" => self.settle(cx, state).await,
            "finish" => self.finish(cx, state).await,
            "cancel" => self.cancel(cx, state).await,
            "fail" => self.fail(cx, state).await,
            other => Err(StepError::permanent(format!("no step `{other}`"))),
        }
    }
}

fn step_error(e: OneError) -> StepError {
    match e {
        OneError::Upstream { .. } | OneError::Conflict(_) | OneError::TooMany(_) => {
            StepError::transient(e)
        }
        other => StepError::permanent(other),
    }
}

/// The steps in topological order, ties by id.
pub(crate) fn order(doc: &Document) -> Vec<String> {
    let mut incoming: BTreeMap<&str, usize> = doc.steps.keys().map(|k| (k.as_str(), 0)).collect();
    for edge in &doc.edges {
        if let Some(n) = incoming.get_mut(edge.to.as_str()) {
            *n += 1;
        }
    }
    let mut ready: BTreeSet<&str> = incoming
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut out = Vec::new();
    while let Some(here) = ready.iter().next().copied() {
        ready.remove(here);
        out.push(here.to_owned());
        for edge in doc.edges.iter().filter(|e| e.from == here) {
            if let Some(n) = incoming.get_mut(edge.to.as_str()) {
                *n -= 1;
                if *n == 0 {
                    ready.insert(edge.to.as_str());
                }
            }
        }
    }
    out
}

/// Whether an edge fires for a settled source.
fn fires(when: When, status: &str) -> bool {
    matches!(
        (when, status),
        (When::Success, "succeeded")
            | (When::Failure, "failed")
            | (When::Always, "succeeded" | "failed" | "true" | "false")
            | (When::True, "true")
            | (When::False, "false")
    )
}

/// The ready step, after marking every step that can no longer run `skipped`. `None`: nothing
/// is left to run.
pub(crate) fn ready(doc: &Document, state: &mut RunState) -> (Option<String>, Vec<String>) {
    let mut skipped = Vec::new();
    loop {
        let mut changed = false;
        let mut found = None;
        for step in order(doc) {
            if state.settled.contains_key(&step) {
                continue;
            }
            if state.unhandled {
                state.settled.insert(step.clone(), "skipped".into());
                skipped.push(step);
                changed = true;
                continue;
            }
            let incoming: Vec<(usize, &str)> = doc
                .edges
                .iter()
                .enumerate()
                .filter(|(_, e)| e.to == step)
                .map(|(i, e)| (i, e.from.as_str()))
                .collect();
            if incoming.is_empty() {
                found.get_or_insert(step);
                continue;
            }
            let all_settled = incoming
                .iter()
                .all(|(_, from)| state.settled.contains_key(*from));
            if !all_settled {
                continue;
            }
            if incoming.iter().any(|(i, _)| state.fired.contains(i)) {
                found.get_or_insert(step);
            } else {
                state.settled.insert(step.clone(), "skipped".into());
                skipped.push(step);
                changed = true;
            }
        }
        if found.is_some() || !changed {
            return (found, skipped);
        }
    }
}

impl RunProgram {
    fn deps(&self) -> &Deps {
        &self.0
    }

    async fn rows(&self, state: &RunState) -> Result<(RunRow, VersionRow), StepError> {
        let run = runs::run_row(&self.0.pool, &state.run)
            .await
            .map_err(step_error)?
            .ok_or_else(|| StepError::permanent(format!("run {} is gone", state.run)))?;
        let version = runs::version_row(&self.0.pool, &state.workflow, state.version)
            .await
            .map_err(step_error)?
            .ok_or_else(|| StepError::permanent(format!("version {} is gone", state.version)))?;
        Ok((run, version))
    }

    fn event(cx: &mut StepCx<'_>, run: &RunRow, kind: &str, data: Value) {
        let mut payload =
            json!({ "id": run.id, "workflow": run.workflow, "at": ts(cx.clock().now()) });
        if let (Value::Object(base), Value::Object(extra)) = (&mut payload, data) {
            base.extend(extra);
        }
        cx.emit(PendingEvent::new(
            crate::store::topic(run.workspace),
            kind,
            payload,
        ));
    }

    async fn start(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let (run, version) = self.rows(state).await?;
        let now = cx.clock().now();
        // A replay or a child run starts within seven days of the start of the oldest run above
        // it, or not at all: one still waiting its turn past that is refused, nothing run.
        if run.origin_at.is_some() && now - run.began() > runs::REPLAY_WITHIN {
            return self.refuse_old(cx, &run, now).await;
        }
        let doc = &version.document;
        let missing: Vec<String> = doc
            .steps
            .values()
            .filter(|s| self.deps().steps.get(&s.kind).is_none())
            .map(|s| {
                ever_one_flow_api::catalogue::step(&s.kind)
                    .map_or_else(|| s.kind.clone(), |p| p.owner.to_owned())
            })
            .collect();
        if !missing.is_empty() {
            let reason = format!("needs_plugin:{}", missing.join(","));
            let conn = cx.tx().await?;
            runs::set_run(conn, &run.id, "failed", Some(&reason), Some(now))
                .await
                .map_err(step_error)?;
            Self::event(
                cx,
                &run,
                "flows.run.failed",
                json!({ "status": "failed", "work_may_still_run": run.work_may_still_run() }),
            );
            self.wake_parent(cx, &run).await?;
            return Flow::done(&json!({ "status": "failed", "reason": reason }));
        }
        // The saver is still a member who signs in the way the team requires, with the API key it
        // saved with still working, whatever the steps need ...
        let principal = runs::principal(&run, &version, None);
        if let Some(reason) = self.saver_refused(&principal, &run, &version).await? {
            return self.refuse(cx, &run, &reason, now).await;
        }
        // ... and may still do every step (A-H61-6, run half).
        for (id, step) in &doc.steps {
            let Some(kind) = self.deps().steps.get(&step.kind) else {
                continue;
            };
            if kind.spec.permission.is_empty() {
                continue;
            }
            if let Err(e) = ever_one_core::Authorizer::authorize(
                &self.deps().tenancy,
                &principal,
                run.workspace,
                kind.spec.permission,
            )
            .await
            {
                if matches!(e, OneError::Upstream { .. }) {
                    return Err(StepError::transient(e));
                }
                let reason = format!(
                    "saver_lost_access: step `{id}` needs `{}`",
                    kind.spec.permission
                );
                return self.refuse(cx, &run, &reason, now).await;
            }
        }
        state.started_at.get_or_insert(now);
        let conn = cx.tx().await?;
        runs::set_running(conn, &run.id, now)
            .await
            .map_err(step_error)?;
        Self::event(
            cx,
            &run,
            "flows.run.started",
            json!({ "status": "running" }),
        );
        Ok(Flow::next("next"))
    }

    /// Why the saver can no longer run this version, whatever its steps need: not a member any
    /// more, a sign-in method the team now requires, or the API key it was saved with revoked or
    /// expired.
    async fn saver_refused(
        &self,
        principal: &ever_one_core::Principal,
        run: &RunRow,
        version: &VersionRow,
    ) -> Result<Option<String>, StepError> {
        Ok(self.saver_access(principal, run, version).await?.err())
    }

    /// What the saver may still do in the run's workspace as `principal` (`Ok`: its permissions,
    /// narrowed to the version's saved ones for a `Principal::Workflow`), or why it can no longer
    /// run this version at all (`Err`, as [`Self::saver_refused`] says it). Two tenancy queries for
    /// a base role (its membership, the team's sign-in requirement), one more for a custom role,
    /// one more when the version was saved with an API key.
    async fn saver_access(
        &self,
        principal: &ever_one_core::Principal,
        run: &RunRow,
        version: &VersionRow,
    ) -> Result<Result<std::collections::BTreeSet<String>, String>, StepError> {
        let granted = match self
            .0
            .tenancy
            .effective_permissions(principal, run.workspace)
            .await
        {
            Ok(Some(granted)) => granted,
            Ok(None) => {
                return Ok(Err(
                    "saver_lost_access: the saver is no longer a member of this workspace".into(),
                ));
            }
            Err(e @ OneError::Upstream { .. }) => return Err(StepError::transient(e)),
            Err(e) => return Ok(Err(format!("saver_lost_access: {e}"))),
        };
        if let Some(key) = version.saved_with_key.as_deref()
            && !self
                .0
                .tenancy
                .key_usable(key)
                .await
                .map_err(StepError::transient)?
        {
            return Ok(Err(
                "saver_lost_access: the API key this version was saved with was revoked or has expired; save it again".into(),
            ));
        }
        Ok(Ok(granted))
    }

    /// Why step `id` may not run now: the saver's checks ([`Self::saver_refused`]), then the
    /// step's permission as `Principal::Workflow`, read from the same permissions: for a workflow
    /// they are the saver's role's narrowed to the version's saved ones, after the same membership
    /// and sign-in checks, which is what [`ever_one_core::Authorizer::authorize`] decides, without
    /// reading them a second time.
    async fn step_refused(
        &self,
        run: &RunRow,
        version: &VersionRow,
        id: &str,
    ) -> Result<Option<String>, StepError> {
        let principal = runs::principal(run, version, Some(id.to_owned()));
        let granted = match self.saver_access(&principal, run, version).await? {
            Ok(granted) => granted,
            Err(reason) => return Ok(Some(reason)),
        };
        let Some(kind) = version
            .document
            .steps
            .get(id)
            .and_then(|step| self.0.steps.get(&step.kind))
        else {
            return Ok(None);
        };
        let permission = kind.spec.permission;
        if permission.is_empty() || granted.contains(permission) {
            return Ok(None);
        }
        Ok(Some(format!(
            "saver_lost_access: step `{id}` needs `{permission}`"
        )))
    }

    /// `text` (a step's error, a run's reason, a followed program's failure text, an error the
    /// engine keeps) as it may be stored and shown: through the run's filter (the
    /// workspace's secret values and those of every resource this run and the runs above it act
    /// on, so a value a parent handed down is hidden too). When the run's version (`doc`) no
    /// longer reads, its steps' targets cannot be filled: the filter knows the targets kept
    /// without it ([`Self::known_filter`]), so the reason that says so stays readable.
    async fn kept(
        &self,
        run: &RunRow,
        doc: Option<&Document>,
        state: &RunState,
        text: &str,
    ) -> String {
        match doc {
            Some(doc) => self.run_filter(run, doc, state, false).await.reason(text),
            None => self.known_filter(run, state).await.reason(text),
        }
    }

    /// The run's filter as far as it is known without its version: the workspace's values, the
    /// current attempt's filled-in target and every target of the runs above this one. Withheld
    /// when those cannot be read.
    async fn known_filter(&self, run: &RunRow, state: &RunState) -> std::sync::Arc<LogFilter> {
        let Ok(mut targets) = self.inherited_targets(run).await else {
            return std::sync::Arc::new(LogFilter::withheld());
        };
        targets.extend(state.current.as_ref().and_then(|c| c.on.clone()));
        let targets: Vec<Target> = targets.into_iter().collect();
        run_filter(
            &self.0,
            run.workspace,
            &targets,
            &shown_key(&run.workspace.to_string(), &targets),
            false,
        )
        .await
    }

    /// Ends the run `refused` for `reason` and pauses its workflow `saver_lost_access`, with the
    /// run's event, and the workflow's event and audit row when this paused it.
    async fn refuse(
        &self,
        cx: &mut StepCx<'_>,
        run: &RunRow,
        reason: &str,
        now: OffsetDateTime,
    ) -> StepResult {
        let conn = cx.tx().await?;
        runs::set_run(conn, &run.id, "refused", Some(reason), Some(now))
            .await
            .map_err(step_error)?;
        let paused = runs::pause(conn, &run.workflow, "saver_lost_access")
            .await
            .map_err(step_error)?;
        let may = runs::work_may_run(conn, &run.id)
            .await
            .map_err(step_error)?;
        Self::event(
            cx,
            run,
            "flows.run.failed",
            json!({ "status": "refused", "work_may_still_run": may }),
        );
        if paused {
            cx.emit(PendingEvent::new(
                crate::store::topic(run.workspace),
                "flows.paused",
                json!({ "id": run.workflow, "state": "paused", "at": ts(now) }),
            ));
            cx.audit(
                "flows.paused",
                json!({ "reason": "saver_lost_access", "run": run.id }),
            )
            .await?;
        }
        self.wake_parent(cx, run).await?;
        Flow::done(&json!({ "status": "refused", "reason": reason }))
    }

    /// Ends the run `refused` for [`runs::REPLAY_TOO_OLD`], nothing of it run, with the
    /// run's event; its workflow stays as it is: nothing is wrong with it.
    async fn refuse_old(
        &self,
        cx: &mut StepCx<'_>,
        run: &RunRow,
        now: OffsetDateTime,
    ) -> StepResult {
        let conn = cx.tx().await?;
        runs::set_run(
            conn,
            &run.id,
            "refused",
            Some(runs::REPLAY_TOO_OLD),
            Some(now),
        )
        .await
        .map_err(step_error)?;
        Self::event(
            cx,
            run,
            "flows.run.failed",
            json!({ "status": "refused", "work_may_still_run": run.work_may_still_run() }),
        );
        self.wake_parent(cx, run).await?;
        Flow::done(&json!({ "status": "refused", "reason": runs::REPLAY_TOO_OLD }))
    }

    async fn next(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let (run, version) = self.rows(state).await?;
        let (found, skipped) = ready(&version.document, state);
        let conn = cx.tx().await?;
        for step in &skipped {
            runs::record_step(conn, &run.id, step, 1, "skipped", None, None, None)
                .await
                .map_err(step_error)?;
        }
        for step in &skipped {
            Self::event(
                cx,
                &run,
                "flows.run.skipped",
                json!({ "step": step, "status": "skipped" }),
            );
        }
        match found {
            Some(step) => {
                state.current = Some(Current {
                    step,
                    attempt: 1,
                    retry_at: None,
                    started_at: None,
                    handle: None,
                    outcome: None,
                    on: None,
                    timeout_ms: None,
                    stopping: false,
                    checked_at: None,
                });
                Ok(Flow::next("call"))
            }
            None => Ok(Flow::next("finish")),
        }
    }

    /// The scope a step's placeholders resolve against.
    async fn scope(&self, run: &RunRow, state: &RunState) -> Result<MapScope, StepError> {
        self.scope_with(run, Some(&state.settled)).await
    }

    /// [`Self::scope`] with the outputs of the steps in `settled` (every succeeded step's when
    /// `None`: a run above this one, whose state is not at hand).
    async fn scope_with(
        &self,
        run: &RunRow,
        settled: Option<&BTreeMap<String, String>>,
    ) -> Result<MapScope, StepError> {
        let mut conn = self
            .0
            .pool
            .acquire()
            .await
            .map_err(|e| step_error(crate::store::pg(e)))?;
        scope_in(&mut conn, run, settled).await.map_err(step_error)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one phase per kind of step, in the order of the plan"
    )]
    async fn call(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let now = cx.clock().now();
        let Some(mut current) = state.current.clone() else {
            return Ok(Flow::next("next"));
        };
        if let Some(at) = current.retry_at
            && at > now
        {
            return Ok(Flow::until(at));
        }
        let (run, version) = self.rows(state).await?;
        let doc = &version.document;
        let Some(step) = doc.steps.get(&current.step).cloned() else {
            return Err(StepError::permanent(format!("no step `{}`", current.step)));
        };
        current.started_at = Some(now);
        current.retry_at = None;
        current.handle = None;
        current.outcome = None;
        current.stopping = false;
        if Self::past_deadline(doc, state, now) {
            current.outcome = Some(Outcome::failed("deadline_exceeded", false));
            state.unhandled = true;
            state.current = Some(current);
            return Ok(Flow::next("settle"));
        }
        // Before every step, not only at the start: the saver is still a member who signs in
        // the way the team requires, with the key the version was saved with, and may still do
        // this step. A run that waited (an approval, a `wait`) does nothing more once that ends.
        if let Some(reason) = self.step_refused(&run, &version, &current.step).await? {
            return self.refuse(cx, &run, &reason, now).await;
        }
        current.checked_at = Some(now);
        let scope = self.scope(&run, state).await?;
        let resolved = placeholder::resolve(&Value::Object(step.with.clone()), &scope)
            .and_then(|with| resolve_target(step.on.as_ref(), &scope).map(|on| (with, on)));
        let (with, on) = match resolved {
            Ok(pair) => pair,
            Err(e) => {
                current.outcome = Some(Outcome::failed(
                    format!("placeholder_unresolved: {e}"),
                    false,
                ));
                state.current = Some(current);
                return Ok(Flow::next("settle"));
            }
        };
        // What the step lasts and may take is read from its filled-in `with`: a duration an
        // input gives is held to the kind's longest and the run's `settings.timeout`, and refused
        // past them before anything starts, as the same literal is refused at save.
        let kind = self.0.steps.get(&step.kind);
        let own = step
            .timeout
            .map(ever_one_flow_api::doc::DurationText::duration);
        if let Some(kind) = &kind
            && let Some(lasts) = kind.spec.lasted(&with)
        {
            let longest = kind.spec.max_timeout.min(doc.settings.deadline());
            if lasts > longest {
                current.outcome = Some(Outcome::failed(
                    format!(
                        "limits.timeout: {} lasts at most {} seconds here (its kind's longest, and the run's `settings.timeout`); it was given {} seconds",
                        kind.spec.title,
                        longest.as_secs(),
                        lasts.as_secs()
                    ),
                    false,
                ));
                state.current = Some(current);
                return Ok(Flow::next("settle"));
            }
        }
        let timeout = kind
            .as_ref()
            .map_or_else(
                || own.unwrap_or(APPROVAL_WAIT),
                |k| k.spec.timeout_for(own, &with),
            )
            .min(doc.settings.deadline());
        current.timeout_ms = Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
        let key = StepInput::key_of(&run.id, &current.step, current.attempt);
        current.on.clone_from(&on);
        let engine_kind = matches!(step.kind.as_str(), "if" | "approve" | "run_workflow");
        let input = StepInput {
            with: with.clone(),
            on: on.clone(),
            key: key.clone(),
            run: RunRef {
                workflow: run.workflow.clone(),
                run: run.id.clone(),
                step: current.step.clone(),
                attempt: current.attempt,
            },
        };
        let env = RunEnv::new(
            self.0.clone(),
            &run,
            &version,
            Some(current.step.clone()),
            now,
        );
        if !engine_kind && self.0.steps.get(&step.kind).is_some() {
            // Marked before the kind starts, outside this step's transaction.
            runs::mark_began(
                &self.0.pool,
                &run.id,
                &current.step,
                current.attempt,
                &key,
                on.as_ref(),
                now,
            )
            .await
            .map_err(step_error)?;
        }
        let mut next = "settle";
        // What the kind handed on, shown on the run view through the run's filter.
        let mut done = None;
        match step.kind.as_str() {
            "if" => {
                let outcome = Condition::parse(with.get("condition").unwrap_or(&Value::Null))
                    .and_then(|c| c.eval(&scope))
                    .map_or_else(
                        |e| Outcome::failed(format!("condition: {e}"), false),
                        Outcome::branch,
                    );
                current.outcome = Some(outcome);
            }
            "approve" => {
                current.handle = Some(json!({ "approval": true }));
                next = "poll";
            }
            "run_workflow" => match self
                .start_child(
                    cx,
                    (&run, &version),
                    (current.step.as_str(), &step.with),
                    state,
                    &with,
                )
                .await
            {
                Ok(handle) => {
                    current.handle = Some(handle);
                    next = "poll";
                }
                Err(reason) => current.outcome = Some(Outcome::failed(reason, false)),
            },
            _ => match self.0.steps.get(&step.kind) {
                None => {
                    current.outcome = Some(Outcome::failed(
                        format!("needs_plugin: {}", step.kind),
                        false,
                    ));
                }
                Some(kind) => match kind.start(&env, &input).await {
                    Ok(Started::Done(outputs)) => {
                        done = Some(outputs);
                        current.outcome = Some(Outcome::ok());
                    }
                    Ok(Started::Running { handle, .. }) => {
                        current.handle = Some(handle);
                        next = "poll";
                    }
                    Err(fault) => current.outcome = Some(Outcome::from_fault(&fault)),
                },
            },
        }
        let status = if next == "poll" && step.kind == "approve" {
            "waiting"
        } else {
            "running"
        };
        // Read after the kind started: a value it created or rotated is hidden too. Values
        // that cannot be read now withhold these lines; the step goes on. Its lines, what
        // it hands on and what it tells people are all shown through the run's filter.
        let lines = env.take_logs();
        let events = env.take_events();
        let shown = if lines.is_empty() && events.is_empty() && done.is_none() {
            std::sync::Arc::new(LogFilter::plain())
        } else {
            self.run_filter(&run, doc, state, true).await
        };
        let conn = cx.tx().await?;
        if let Some(outputs) = &done {
            runs::set_outputs(
                conn,
                &run.id,
                &current.step,
                current.attempt,
                outputs,
                &shown,
            )
            .await
            .map_err(step_error)?;
        }
        runs::start_step(
            conn,
            &run.id,
            &current.step,
            current.attempt,
            &key,
            status,
            current.handle.as_ref(),
            current.on.as_ref(),
            now,
        )
        .await
        .map_err(step_error)?;
        write_logs(
            conn,
            &run.id,
            &current.step,
            current.attempt,
            &lines,
            &shown,
        )
        .await
        .map_err(step_error)?;
        if status == "waiting" {
            runs::set_status(conn, &run.id, "waiting")
                .await
                .map_err(step_error)?;
        }
        for (kind, data) in events {
            let data = shown.event(&kind, data);
            cx.emit(PendingEvent::new(
                crate::store::topic(run.workspace),
                kind,
                data,
            ));
        }
        Self::event(
            cx,
            &run,
            if status == "waiting" {
                "flows.run.waiting"
            } else {
                "flows.run.step"
            },
            json!({ "step": current.step, "status": status, "attempt": current.attempt }),
        );
        state.current = Some(current);
        Ok(Flow::next(next))
    }

    /// The run's filter for what a step shows people (its
    /// outputs on the run view, a notification it sends), which may hold what another step handed
    /// on: the workspace's secret values and those of every resource the run's steps act on, as
    /// far as their targets fill now (a step whose target does not fill yet has handed nothing
    /// on). Withheld, never plain, when they cannot be read, or when a run above this one cannot
    /// be. It is cached under its workspace and the resources it holds ([`shown_key`]), so
    /// a target filled since (from an earlier step's outputs) is never served a filter built
    /// without it, and the runs on the same resources share it; `fresh` when outputs are recorded,
    /// once per attempt, as `call` reads its filter after the kind started. A resource whose
    /// configuration does not resolve withholds only what the current step shows
    /// ([`Self::related`]) when the step may hold its values; otherwise the step's lines are
    /// filtered with the values that read (one broken resource withheld every step's lines). With
    /// no current step (the run's own reason), it stays withheld.
    async fn run_filter(
        &self,
        run: &RunRow,
        doc: &Document,
        state: &RunState,
        fresh: bool,
    ) -> std::sync::Arc<LogFilter> {
        let Ok(targets) = self.run_targets(run, doc, state, fresh).await else {
            return std::sync::Arc::new(LogFilter::withheld());
        };
        let filter = run_filter(
            &self.0,
            run.workspace,
            &targets,
            &shown_key(&run.workspace.to_string(), &targets),
            fresh,
        )
        .await;
        if filter.broken().is_empty() {
            return filter;
        }
        match self.related(run, doc, state).await {
            Ok(Some(related)) => filter.narrowed(&related),
            Ok(None) => filter,
            Err(e) => {
                tracing::warn!(run = %run.id, error = %e, "flows: the resources a step may hold the values of cannot be read now; its lines stay withheld");
                filter
            }
        }
    }

    /// The resources whose secret values the current step may show: its own target's, those of
    /// every step before it (by edges: a save lets a step's placeholders name only the steps that
    /// always run before it, so what it was handed comes from them; the steps its placeholders
    /// name are followed too, in case a version holds one written past that check), and those of
    /// the runs above this one. `None` when it cannot tell: no current step (the run's own
    /// reason), a placeholder that does not parse, or a target among them that is not a resource
    /// (a node, an environment or a project may hold any resource, so
    /// its step may show a broken one's values). Assumed: a step reaches a resource's values only
    /// through its target, never through an id in its `with` (no registered kind does; one that
    /// would, an action it invokes with the id, must name the resource as its target).
    async fn related(
        &self,
        run: &RunRow,
        doc: &Document,
        state: &RunState,
    ) -> Result<Option<BTreeSet<String>>, StepError> {
        let Some(current) = state.current.as_ref() else {
            return Ok(None);
        };
        let mut steps = BTreeSet::from([current.step.clone()]);
        let mut next = vec![current.step.clone()];
        while let Some(here) = next.pop() {
            let Some(named) = doc
                .steps
                .get(&here)
                .map_or(Some(BTreeSet::new()), named_steps)
            else {
                return Ok(None);
            };
            let before = doc
                .edges
                .iter()
                .filter(|edge| edge.to == here)
                .map(|edge| edge.from.clone());
            for step in before.chain(named) {
                if steps.insert(step.clone()) {
                    next.push(step);
                }
            }
        }
        let scope = self.scope(run, state).await?;
        let mut targets: BTreeSet<Target> = steps
            .iter()
            .filter_map(|step| doc.steps.get(step))
            .filter_map(|step| resolve_target(step.on.as_ref(), &scope).ok().flatten())
            .collect();
        targets.extend(current.on.clone());
        targets.extend(self.inherited_targets(run).await?);
        Ok(targets
            .into_iter()
            .map(|target| match target {
                Target::Resource(id) => Some(id),
                _ => None,
            })
            .collect())
    }

    /// What the run's filter knows the resources of: every step's target of this run, as far as
    /// it fills now, and every target of the runs above it ([`Self::inherited_targets`]). Kept
    /// for as long as a filter is, under the run and its settled steps (whose outputs are all a
    /// target can fill from that changes while it runs), and found again only when not kept or
    /// `fresh` (a cached poll makes no query).
    async fn run_targets(
        &self,
        run: &RunRow,
        doc: &Document,
        state: &RunState,
        fresh: bool,
    ) -> Result<std::sync::Arc<Vec<Target>>, StepError> {
        let key = Self::targets_key(&run.id, state);
        if !fresh && let Some(kept) = self.0.filters.targets(&key) {
            return Ok(kept);
        }
        let scope = self.scope(run, state).await?;
        self.0.filters.queried(2);
        let mut targets: BTreeSet<Target> = targets_in(doc, &scope).collect();
        targets.extend(self.inherited_targets(run).await?);
        let targets = std::sync::Arc::new(targets.into_iter().collect::<Vec<_>>());
        self.0.filters.keep_targets(&key, targets.clone());
        Ok(targets)
    }

    /// The key a run's targets are kept under: the run and its settled steps.
    fn targets_key(run: &str, state: &RunState) -> String {
        let settled: Vec<&String> = state.settled.keys().collect();
        format!(
            "{run}:targets:{}",
            serde_json::to_string(&settled).unwrap_or_default()
        )
    }

    /// The targets of the runs above this one ([`targets_above`]).
    async fn inherited_targets(&self, run: &RunRow) -> Result<BTreeSet<Target>, StepError> {
        let mut conn = self
            .0
            .pool
            .acquire()
            .await
            .map_err(|e| step_error(crate::store::pg(e)))?;
        targets_above(&mut conn, &self.0.filters, run)
            .await
            .map_err(step_error)
    }

    /// When the run must have ended (`settings.timeout` after it started).
    fn deadline(doc: &Document, state: &RunState) -> Option<OffsetDateTime> {
        state
            .started_at
            .map(|start| later(start, doc.settings.deadline()))
    }

    /// `at`, or the run's deadline when that comes first: no wait outlives the run.
    fn cap(doc: &Document, state: &RunState, at: OffsetDateTime) -> OffsetDateTime {
        Self::deadline(doc, state).map_or(at, |end| at.min(end))
    }

    /// The run's deadline has come (a wait capped at it ends past it, so it never loops).
    fn past_deadline(doc: &Document, state: &RunState, now: OffsetDateTime) -> bool {
        Self::deadline(doc, state).is_some_and(|end| now >= end)
    }

    /// Who chose what a `run_workflow` step gives its child: the parent's saver, who wrote
    /// all of it (with what the parent's run may do), each chooser of the parent's inputs it is
    /// filled from, and nobody for what a trigger's fields fill, also through an earlier
    /// step's output that gives back what it was given (`raw`: the step's `with` before its
    /// placeholders were filled).
    async fn choosers_of(
        &self,
        (run, version): (&RunRow, &VersionRow),
        (step, raw): (&str, &Map<String, Value>),
        state: &RunState,
    ) -> Result<Vec<Chooser>, String> {
        let principal = runs::principal(run, version, Some(step.to_owned()));
        let held = self
            .0
            .tenancy
            .effective_permissions(&principal, run.workspace)
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let carried = reach::carried(&self.0, &version.document);
        let mut out = vec![Chooser {
            who: format!("the saver of `{}`", run.workflow),
            may: reach::kind_permissions(&self.0, &held),
            inputs: reach::handed(&carried, raw, None),
        }];
        for above in &state.choosers {
            let inputs = reach::handed(&carried, raw, Some(&above.inputs));
            if !inputs.is_empty() {
                out.push(Chooser {
                    inputs,
                    ..above.clone()
                });
            }
        }
        // What a trigger fills is chosen by nobody, whatever started the run: the child
        // inputs it fills are refused to every step of the child that acts on them.
        out.extend(reach::nobody(&carried, raw));
        Ok(out)
    }

    /// Starts the child run of a `run_workflow` step (in the step's transaction), once everyone
    /// who chose what it is given may do what the child's steps do with it.
    async fn start_child(
        &self,
        cx: &mut StepCx<'_>,
        (run, version): (&RunRow, &VersionRow),
        (step, raw): (&str, &Map<String, Value>),
        state: &RunState,
        with: &Value,
    ) -> Result<Value, String> {
        if state.depth + 1 > MAX_DEPTH {
            return Err(format!("run_workflow nests at most {MAX_DEPTH} runs deep"));
        }
        // A child run counts from the start of the oldest run above it, as a replay does, and
        // starts within seven days of it, or not at all: the step fails, no child run. A
        // top-level run is above its child too, so its step fails once more than a week has passed
        // since it began (an approval answered late in its wait, more than seven days after the
        // run began, then this step, and its re-review).
        if cx.clock().now() - run.began() > runs::REPLAY_WITHIN {
            return Err(runs::REPLAY_TOO_OLD.to_owned());
        }
        let Some(child) = with.get("workflow").and_then(Value::as_str) else {
            return Err("run_workflow names no `workflow`".into());
        };
        // A run of a workflow already running above this step would queue behind its own parent.
        let mut above = Some(run.clone());
        while let Some(row) = above {
            if row.workflow == child {
                return Err(format!(
                    "cycle: `{child}` is already running above this step; a workflow never runs itself"
                ));
            }
            above = match row.parent_run.as_deref() {
                Some(parent) => runs::run_row(&self.0.pool, parent)
                    .await
                    .map_err(|e| e.to_string())?,
                None => None,
            };
        }
        let inputs = with.get("inputs").cloned().unwrap_or_else(|| json!({}));
        let (mut prepared, skip_while_running, document) =
            runs::prepare_child(&self.0.pool, run, child, &inputs)
                .await
                .map_err(|e| e.to_string())?;
        // What its steps read is kept as it is; people see it through the parent's run filter, as
        // the parent's own outputs are shown.
        let shown = self.run_filter(run, &version.document, state, true).await;
        prepared.shown_inputs =
            Some(shown.outputs(prepared.inputs.as_object().unwrap_or(&Map::new())));
        let choosers = self.choosers_of((run, version), (step, raw), state).await?;
        for chooser in &choosers {
            let needs: Vec<reach::Need> =
                reach::aimed(&self.0, &document, &chooser.inputs, chooser.by())
                    .into_iter()
                    .map(|n| reach::Need {
                        step: format!("{child}/{}", n.step),
                        ..n
                    })
                    .collect();
            if let Some(refused) = reach::refusal(&needs, &chooser.may, &chooser.who) {
                return Err(refused);
            }
        }
        let conn = cx.tx().await.map_err(|e| e.to_string())?;
        // The child's workflow's start lock and concurrency, as any start of it.
        runs::start_lock(&self.0, conn, &prepared.workflow, skip_while_running)
            .await
            .map_err(|e| e.to_string())?;
        runs::insert_run(conn, &prepared)
            .await
            .map_err(|e| e.to_string())?;
        let child_state = RunState {
            run: prepared.id.clone(),
            workflow: prepared.workflow.clone(),
            version: prepared.version,
            depth: state.depth + 1,
            choosers,
            ..RunState::default()
        };
        let program = cx
            .start_child::<Self>(
                Some(&prepared.workflow),
                &child_state,
                ChildOptions {
                    handle_failure: true,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let conn = cx.tx().await.map_err(|e| e.to_string())?;
        runs::set_program(conn, &prepared.id, program.as_str())
            .await
            .map_err(|e| e.to_string())?;
        Ok(json!({ "child_run": prepared.id, "program": program.as_str() }))
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one branch per kind of running step: approval, child run, a kind's work"
    )]
    async fn poll(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let now = cx.clock().now();
        let Some(mut current) = state.current.clone() else {
            return Ok(Flow::next("next"));
        };
        let (run, version) = self.rows(state).await?;
        let doc = &version.document;
        let Some(step) = doc.steps.get(&current.step).cloned() else {
            return Err(StepError::permanent(format!("no step `{}`", current.step)));
        };
        let handle = current.handle.clone().unwrap_or(Value::Null);
        let env = RunEnv::new(
            self.0.clone(),
            &run,
            &version,
            Some(current.step.clone()),
            now,
        );
        let kind = self.0.steps.get(&step.kind);
        // The timeout `call` read from the filled-in `with`; a run started before it was kept
        // reads it from the step as saved.
        let timeout = current.timeout_ms.map_or_else(
            || {
                let own = step
                    .timeout
                    .map(ever_one_flow_api::doc::DurationText::duration);
                kind.as_ref().map_or_else(
                    || own.unwrap_or(APPROVAL_WAIT),
                    |k| k.spec.timeout_for(own, &Value::Object(step.with.clone())),
                )
            },
            Duration::from_millis,
        );
        let started = current.started_at.unwrap_or(now);
        let ends = later(started, timeout);
        // Past the run's deadline nothing else runs, like a step `call` finds past it.
        let over = Self::past_deadline(doc, state, now);
        let past = now >= ends || over;
        // A timed-out step whose work could not be stopped, or was not seen to stop, ends while
        // that work may still run.
        let mut may_run = false;
        // Work still winding down when the attempt closes, watched until it stops.
        let mut watched: Option<Value> = None;
        // A kind's work ended with outputs: shown through the run's filter.
        let mut kind_done = false;
        let polled = match step.kind.as_str() {
            "approve" => {
                match runs::decision(&self.0.pool, &run.id, &current.step, current.attempt)
                    .await
                    .map_err(step_error)?
                {
                    Some((true, outputs)) => {
                        let conn = cx.tx().await?;
                        runs::set_outputs(
                            conn,
                            &run.id,
                            &current.step,
                            current.attempt,
                            &outputs,
                            &LogFilter::plain(),
                        )
                        .await
                        .map_err(step_error)?;
                        runs::set_status(conn, &run.id, "running")
                            .await
                            .map_err(step_error)?;
                        Polled::Done(outputs)
                    }
                    Some((false, _)) => {
                        let conn = cx.tx().await?;
                        runs::set_status(conn, &run.id, "running")
                            .await
                            .map_err(step_error)?;
                        Polled::Failed {
                            reason: "rejected".into(),
                            retryable: false,
                        }
                    }
                    None if past => Polled::Failed {
                        reason: if over {
                            "deadline_exceeded".into()
                        } else {
                            "timeout: nobody approved".into()
                        },
                        retryable: false,
                    },
                    None => {
                        return Ok(Flow::Wait {
                            until: ever_one_programs::Until::At(Self::cap(doc, state, ends)),
                            poll: None,
                        });
                    }
                }
            }
            "run_workflow" => {
                let child = handle
                    .get("child_run")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut found = runs::run_row(&self.0.pool, child)
                    .await
                    .map_err(step_error)?;
                if let Some(row) = found.as_mut()
                    && !row.is_final()
                {
                    let conn = cx.tx().await?;
                    if let Some(status) = runs::close_ended(&self.0, conn, row, now)
                        .await
                        .map_err(step_error)?
                    {
                        status.clone_into(&mut row.status);
                    }
                }
                match found {
                    Some(row) if row.is_final() => {
                        let outputs = json!({ "run": row.id, "status": row.status });
                        let outputs = outputs.as_object().cloned().unwrap_or_default();
                        let conn = cx.tx().await?;
                        runs::set_outputs(
                            conn,
                            &run.id,
                            &current.step,
                            current.attempt,
                            &outputs,
                            &LogFilter::plain(),
                        )
                        .await
                        .map_err(step_error)?;
                        if row.status == "succeeded" {
                            Polled::Done(outputs)
                        } else {
                            Polled::Failed {
                                reason: format!("the child run {} ended {}", row.id, row.status),
                                retryable: false,
                            }
                        }
                    }
                    Some(_) if past => {
                        // Its time is up: the child run is cancelled with the step.
                        self.cancel_child(cx, &handle, now).await?;
                        Polled::Failed {
                            reason: if over {
                                "deadline_exceeded".into()
                            } else {
                                "timeout: the child run did not end in time".into()
                            },
                            retryable: false,
                        }
                    }
                    Some(_) => {
                        // Looked at again when the child ends (it wakes this run), every
                        // minute, and at the step's timeout or the run's deadline.
                        return Ok(Flow::Wait {
                            until: ever_one_programs::Until::At(Self::cap(doc, state, ends)),
                            poll: Some(CHILD_LOOK),
                        });
                    }
                    None => Polled::Failed {
                        reason: "the child run is gone".into(),
                        retryable: false,
                    },
                }
            }
            _ => {
                let Some(kind) = kind else {
                    current.outcome = Some(Outcome::failed(
                        format!("needs_plugin: {}", step.kind),
                        false,
                    ));
                    state.current = Some(current);
                    return Ok(Flow::next("settle"));
                };
                // Looked at first, also past its timeout or the run's deadline: work that ended
                // since the last poll is recorded as it ended, with its outputs, and only work
                // still running is cancelled. A step already winding down had its cancel taken when
                // it timed out; a poll that fails past the time is work not seen to end, and is
                // cancelled.
                let looked = if past && current.stopping {
                    None
                } else {
                    Some(kind.poll(&env, &handle).await)
                };
                match looked {
                    Some(Ok(Polled::Done(outputs))) => {
                        kind_done = true;
                        Polled::Done(outputs)
                    }
                    Some(Ok(failed @ Polled::Failed { .. })) => failed,
                    Some(Ok(running @ Polled::Running { .. })) if !past => running,
                    Some(Err(fault)) if !past => Polled::Failed {
                        reason: fault.to_string(),
                        retryable: fault.retryable(),
                    },
                    // Another attempt only once this one's work has stopped: a kind that cannot
                    // be cancelled, or a cancel that failed for good, ends the step here.
                    _ => {
                        if kind.spec.cancellable {
                            // Cancelled once; then looked at until its work has wound down.
                            let cancelled = if current.stopping {
                                Ok(())
                            } else {
                                kind.cancel(&env, &handle).await
                            };
                            match cancelled {
                                Ok(()) if over => {
                                    // Its cancel was asked for (now, or when it timed out): asked
                                    // whether its work has stopped. Work still
                                    // winding down is watched until it stops, and the run says its
                                    // work may still run until then;
                                    // work that cannot say may still run for good; a look that
                                    // cannot be made now is made again.
                                    match kind.stopped(&env, &handle).await {
                                        Ok(true) => {}
                                        Ok(false) => watched = Some(handle.clone()),
                                        Err(fault) if fault.retryable() => {
                                            let why = format!(
                                                "seeing the step that ran out of time stop: {fault}"
                                            );
                                            return Err(StepError::transient(
                                                self.kept(&run, Some(doc), state, &why).await,
                                            ));
                                        }
                                        Err(_) => may_run = true,
                                    }
                                    Polled::Failed {
                                        reason: "deadline_exceeded".into(),
                                        retryable: false,
                                    }
                                }
                                Ok(()) => match kind.stopped(&env, &handle).await {
                                    Ok(true) => Polled::Failed {
                                        reason: "timeout".into(),
                                        retryable: true,
                                    },
                                    Ok(false) => {
                                        // An action's program may still be winding down once its
                                        // cancel is queued: nothing else starts until it has ended,
                                        // or the run's deadline comes.
                                        current.stopping = true;
                                        state.current = Some(current);
                                        return Ok(Flow::until(Self::cap(
                                            doc,
                                            state,
                                            later(now, STOP_LOOK),
                                        )));
                                    }
                                    Err(fault) if fault.retryable() => {
                                        let why =
                                            format!("seeing the step that timed out stop: {fault}");
                                        return Err(StepError::transient(
                                            self.kept(&run, Some(doc), state, &why).await,
                                        ));
                                    }
                                    Err(fault) => {
                                        may_run = true;
                                        Polled::Failed {
                                            reason: format!(
                                                "timeout; its work could not be seen to stop ({fault}), so it is not tried again"
                                            ),
                                            retryable: false,
                                        }
                                    }
                                },
                                Err(fault) if fault.retryable() => {
                                    let why =
                                        format!("cancelling the step that timed out: {fault}");
                                    return Err(StepError::transient(
                                        self.kept(&run, Some(doc), state, &why).await,
                                    ));
                                }
                                Err(fault) => {
                                    may_run = true;
                                    Polled::Failed {
                                        reason: format!(
                                            "timeout; its work could not be stopped ({fault}), so it is not tried again"
                                        ),
                                        retryable: false,
                                    }
                                }
                            }
                        } else {
                            may_run = true;
                            Polled::Failed {
                            reason: "timeout; this kind of step cannot be stopped, so it is not tried again".into(),
                            retryable: false,
                        }
                        }
                    }
                }
            }
        };
        // Read after the poll; values that cannot be read now withhold these lines and the step
        // goes on, its work never stopped by a secrets outage. Lines through the run's
        // filter, as what the step shows people.
        let lines = env.take_logs();
        let events = env.take_events();
        let shown = if lines.is_empty() && events.is_empty() && !kind_done {
            std::sync::Arc::new(LogFilter::plain())
        } else {
            self.run_filter(&run, doc, state, kind_done).await
        };
        let conn = cx.tx().await?;
        write_logs(
            conn,
            &run.id,
            &current.step,
            current.attempt,
            &lines,
            &shown,
        )
        .await
        .map_err(step_error)?;
        if kind_done && let Polled::Done(outputs) = &polled {
            runs::set_outputs(
                conn,
                &run.id,
                &current.step,
                current.attempt,
                outputs,
                &shown,
            )
            .await
            .map_err(step_error)?;
        }
        if may_run {
            runs::mark_work_may_run(conn, &run.id)
                .await
                .map_err(step_error)?;
        }
        if let Some(handle) = watched {
            watch::start(&self.0, conn, &run, &current.step, handle)
                .await
                .map_err(step_error)?;
        }
        for (kind, data) in events {
            let data = shown.event(&kind, data);
            cx.emit(PendingEvent::new(
                crate::store::topic(run.workspace),
                kind,
                data,
            ));
        }
        match polled {
            Polled::Running { poll_after } => {
                // A step's work goes on only while its saver may still do it, looked at after the
                // poll: work that has ended is recorded as it ended, and the next step is refused
                // before it starts. Only a step still running is cancelled, and it is looked at
                // once every [`SAVER_LOOK`] at most. A look that cannot be made now leaves the work
                // running; the next poll looks again.
                if current
                    .checked_at
                    .is_none_or(|at| now >= later(at, SAVER_LOOK))
                {
                    match self.step_refused(&run, &version, &current.step).await {
                        Ok(Some(reason)) => {
                            state.current = Some(current);
                            self.stop_current(cx, &run, Some(&version), state, now, &reason)
                                .await?;
                            return self.refuse(cx, &run, &reason, now).await;
                        }
                        Ok(None) => current.checked_at = Some(now),
                        Err(e) => tracing::warn!(
                            run = %run.id,
                            error = ?e,
                            "flows: whether the saver may still run a step could not be checked; the next poll checks again"
                        ),
                    }
                }
                state.current = Some(current);
                // Looked at again by the step's timeout and the run's deadline at the latest.
                let wait = poll_after.clamp(
                    Duration::from_millis(1),
                    timeout.max(Duration::from_millis(1)),
                );
                Ok(Flow::until(Self::cap(
                    doc,
                    state,
                    later(now, wait).min(ends),
                )))
            }
            Polled::Done(_) => {
                current.outcome = Some(Outcome::ok());
                state.current = Some(current);
                Ok(Flow::next("settle"))
            }
            Polled::Failed { reason, retryable } => {
                current.outcome = Some(Outcome::failed(reason, retryable));
                if over {
                    state.unhandled = true;
                }
                state.current = Some(current);
                Ok(Flow::next("settle"))
            }
        }
    }

    async fn settle(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let now = cx.clock().now();
        let Some(mut current) = state.current.clone() else {
            return Ok(Flow::next("next"));
        };
        let (run, version) = self.rows(state).await?;
        let doc = &version.document;
        let outcome = current
            .outcome
            .clone()
            .unwrap_or_else(|| Outcome::failed("no outcome", false));
        let step = doc.steps.get(&current.step);
        let attempts = step.and_then(|s| s.retry).map_or(1, |r| r.attempts.max(1));
        // A kind's error or a followed program's failure text is kept filtered.
        let reason = match outcome.reason.as_deref() {
            Some(text) => Some(self.kept(&run, Some(doc), state, text).await),
            None => None,
        };
        let conn = cx.tx().await?;
        runs::finish_step(
            conn,
            &run.id,
            &current.step,
            current.attempt,
            &outcome.status,
            reason.as_deref(),
            now,
        )
        .await
        .map_err(step_error)?;
        if outcome.status == "failed"
            && outcome.retryable
            && current.attempt < attempts
            && !state.unhandled
        {
            let backoff = step.and_then(|s| s.retry).and_then(|r| r.backoff).map_or(
                DEFAULT_BACKOFF,
                ever_one_flow_api::doc::DurationText::duration,
            );
            let factor = 2_u32
                .saturating_pow(current.attempt.saturating_sub(1))
                .min(64);
            let at = backoff
                .checked_mul(factor)
                .and_then(|wait| time::Duration::try_from(wait).ok())
                .and_then(|wait| now.checked_add(wait));
            // A wait past any date, or past the run's deadline, ends at the deadline.
            current.retry_at = Some(match (at, Self::deadline(doc, state)) {
                (Some(at), Some(end)) => at.min(end),
                (Some(at), None) => at,
                (None, Some(end)) => end,
                (None, None) => later(now, DEFAULT_BACKOFF),
            });
            current.attempt += 1;
            current.handle = None;
            current.outcome = None;
            current.stopping = false;
            state.current = Some(current);
            return Ok(Flow::next("call"));
        }
        state
            .settled
            .insert(current.step.clone(), outcome.status.clone());
        let mut handled = false;
        for (index, edge) in doc.edges.iter().enumerate() {
            if edge.from == current.step && fires(edge.when, &outcome.status) {
                state.fired.insert(index);
                handled |= matches!(edge.when, When::Failure | When::Always);
            }
        }
        if outcome.status == "failed" && !handled {
            state.unhandled = true;
        }
        Self::event(
            cx,
            &run,
            "flows.run.step",
            json!({ "step": current.step, "status": outcome.status, "attempt": current.attempt }),
        );
        state.current = None;
        Ok(Flow::next("next"))
    }

    /// Wakes the program of the parent run of `run` (a child run that just ended), so its
    /// `run_workflow` step looks at once. A parent that has ended is left as it is.
    async fn wake_parent(&self, cx: &mut StepCx<'_>, run: &RunRow) -> Result<(), StepError> {
        let Some(parent) = run.parent_run.as_deref() else {
            return Ok(());
        };
        let Some(program) = runs::run_row(&self.0.pool, parent)
            .await
            .map_err(StepError::transient)?
            .filter(|p| !p.is_final())
            .and_then(|p| p.program_id)
            .and_then(|p| ever_one_programs::ProgramId::parse(&p).ok())
        else {
            return Ok(());
        };
        // An error is a parent that ended meanwhile: nothing to wake.
        let _ = cx.signal(&program, WAKE).await;
        Ok(())
    }

    async fn finish(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let (run, _) = self.rows(state).await?;
        let now = cx.clock().now();
        let failed = state.settled.values().any(|s| s == "failed");
        let status = if failed { "failed" } else { "succeeded" };
        let handled = failed && !state.unhandled;
        let conn = cx.tx().await?;
        if let Some(may) = runs::end_run(conn, &run.id, status, handled, None, now)
            .await
            .map_err(step_error)?
        {
            Self::event(
                cx,
                &run,
                if failed {
                    "flows.run.failed"
                } else {
                    "flows.run.succeeded"
                },
                json!({ "status": status, "work_may_still_run": may }),
            );
            self.wake_parent(cx, &run).await?;
        }
        Flow::done(&json!({ "status": status, "handled": handled }))
    }

    /// The run and its version as an ending label reads them: a storage failure is tried again;
    /// a version that no longer reads leaves the step's work out of reach, not the run open.
    async fn ending_rows(
        &self,
        state: &RunState,
    ) -> Result<Option<(RunRow, Option<VersionRow>)>, StepError> {
        let Some(run) = runs::run_row(&self.0.pool, &state.run)
            .await
            .map_err(StepError::transient)?
        else {
            return Ok(None);
        };
        let version = match runs::version_row(&self.0.pool, &state.workflow, state.version).await {
            Ok(version) => version,
            Err(e @ OneError::Upstream { .. }) => return Err(StepError::transient(e)),
            Err(_) => None,
        };
        Ok(Some((run, version)))
    }

    /// Stops the work of the step being worked on and closes its attempt (`cancel` and `fail`):
    /// `canceled`, or `failed` when the engine fails the run and the attempt's start never
    /// committed.
    #[allow(
        clippy::too_many_lines,
        reason = "a committed outcome, a child run, a kind's work found by handle or by key"
    )]
    async fn stop_current(
        &self,
        cx: &mut StepCx<'_>,
        run: &RunRow,
        version: Option<&VersionRow>,
        state: &RunState,
        now: OffsetDateTime,
        why: &str,
    ) -> Result<(), StepError> {
        let Some(current) = state.current.clone() else {
            return Ok(());
        };
        let doc = version.map(|v| &v.document);
        // An outcome that committed stands: the step ended before the run did (its work is done,
        // and a replay copies a success instead of running it again).
        if let Some(outcome) = &current.outcome {
            let reason = match outcome.reason.as_deref() {
                Some(text) => Some(self.kept(run, doc, state, text).await),
                None => None,
            };
            let conn = cx.tx().await?;
            return runs::finish_step(
                conn,
                &run.id,
                &current.step,
                current.attempt,
                &outcome.status,
                reason.as_deref(),
                now,
            )
            .await
            .map_err(StepError::transient);
        }
        let step = version.and_then(|v| v.document.steps.get(&current.step).map(|s| (v, s)));
        let mut status = "canceled";
        let mut done = None;
        let mut reason = why.to_owned();
        // The engine fails the run (`fail`), rather than a cancel or a refusal stopping it.
        let failing = matches!(cx.ending(), Some((Status::Failed, _)));
        // Work this attempt started may still run once it is closed: for good when a kind cannot
        // look it up, a cancel is refused for good, the kind cannot say whether it stopped, or the
        // engine can no longer reach it (its kind or its version gone); until it stops when it
        // still winds down after its cancel (watched).
        let mut may_run = current.handle.is_some();
        let mut watched: Option<Value> = None;
        // What the kind tells people while it is looked at and stopped: written with the attempt's
        // end, in its transaction, as `poll` writes them.
        let mut events = Vec::new();
        if let Some((version, step)) = step {
            if step.kind == "run_workflow" {
                may_run = false;
                if let Some(handle) = current.handle.as_ref() {
                    // A child run that has ended is recorded as it ended, as `poll` records it;
                    // only a child still running is cancelled with the step.
                    let child = handle
                        .get("child_run")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match runs::run_row(&self.0.pool, child)
                        .await
                        .map_err(StepError::transient)?
                    {
                        Some(row) if row.is_final() => {
                            let outputs = json!({ "run": row.id, "status": row.status });
                            if row.status == "succeeded" {
                                status = "succeeded";
                            } else {
                                status = "failed";
                                reason = format!("the child run {} ended {}", row.id, row.status);
                            }
                            done = Some(outputs.as_object().cloned().unwrap_or_default());
                        }
                        _ => self.cancel_child(cx, handle, now).await?,
                    }
                }
            } else if let Some(code) = self.0.steps.get(&step.kind) {
                may_run = false;
                let env = RunEnv::new(
                    self.0.clone(),
                    run,
                    version,
                    Some(current.step.clone()),
                    now,
                );
                let handle = match current.handle.clone() {
                    Some(handle) => Some(handle),
                    // The kind may have started under this attempt's key with the transaction
                    // that kept its handle lost: it looks its work up by the key, read-only. A
                    // compensation never starts work.
                    None if runs::began(&self.0.pool, &run.id, &current.step, current.attempt)
                        .await
                        .map_err(StepError::transient)? =>
                    {
                        // Its start never committed (past its budget each try, say): the
                        // attempt fails with a run the engine fails, rather than being
                        // canceled.
                        if failing {
                            status = "failed";
                        }
                        match self.input_of(run, state, &current, step).await? {
                            None => None,
                            Some(input) => match code.lookup(&env, &input).await {
                                Ok(Lookup::Running(handle)) => Some(handle),
                                Ok(Lookup::Done(outputs)) => {
                                    // Its work had ended: the attempt is closed as it ended,
                                    // with its outputs (a replay copies it).
                                    status = "succeeded";
                                    done = Some(outputs);
                                    None
                                }
                                Ok(Lookup::None) => None,
                                Err(fault) if fault.retryable() => {
                                    let why = format!("looking the step's work up: {fault}");
                                    return Err(StepError::transient(
                                        self.kept(run, doc, state, &why).await,
                                    ));
                                }
                                Ok(Lookup::Unknown) | Err(_) => {
                                    reason = format!(
                                        "{why}; its work could not be looked up and may still run"
                                    );
                                    may_run = true;
                                    None
                                }
                            },
                        }
                    }
                    None => None,
                };
                // Looked at once before it is cancelled: work that ended since the step's
                // last poll is closed as it ended, with its outputs (a replay copies a success),
                // and only work still running is cancelled. A step already winding down had its
                // cancel taken when it timed out.
                let looked = match &handle {
                    Some(handle) if !current.stopping => match code.poll(&env, handle).await {
                        Ok(Polled::Done(outputs)) => Some(Ok(outputs)),
                        Ok(Polled::Failed { reason, .. }) => Some(Err(reason)),
                        Ok(Polled::Running { .. }) | Err(_) => None,
                    },
                    _ => None,
                };
                // What the kind logs while it is looked at and stopped is not kept.
                drop(env.take_logs());
                let handle = match looked {
                    Some(Ok(outputs)) => {
                        status = "succeeded";
                        done = Some(outputs);
                        None
                    }
                    Some(Err(failed)) => {
                        status = "failed";
                        reason = failed;
                        None
                    }
                    None => handle,
                };
                if let Some(handle) = handle {
                    // A step already winding down had its cancel taken when it timed out.
                    let cancelled = if current.stopping {
                        Ok(())
                    } else {
                        code.cancel(&env, &handle).await
                    };
                    match cancelled {
                        // Asked whether its work has stopped: work
                        // that winds down, or that cannot say, may still run once the attempt
                        // closes.
                        Ok(()) => match code.stopped(&env, &handle).await {
                            Ok(true) => {}
                            Ok(false) => watched = Some(handle),
                            Err(fault) if fault.retryable() => {
                                let why = format!("seeing the step's work stop: {fault}");
                                return Err(StepError::transient(
                                    self.kept(run, doc, state, &why).await,
                                ));
                            }
                            Err(_) => may_run = true,
                        },
                        Err(fault) if fault.retryable() => {
                            let why = fault.to_string();
                            return Err(StepError::transient(
                                self.kept(run, doc, state, &why).await,
                            ));
                        }
                        // Refused for good: said on the attempt, and the run still closes.
                        Err(fault) => {
                            reason = format!("could not be stopped: {fault}");
                            may_run = true;
                        }
                    }
                }
                events = env.take_events();
            }
        }
        let reason = if status == "succeeded" {
            None
        } else {
            Some(self.kept(run, doc, state, &reason).await)
        };
        // A kind's outputs and what it tells people are shown through the run's filter, a
        // child run's outputs (its id and status) as they are.
        let filter = match step {
            Some((version, step))
                if step.kind != "run_workflow" && (done.is_some() || !events.is_empty()) =>
            {
                self.run_filter(run, &version.document, state, true).await
            }
            _ => std::sync::Arc::new(LogFilter::plain()),
        };
        // Published when the step commits, with what it writes below.
        for (kind, data) in events {
            let data = filter.event(&kind, data);
            cx.emit(PendingEvent::new(
                crate::store::topic(run.workspace),
                kind,
                data,
            ));
        }
        let conn = cx.tx().await?;
        if let Some(outputs) = &done {
            runs::set_outputs(
                conn,
                &run.id,
                &current.step,
                current.attempt,
                outputs,
                &filter,
            )
            .await
            .map_err(StepError::transient)?;
        }
        if may_run {
            runs::mark_work_may_run(conn, &run.id)
                .await
                .map_err(StepError::transient)?;
        }
        if let Some(handle) = watched {
            watch::start(&self.0, conn, run, &current.step, handle)
                .await
                .map_err(StepError::transient)?;
        }
        runs::finish_step(
            conn,
            &run.id,
            &current.step,
            current.attempt,
            status,
            reason.as_deref(),
            now,
        )
        .await
        .map_err(StepError::transient)
    }

    /// The input `call` gave the kind of the step being worked on (its placeholders filled the
    /// same way), or `None` when they no longer fill (then the kind was never started with it).
    async fn input_of(
        &self,
        run: &RunRow,
        state: &RunState,
        current: &Current,
        step: &ever_one_flow_api::doc::Step,
    ) -> Result<Option<StepInput>, StepError> {
        let scope = self.scope(run, state).await?;
        let Ok(with) = placeholder::resolve(&Value::Object(step.with.clone()), &scope) else {
            return Ok(None);
        };
        let Ok(on) = resolve_target(step.on.as_ref(), &scope) else {
            return Ok(None);
        };
        Ok(Some(StepInput {
            with,
            on,
            key: StepInput::key_of(&run.id, &current.step, current.attempt),
            run: RunRef {
                workflow: run.workflow.clone(),
                run: run.id.clone(),
                step: current.step.clone(),
                attempt: current.attempt,
            },
        }))
    }

    /// Cancels a `run_workflow` step's child run. A child still queued ends at once (its program
    /// never ran a step), so its run is closed here.
    async fn cancel_child(
        &self,
        cx: &mut StepCx<'_>,
        handle: &Value,
        now: OffsetDateTime,
    ) -> Result<(), StepError> {
        let Some(child) = handle.get("child_run").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(child) = runs::run_row(&self.0.pool, child)
            .await
            .map_err(StepError::transient)?
        else {
            return Ok(());
        };
        if child.is_final() {
            return Ok(());
        }
        if let Some(program) = child
            .program_id
            .as_deref()
            .and_then(|p| ever_one_programs::ProgramId::parse(p).ok())
        {
            // An error here is a program that has already ended: closed below.
            let _ = cx.signal(&program, CANCEL).await;
        }
        let conn = cx.tx().await?;
        runs::close_ended(&self.0, conn, &child, now)
            .await
            .map_err(StepError::transient)?;
        Ok(())
    }

    async fn cancel(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let now = cx.clock().now();
        let Some((run, version)) = self.ending_rows(state).await? else {
            return Flow::done(&json!({ "status": "canceled" }));
        };
        if run.is_final() {
            return Flow::done(&json!({ "status": run.status }));
        }
        self.stop_current(cx, &run, version.as_ref(), state, now, "canceled")
            .await?;
        let reason = match cx
            .ending()
            .and_then(|(_, reason)| reason)
            .filter(|r| *r != "canceled")
            .map(str::to_owned)
        {
            Some(text) => Some(
                self.kept(&run, version.as_ref().map(|v| &v.document), state, &text)
                    .await,
            ),
            None => None,
        };
        let conn = cx.tx().await?;
        if let Some(may) = runs::end_run(conn, &run.id, "canceled", false, reason.as_deref(), now)
            .await
            .map_err(StepError::transient)?
        {
            Self::event(
                cx,
                &run,
                "flows.run.canceled",
                json!({ "status": "canceled", "work_may_still_run": may }),
            );
            self.wake_parent(cx, &run).await?;
        }
        Flow::done(&json!({ "status": "canceled" }))
    }

    /// The engine ended the program failed: stop the running step's work and close the run with
    /// the reason, so the run never stays open (`skip_while_running` counts open runs).
    async fn fail(&self, cx: &mut StepCx<'_>, state: &mut RunState) -> StepResult {
        let now = cx.clock().now();
        let reason = cx
            .ending()
            .and_then(|(_, reason)| reason)
            .unwrap_or("failed")
            .to_owned();
        let Some((run, version)) = self.ending_rows(state).await? else {
            return Flow::done(&json!({ "status": "failed", "reason": reason }));
        };
        if run.is_final() {
            return Flow::done(&json!({ "status": run.status }));
        }
        self.stop_current(
            cx,
            &run,
            version.as_ref(),
            state,
            now,
            &format!("the run failed: {reason}"),
        )
        .await?;
        // The engine's reason may quote a kind's error: kept filtered.
        let reason = self
            .kept(&run, version.as_ref().map(|v| &v.document), state, &reason)
            .await;
        let conn = cx.tx().await?;
        if let Some(may) = runs::end_run(conn, &run.id, "failed", false, Some(&reason), now)
            .await
            .map_err(StepError::transient)?
        {
            Self::event(
                cx,
                &run,
                "flows.run.failed",
                json!({ "status": "failed", "work_may_still_run": may }),
            );
            self.wake_parent(cx, &run).await?;
        }
        Flow::done(&json!({ "status": "failed", "reason": reason }))
    }
}

/// A step's target with its placeholders filled.
/// The scope `run`'s placeholders resolve against, read through `conn`: its trigger's fields,
/// its inputs, the outputs of its succeeded steps (only those in `settled` when given) and its
/// workspace.
async fn scope_in(
    conn: &mut sqlx::PgConnection,
    run: &RunRow,
    settled: Option<&BTreeMap<String, String>>,
) -> Result<MapScope, OneError> {
    let outputs = runs::outputs(&mut *conn, &run.id).await?;
    let name = runs::workspace_name(&mut *conn, run.workspace).await?;
    Ok(scope_of(run, outputs, settled, name))
}

/// [`scope_in`] from what was read: the outputs of `run`'s succeeded steps, by step, and its
/// workspace's name (read for a page of runs at once).
fn scope_of(
    run: &RunRow,
    outputs: BTreeMap<String, Map<String, Value>>,
    settled: Option<&BTreeMap<String, String>>,
    name: Option<String>,
) -> MapScope {
    let mut scope = MapScope {
        trigger: run
            .trigger
            .get("fields")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        inputs: run.inputs.as_object().cloned().unwrap_or_default(),
        ..MapScope::default()
    };
    scope.steps = outputs
        .into_iter()
        .filter(|(step, _)| settled.is_none_or(|settled| settled.contains_key(step)))
        .collect();
    scope
        .workspace
        .insert("id".into(), json!(run.workspace.to_string()));
    if let Some(name) = name {
        scope.workspace.insert("name".into(), json!(name));
    }
    scope
}

/// The steps `step`'s placeholders name (`{{steps.<id>…}}`, in its `with` and its target), or
/// `None` when one of them does not parse.
fn named_steps(step: &Step) -> Option<BTreeSet<String>> {
    let mut texts: Vec<String> = step.on.iter().map(|on| on.id().to_owned()).collect();
    for value in step.with.values() {
        placeholder::walk_strings(value, "", &mut |_, text| texts.push(text.to_owned()));
    }
    let mut out = BTreeSet::new();
    for text in texts {
        for reference in placeholder::references(&text).ok()? {
            if reference.namespace == placeholder::Namespace::Steps
                && let Some(first) = reference.path.first()
            {
                out.insert(first.clone());
            }
        }
    }
    Some(out)
}

/// The steps whose outputs the targets of `doc`'s steps fill from: those their placeholders
/// name (`{{steps.<id>…}}`, the target half of [`named_steps`]). A target whose placeholders do
/// not parse names none: it fills to nothing ([`targets_in`]).
fn target_steps(doc: &Document) -> BTreeSet<String> {
    doc.steps
        .values()
        .filter_map(|step| step.on.as_ref())
        .filter_map(|on| placeholder::references(on.id()).ok())
        .flatten()
        .filter(|reference| reference.namespace == placeholder::Namespace::Steps)
        .filter_map(|reference| reference.path.first().cloned())
        .collect()
}

/// The targets the steps of `doc` resolve to in `scope`, as far as they fill.
fn targets_in<'a>(doc: &'a Document, scope: &'a MapScope) -> impl Iterator<Item = Target> + 'a {
    doc.steps
        .values()
        .filter_map(|step| resolve_target(step.on.as_ref(), scope).ok().flatten())
}

/// The targets of the runs above `run`: its parent's steps' and
/// theirs, and for a replay those of the run it replays and the runs above that, read through
/// `conn` as a page of runs reads them, a level at a time, and walked as it walks them
/// ([`runs_above`], [`walk_above`]: one walk for a running step, the
/// list and the view). What it was handed may hold their resources' secret values (a child run's
/// inputs come from its parent's outputs), so what it shows people is filtered with them too. A
/// run above it whose row or version cannot be read fails it, so the filter is withheld rather
/// than built without that run's resources; a read
/// that failed fails it as the database's error, which a step tries again ([`step_error`]).
async fn targets_above(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    run: &RunRow,
) -> Result<BTreeSet<Target>, OneError> {
    let mut names = BTreeMap::new();
    let known = runs_above(conn, filters, &mut names, &[run]).await;
    walk_above(run, &known).map_err(|why| match why {
        Unfound::Unread(why) => OneError::not_found(why),
        Unfound::Failed => OneError::Upstream {
            service: "postgres".to_owned(),
            message: "a read of the runs above this one failed".to_owned(),
        },
    })
}

/// The runs above one that are looked at, at most ([`targets_above`], [`walk_above`]): runs nest
/// at most `MAX_DEPTH` deep, and a replay of a replay adds one each.
const ABOVE: usize = 32;

/// The cache key of a run's filter: its workspace and the resources it knows the secrets of,
/// under `run-filter`, which no step id is. The
/// resources are a sorted JSON array, so a target that fills to `res_a,res_b` never shares the
/// key of the two. Not the run: the resources' part is built from the workspace and those resources
/// alone, so the runs on them share one build. Keyed by the run, 30 runs on one resource built it
/// 30 times a minute, and under load the process's matcher builds threw every one away.
fn shown_key(workspace: &str, targets: &[Target]) -> String {
    let resources: BTreeSet<&str> = targets
        .iter()
        .filter_map(|target| match target {
            Target::Resource(id) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    format!(
        "{workspace}:run-filter:{}",
        serde_json::to_string(&resources).unwrap_or_default()
    )
}

/// The trigger of a run a trigger starts as people will see it, filtered as the run is recorded:
/// its fields through the workspace's secret values and those of the resources its steps' targets
/// name, as far as the fields, the inputs' defaults and the workspace fill them (no step has run).
/// A value set again once the run ended is no secret's any more, so a filter built then would show
/// it; this copy never held it. With whether every step's target was filled (one that only an
/// earlier step's outputs fill is not, so the copy is never shown alone:
/// [`runs::RunRow::shown_trigger_whole`]). The trigger as it is when no field holds a text; `None`
/// when the values cannot be read now (the trigger is then filtered as it is shown, as before),
/// read through `conn`.
pub(crate) async fn recorded_trigger(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    run: &runs::NewRun,
    doc: &Document,
) -> Option<(Value, bool)> {
    let Some(fields) = run
        .trigger
        .get("fields")
        .and_then(Value::as_object)
        .filter(|fields| fields.values().any(runs::holds_text))
    else {
        return Some((run.trigger.clone(), true));
    };
    let mut scope = MapScope {
        trigger: fields.clone(),
        inputs: runs::check_inputs(doc, &json!({}))
            .ok()
            .and_then(|inputs| inputs.as_object().cloned())
            .unwrap_or_default(),
        ..MapScope::default()
    };
    scope
        .workspace
        .insert("id".into(), json!(run.workspace.to_string()));
    match runs::workspace_name(&mut *conn, run.workspace).await {
        Ok(Some(name)) => {
            scope.workspace.insert("name".into(), json!(name));
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(run = %run.id, error = %e, "flows: a run's workspace cannot be read now; its trigger is filtered as it is shown");
            return None;
        }
    }
    let whole = doc
        .steps
        .values()
        .all(|step| resolve_target(step.on.as_ref(), &scope).is_ok());
    let targets: Vec<Target> = targets_in(doc, &scope)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let key = shown_key(&run.workspace.to_string(), &targets);
    let filter = run_filter(deps, run.workspace, &targets, &key, false).await;
    if filter.is_withheld() {
        return None;
    }
    let mut shown = run.trigger.clone();
    shown["fields"] = filter.outputs(fields);
    Some((shown, whole))
}

/// What a run's filter as it stands is asked for ([`stored_filter`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stored {
    /// The trigger's fields, given before any step started: they may hold the values of any
    /// step's resource, one that never started included.
    Fields,
    /// A reason the engine kept for a run it ended without closing, written once the steps it
    /// comes from had started.
    Reason,
}

/// The run's filter as it stands, when no run state is at hand (a reason the engine kept
/// for a run it ended without closing; the trigger's fields on the run view and the list): the
/// workspace's secret values and those of every step's target of its version, filled from its
/// trigger, its inputs and every succeeded step's outputs, and of the runs above it. Once the
/// version no longer reads, a reason is filtered with the targets its attempts recorded as they
/// began, and so are the fields of a run that keeps a whole copy of
/// its trigger filtered as it was recorded, which the view filters with them (a value made a secret
/// since is hidden); the fields of any other run are withheld (those targets miss every step that
/// never started). Read through `conn`; an ended run's targets of its version are kept for as long
/// as a filter is. Withheld, never plain, when any of it cannot be read. As for a page of runs, for
/// one ([`stored_targets`], [`filters_of`]).
pub(crate) async fn stored_filter(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    run: &RunRow,
    asked: Stored,
) -> std::sync::Arc<LogFilter> {
    let targets = stored_targets(deps, conn, &[run], asked).await;
    filters_of(deps, &[run], targets)
        .await
        .pop()
        .unwrap_or_else(|| std::sync::Arc::new(LogFilter::withheld()))
}

/// The targets [`stored_filter`] filters each of a page of runs with, in their order, or `None`
/// for one whose filter is withheld (a list of runs found each
/// run's targets in queries of its own, in sequence): those kept, and the others found for the
/// page at once ([`page_targets`]). Read through `conn`, which [`filters_of`] does not take, so a
/// caller may give it back before the filters are built. A run whose targets, or a run above it,
/// do not read is withheld and logged with why; one that waited on a read that failed is withheld
/// too, the read logged once ([`batch`]).
pub(crate) async fn stored_targets(
    deps: &Deps,
    conn: &mut sqlx::PgConnection,
    runs: &[&RunRow],
    asked: Stored,
) -> Vec<Option<std::sync::Arc<Vec<Target>>>> {
    let kept_under = |id: &str| format!("{id}:stored-targets");
    let kept: Vec<Option<std::sync::Arc<Vec<Target>>>> = runs
        .iter()
        .map(|run| {
            run.is_final()
                .then(|| deps.filters.targets(&kept_under(&run.id)))
                .flatten()
        })
        .collect();
    let unknown: Vec<&RunRow> = runs
        .iter()
        .zip(&kept)
        .filter_map(|(run, kept)| kept.is_none().then_some(*run))
        .collect();
    let mut found = if unknown.is_empty() {
        BTreeMap::new()
    } else {
        page_targets(conn, &deps.filters, &unknown).await
    };
    let mut out = Vec::with_capacity(runs.len());
    for (run, kept) in runs.iter().zip(kept) {
        if kept.is_some() {
            out.push(kept);
            continue;
        }
        out.push(match found.remove(&run.id) {
            Some(Ok((_, true))) if asked == Stored::Fields && !run.whole_copy() => None,
            Some(Ok((targets, recorded))) => {
                let targets = std::sync::Arc::new(targets);
                if run.is_final() && !recorded {
                    deps.filters
                        .keep_targets(&kept_under(&run.id), targets.clone());
                }
                Some(targets)
            }
            Some(Err(Unfound::Unread(why))) => {
                tracing::warn!(run = %run.id, error = %why, "flows: a run's targets cannot be read now; what it shows is withheld");
                None
            }
            Some(Err(Unfound::Failed)) | None => None,
        });
    }
    out
}

/// The filters of a page of runs, in their order, from their targets ([`stored_targets`]; `None`
/// withholds): one read and built for each set of resources among them ([`shown_key`]), which
/// the runs on it share.
pub(crate) async fn filters_of(
    deps: &Deps,
    runs: &[&RunRow],
    targets: Vec<Option<std::sync::Arc<Vec<Target>>>>,
) -> Vec<std::sync::Arc<LogFilter>> {
    let mut built: BTreeMap<String, std::sync::Arc<LogFilter>> = BTreeMap::new();
    let mut out = Vec::with_capacity(runs.len());
    for (run, targets) in runs.iter().zip(targets) {
        let Some(targets) = targets else {
            out.push(std::sync::Arc::new(LogFilter::withheld()));
            continue;
        };
        let key = shown_key(&run.workspace.to_string(), &targets);
        let filter = if let Some(filter) = built.get(&key) {
            filter.clone()
        } else {
            let filter = run_filter(deps, run.workspace, &targets, &key, false).await;
            built.insert(key, filter.clone());
            filter
        };
        out.push(filter);
    }
    out
}

/// Why [`page_targets`] found no targets for a run.
#[derive(Debug, Clone)]
enum Unfound {
    /// Something of the run, or of a run above it, does not read: gone, or a version or a
    /// recorded target that does not read (logged with the run).
    Unread(String),
    /// A read of the page the run waited on failed (logged once, by [`batch`]). The run's filter
    /// is then withheld as when the values cannot be read now, so a run keeping the copy of its
    /// trigger filtered as it was recorded shows that copy, as develop did when a version
    /// failed to read; not withheld outright, as a filter past its budget or deadline is, since no
    /// member can make such a read fail at will.
    Failed,
}

/// The targets of a run: found, with whether they are those its attempts recorded, or why not.
type Found = Result<(Vec<Target>, bool), Unfound>;

/// What [`runs_above`] found of a run above: its targets and the runs right above it, or why not.
type Above = BTreeMap<String, Result<(BTreeSet<Target>, Vec<String>), Unfound>>;

/// What a read for a page of runs found, counted ([`FilterCache::queried`]); `None` when it
/// failed, logged with the read and the number of runs it was for, without the error's text,
/// which may quote what a row holds (a failed read withholds what the runs waiting on it
/// show, and the list still answers).
fn batch<T>(
    filters: &FilterCache,
    read: &str,
    runs: usize,
    found: Result<T, OneError>,
) -> Option<T> {
    filters.queried(1);
    if let Ok(found) = found {
        Some(found)
    } else {
        tracing::warn!(
            read,
            runs,
            "flows: a read for a page of runs failed; what the runs waiting on it show is withheld"
        );
        None
    }
}

/// The targets of [`stored_filter`] for each of a page of runs, with whether they are those its
/// attempts recorded: when the run's version no longer reads (gone, or a document that does not
/// read), the targets its started attempts recorded (a reason saying
/// so was withheld). In a number of queries that does not grow with the page: the versions
/// the runs ran; for those whose version reads, their workspaces' names and the outputs of the
/// steps their targets name, none read when none is named ([`outputs_for`]); for the others,
/// their attempts' targets; a query each; then the runs above them ([`runs_above`]). A read that
/// fails fails only the runs waiting on it ([`Unfound::Failed`]).
async fn page_targets(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    page: &[&RunRow],
) -> BTreeMap<String, Found> {
    let documents = batch(
        filters,
        "the versions the runs ran",
        page.len(),
        runs::documents(
            &mut *conn,
            page.iter().map(|run| (run.workflow.as_str(), run.version)),
        )
        .await,
    );
    let Some(documents) = documents else {
        return page
            .iter()
            .map(|run| (run.id.clone(), Err(Unfound::Failed)))
            .collect();
    };
    let (read, unread): (Vec<&RunRow>, Vec<&RunRow>) = page
        .iter()
        .copied()
        .partition(|run| document(&documents, run).is_some());
    let mut names = BTreeMap::new();
    let mut outputs = None;
    if !read.is_empty() && named(conn, filters, &mut names, &read).await {
        let read: Vec<(&str, &Document)> = read
            .iter()
            .filter_map(|run| document(&documents, run).map(|doc| (run.id.as_str(), doc)))
            .collect();
        outputs = outputs_for(conn, filters, "the outputs of the runs' steps", &read).await;
    }
    let mut recorded = None;
    if !unread.is_empty() {
        let ids: Vec<&str> = unread.iter().map(|run| run.id.as_str()).collect();
        recorded = batch(
            filters,
            "the targets the runs' attempts recorded",
            ids.len(),
            runs::recorded_targets_of(&mut *conn, &ids).await,
        );
    }
    let above = runs_above(conn, filters, &mut names, page).await;
    let mut out = BTreeMap::new();
    for run in page {
        let own = match document(&documents, run) {
            Some(doc) => match outputs.as_mut() {
                Some(outputs) => {
                    let scope = scope_of(
                        run,
                        outputs.remove(&run.id).unwrap_or_default(),
                        None,
                        names.get(&run.workspace.to_string()).cloned().flatten(),
                    );
                    Ok((targets_in(doc, &scope).collect::<BTreeSet<_>>(), false))
                }
                None => Err(Unfound::Failed),
            },
            None => match recorded.as_mut() {
                Some(recorded) => recorded
                    .remove(&run.id)
                    .unwrap_or_else(|| Ok(BTreeSet::new()))
                    .map(|targets| (targets, true))
                    .map_err(|e| Unfound::Unread(e.to_string())),
                None => Err(Unfound::Failed),
            },
        };
        let found = own.and_then(|(mut targets, recorded)| {
            targets.extend(walk_above(run, &above)?);
            Ok((targets.into_iter().collect(), recorded))
        });
        out.insert(run.id.clone(), found);
    }
    out
}

/// The document of the version `run` ran, among `documents` ([`runs::documents`]), when it reads.
fn document<'d>(
    documents: &'d BTreeMap<(String, i32), Option<Document>>,
    run: &RunRow,
) -> Option<&'d Document> {
    documents
        .get(&(run.workflow.clone(), run.version))
        .and_then(Option::as_ref)
}

/// Reads into `names` the names of the workspaces of `runs` it does not hold yet, in one query
/// (none when it holds them all; a workspace with no name holds `None`); `false` when that read
/// failed ([`batch`]).
async fn named(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    names: &mut BTreeMap<String, Option<String>>,
    runs: &[&RunRow],
) -> bool {
    let wanted: Vec<String> = runs
        .iter()
        .map(|run| run.workspace.to_string())
        .filter(|workspace| !names.contains_key(workspace))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if wanted.is_empty() {
        return true;
    }
    let Some(mut found) = batch(
        filters,
        "the names of the runs' workspaces",
        runs.len(),
        runs::workspace_names(&mut *conn, &wanted).await,
    ) else {
        return false;
    };
    for workspace in wanted {
        let name = found.remove(&workspace);
        names.insert(workspace, name);
    }
    true
}

/// The runs above a page of runs ([`targets_above`] for many runs), a level at a time
/// ([`level_above`]), as deep as they nest, at most [`ABOVE`] levels, as far as [`walk_above`]
/// looks. A level whose read failed fails its runs ([`Unfound::Failed`]), and no deeper level is
/// read: only the runs below them waited on it.
async fn runs_above(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    names: &mut BTreeMap<String, Option<String>>,
    page: &[&RunRow],
) -> Above {
    let mut known = Above::new();
    let mut level: BTreeSet<String> = page.iter().flat_map(|run| above(run)).collect();
    for _ in 0..ABOVE {
        level.retain(|id| !known.contains_key(id));
        if level.is_empty() {
            break;
        }
        let ids: Vec<String> = std::mem::take(&mut level).into_iter().collect();
        let Some(found) = level_above(conn, filters, names, &ids).await else {
            known.extend(ids.into_iter().map(|id| (id, Err(Unfound::Failed))));
            break;
        };
        for (id, found) in found {
            if let Ok((_, up)) = &found {
                level.extend(up.iter().cloned());
            }
            known.insert(id, found);
        }
    }
    known
}

/// One level of [`runs_above`]: the rows of `ids`, the versions they ran, the outputs of the
/// steps their targets name ([`outputs_for`]) and the names of their workspaces not read yet, a
/// query each, none for outputs or names it needs none of; `None` when one of those reads failed.
async fn level_above(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    names: &mut BTreeMap<String, Option<String>>,
    ids: &[String],
) -> Option<Above> {
    let rows = batch(
        filters,
        "the runs above the runs",
        ids.len(),
        runs::run_rows(&mut *conn, ids).await,
    )?;
    let mut documents = BTreeMap::new();
    let mut outputs = BTreeMap::new();
    if !rows.is_empty() {
        documents = batch(
            filters,
            "the versions the runs above ran",
            rows.len(),
            runs::documents(
                &mut *conn,
                rows.values()
                    .map(|row| (row.workflow.as_str(), row.version)),
            )
            .await,
        )?;
        let read: Vec<(&str, &Document)> = rows
            .iter()
            .filter_map(|(id, row)| {
                documents
                    .get(&(row.workflow.clone(), row.version))
                    .and_then(Option::as_ref)
                    .map(|doc| (id.as_str(), doc))
            })
            .collect();
        outputs = outputs_for(
            conn,
            filters,
            "the outputs of the steps of the runs above",
            &read,
        )
        .await?;
        let rows: Vec<&RunRow> = rows.values().collect();
        if !named(conn, filters, names, &rows).await {
            return None;
        }
    }
    let mut out = Above::new();
    for id in ids {
        let found = match rows.get(id) {
            None => Err(Unfound::Unread(format!(
                "the run {id} above this one cannot be read"
            ))),
            Some(row) => match documents.get(&(row.workflow.clone(), row.version)) {
                None => Err(Unfound::Unread(format!(
                    "version {} of {}, which the run {id} above this one ran, cannot be read",
                    row.version, row.workflow
                ))),
                Some(None) => Err(Unfound::Unread(format!(
                    "version {} of {} does not read",
                    row.version, row.workflow
                ))),
                Some(Some(doc)) => {
                    let scope = scope_of(
                        row,
                        outputs.remove(id).unwrap_or_default(),
                        None,
                        names.get(&row.workspace.to_string()).cloned().flatten(),
                    );
                    Ok((targets_in(doc, &scope).collect(), above(row)))
                }
            },
        };
        out.insert(id.clone(), found);
    }
    Some(out)
}

/// The steps' outputs of runs, by run and step ([`runs::outputs_of`]).
type Outputs = BTreeMap<String, BTreeMap<String, Map<String, Value>>>;

/// The outputs the targets of `runs` (each with the document of the version it ran) fill from, in
/// one query: those of the steps their targets name ([`target_steps`]), and no query when they
/// name none (a page read every succeeded step's outputs, up to 16 KiB
/// each, for each run on it and on each level above it). `None` when the read, named `read`,
/// failed ([`batch`]).
async fn outputs_for(
    conn: &mut sqlx::PgConnection,
    filters: &FilterCache,
    read: &str,
    runs: &[(&str, &Document)],
) -> Option<Outputs> {
    let wanted: Vec<(&str, String)> = runs
        .iter()
        .flat_map(|(run, doc)| target_steps(doc).into_iter().map(move |step| (*run, step)))
        .collect();
    if wanted.is_empty() {
        return Some(Outputs::new());
    }
    let found = batch(
        filters,
        read,
        runs.len(),
        runs::outputs_of(&mut *conn, &wanted).await,
    )?;
    filters.outputs_read(found.values().map(BTreeMap::len).sum());
    Some(found)
}

/// The runs right above `run`: its parent and the run it replays.
fn above(run: &RunRow) -> Vec<String> {
    run.parent_run
        .iter()
        .chain(run.replay_of.iter())
        .cloned()
        .collect()
}

/// The targets of the runs above `run` from what [`runs_above`] found, walked as
/// [`targets_above`] walks them; a run above it that was not found fails it.
fn walk_above(run: &RunRow, known: &Above) -> Result<BTreeSet<Target>, Unfound> {
    let mut out = BTreeSet::new();
    let mut next = above(run);
    let mut seen = BTreeSet::new();
    while let Some(id) = next.pop() {
        if !seen.insert(id.clone()) || seen.len() > ABOVE {
            continue;
        }
        match known.get(&id) {
            Some(Ok((targets, up))) => {
                out.extend(targets.iter().cloned());
                next.extend(up.iter().cloned());
            }
            Some(Err(why)) => return Err(why.clone()),
            None => {
                return Err(Unfound::Unread(format!(
                    "the run {id} above this one cannot be read"
                )));
            }
        }
    }
    Ok(out)
}

pub(crate) fn resolve_target(
    on: Option<&Target>,
    scope: &MapScope,
) -> Result<Option<Target>, placeholder::Unresolved> {
    on.map(|on| {
        placeholder::resolve_str(on.id(), scope)
            .map(|id| on.with_id(id.as_str().map_or_else(|| id.to_string(), str::to_owned)))
    })
    .transpose()
}

/// The state a replay starts with: the copied steps settled `succeeded`, with the edges their
/// success fires.
pub(crate) fn replay_state(doc: &Document, base: RunState, copied: &[String]) -> RunState {
    let mut state = base;
    for step in copied {
        state.settled.insert(step.clone(), "succeeded".into());
        for (index, edge) in doc.edges.iter().enumerate() {
            if edge.from == *step && fires(edge.when, "succeeded") {
                state.fired.insert(index);
            }
        }
    }
    state
}

/// The outputs map of a JSON value (non-objects are empty).
pub(crate) fn object(value: Option<Value>) -> Map<String, Value> {
    value
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{RunProgram, RunState, order, ready, shown_key};
    use ever_one_flow_api::step::valid_id;
    use ever_one_flow_api::{StepInput, Target, doc};
    use serde_json::json;

    /// A step id never holds `:` (`valid_id`, checked at
    /// save), so an attempt's key `run:step:attempt` names one attempt. A run's filter shares the
    /// same cache: it is kept under a slot no step id names, so it never takes the place of an
    /// attempt's filter, whatever its resources are called (a step `shown`, a resource `1`).
    #[test]
    fn a_runs_filter_never_takes_an_attempts_cache_key() {
        let resource = |id: &str| Target::Resource(id.to_owned());
        let sets = [
            vec![],
            vec![resource("1")],
            vec![resource("1"), resource("2")],
        ];
        for targets in &sets {
            let key = shown_key("wfr_a", targets);
            for step in ["shown", "run", "a"] {
                for attempt in [1, 2, 12] {
                    assert_ne!(
                        key,
                        StepInput::key_of("wfr_a", step, attempt),
                        "{targets:?}"
                    );
                }
            }
        }
        for targets in &sets {
            let key = shown_key("wfr_a", targets);
            let slot = key.split(':').nth(1).unwrap_or_default();
            assert!(!valid_id(slot), "{key}");
        }
        assert!(!valid_id("a:b") && valid_id("shown"));
    }

    /// A run filter's key names its set of resources
    /// unambiguously. A target that fills to the text `res_a,res_b` is one resource, never the
    /// set of both; order does not matter (the targets are a set), and the empty set is its own.
    #[test]
    fn a_runs_filter_key_names_its_resources_unambiguously() {
        let resource = |id: &str| Target::Resource(id.to_owned());
        let joined = shown_key("wfr_a", &[resource("res_a,res_b")]);
        let both = shown_key("wfr_a", &[resource("res_a"), resource("res_b")]);
        assert_ne!(joined, both);
        let none = shown_key("wfr_a", &[]);
        let empty = shown_key("wfr_a", &[resource("")]);
        assert_ne!(none, empty);
        assert_ne!(
            shown_key("wfr_a", &[resource("a\",b")]),
            shown_key("wfr_a", &[resource("a"), resource("b")])
        );
        // Control: the same set gives the same key, whatever else the run's steps target.
        assert_eq!(
            both,
            shown_key(
                "wfr_a",
                &[
                    resource("res_b"),
                    Target::Node("nod_a".into()),
                    resource("res_a")
                ]
            )
        );
    }

    /// A run's targets are kept under the run and its settled steps, so a step settled
    /// since (whose outputs a target may fill from) finds them again.
    #[test]
    fn a_runs_targets_are_kept_under_its_settled_steps() {
        let mut state = RunState::default();
        let before = RunProgram::targets_key("wfr_a", &state);
        state.settled.insert("build".into(), "succeeded".into());
        let after = RunProgram::targets_key("wfr_a", &state);
        assert_ne!(before, after);
        assert_ne!(after, RunProgram::targets_key("wfr_b", &state));
        state.settled.insert("build".into(), "failed".into());
        assert_eq!(after, RunProgram::targets_key("wfr_a", &state));
    }

    fn document(edges: &serde_json::Value) -> ever_one_flow_api::Document {
        doc::from_value(&json!({
            "schema": "ever-flow/v1", "name": "n",
            "steps": { "a": { "kind": "x" }, "b": { "kind": "x" }, "c": { "kind": "x" }, "d": { "kind": "x" } },
            "edges": edges
        }))
        .unwrap()
    }

    #[test]
    fn steps_run_in_topological_order_ties_by_id() {
        let d = document(&json!([
            { "from": "a", "to": "c", "when": "success" },
            { "from": "a", "to": "b", "when": "success" },
            { "from": "b", "to": "d", "when": "success" },
            { "from": "c", "to": "d", "when": "success" }
        ]));
        assert_eq!(order(&d), ["a", "b", "c", "d"]);
    }

    #[test]
    fn a_step_none_of_whose_edges_fired_is_skipped_and_so_on_down() {
        // a → b on failure, b → c on success; a → d on success.
        let d = document(&json!([
            { "from": "a", "to": "b", "when": "failure" },
            { "from": "b", "to": "c", "when": "success" },
            { "from": "a", "to": "d", "when": "success" }
        ]));
        let mut state = RunState::default();
        assert_eq!(ready(&d, &mut state).0.as_deref(), Some("a"));
        state.settled.insert("a".into(), "succeeded".into());
        // Edges are indexed as the document lists them: (a,b)=0, (b,c)=1, (a,d)=2.
        state.fired.insert(2);
        let (found, skipped) = ready(&d, &mut state);
        assert_eq!(found.as_deref(), Some("d"));
        assert_eq!(
            skipped,
            ["b", "c"],
            "b's only edge did not fire; c follows it"
        );
        // Control: had `a` failed, b runs and d is skipped.
        let mut failed = RunState::default();
        failed.settled.insert("a".into(), "failed".into());
        failed.fired.insert(0);
        let (found, skipped) = ready(&d, &mut failed);
        assert_eq!(found.as_deref(), Some("b"));
        assert_eq!(skipped, ["d"]);
    }

    #[test]
    fn an_unhandled_failure_skips_the_rest() {
        let d = document(&json!([{ "from": "a", "to": "b", "when": "success" }]));
        let mut state = RunState::default();
        state.settled.insert("a".into(), "failed".into());
        state.unhandled = true;
        let (found, skipped) = ready(&d, &mut state);
        assert!(found.is_none());
        assert_eq!(skipped.len(), 3);
    }
}
