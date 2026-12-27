//! The reconcile pattern as a library helper (decisions 11, 12): one long-lived program per
//! subject converges the observed state toward the desired one, then waits.
//!
//! - `checkup` is signalled on every desired-state change (a resource's `generation` bump) and the
//!   program also looks on a jittered timer (default five minutes, the provisioner's interval);
//! - `observed_generation` is recorded **only after** the target reports convergence for that
//!   generation, never when an apply merely returned;
//! - drift the program may not fix (an orphan it did not create) is reported as a
//!   `program.drift` event, never deleted (spec 018 decision 11).
//!
//! A reconciler implements [`Reconciler`]; [`Reconcile`] turns it into a [`Program`].

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgConnection;

use crate::cx::StepCx;
use crate::definition::Program;
use crate::engine::Engine;
use crate::model::{
    CHECKUP, Flow, OnConflict, ProgramId, SignalSpec, Spec, StartOptions, StepError, StepResult,
};
use crate::store::topic_for;

/// How often a reconciler looks when nothing signals it (spec 018's interval).
pub const INTERVAL: Duration = Duration::from_mins(5);

/// How long a reconciler waits before applying again when an apply it just made has not
/// converged (a target that accepts changes and never runs them must not be hammered).
pub const RECHECK: Duration = Duration::from_secs(30);

/// What one subject should be: its generation and the desired spec.
#[derive(Debug, Clone, PartialEq)]
pub struct Desired<D> {
    /// The generation the spec belongs to (bumped by every desired-state change).
    pub generation: i64,
    /// The spec.
    pub spec: D,
}

/// What an apply did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The change was made; observe again to confirm convergence.
    Changed,
    /// The target is converging on its own; look again after this long.
    Converging(Duration),
}

/// Desired state, observed state, and how to move one toward the other.
#[async_trait]
pub trait Reconciler: Send + Sync + 'static {
    /// The program kind (`<plugin id>.reconcile_<thing>`).
    const KIND: &'static str;
    /// The desired spec.
    type Desired: Send + Sync;
    /// What the target reports.
    type Observed: Send + Sync;

    /// The subject's desired state; `None` when the subject is gone (the program ends).
    async fn desired(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
    ) -> Result<Option<Desired<Self::Desired>>, StepError>;

    /// Asks the target what it runs (an outbound call: before any write).
    async fn observe(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
        desired: &Desired<Self::Desired>,
    ) -> Result<Self::Observed, StepError>;

    /// Whether the target runs the desired generation.
    fn converged(&self, desired: &Desired<Self::Desired>, observed: &Self::Observed) -> bool;

    /// Moves the target toward the desired state (idempotent by `cx.idempotency_key()`).
    async fn apply(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
        desired: &Desired<Self::Desired>,
        observed: &Self::Observed,
    ) -> Result<Applied, StepError>;

    /// Records that the target converged on `generation` (`observed_generation`, H01 decision
    /// 7), in the step's transaction (`cx.tx()`).
    async fn record_observed(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
        generation: i64,
    ) -> Result<(), StepError>;

    /// What the target runs that the program may not fix (orphans it did not create): reported,
    /// never deleted.
    fn drift(&self, _desired: &Desired<Self::Desired>, _observed: &Self::Observed) -> Vec<String> {
        Vec::new()
    }

    /// How often to look when nothing signals (jittered by the program id).
    fn interval(&self) -> Duration {
        INTERVAL
    }
}

/// A [`Reconciler`] as a program.
pub struct Reconcile<R: Reconciler>(pub R);

/// What a reconcile program remembers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileState {
    /// The last generation recorded as observed.
    pub observed_generation: Option<i64>,
    /// Drift already reported (so it is reported once).
    #[serde(default)]
    pub reported: Vec<String>,
    /// The generation the last apply was made for, until a look sees the result.
    #[serde(default)]
    pub applied: Option<i64>,
}

const SIGNALS: &[SignalSpec] = &[SignalSpec::internal(CHECKUP)];

/// The jittered interval: ±10 % by the program id.
fn jittered(id: &ProgramId, interval: Duration) -> Duration {
    let hash = id
        .as_str()
        .bytes()
        .fold(0_u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
    let tenth = interval / 10;
    let spread = u64::try_from(tenth.as_millis())
        .unwrap_or(0)
        .saturating_mul(2)
        .max(1);
    interval.saturating_sub(tenth) + Duration::from_millis(hash % spread)
}

#[async_trait]
impl<R: Reconciler> Program for Reconcile<R> {
    const KIND: &'static str = R::KIND;
    type State = ReconcileState;

    fn spec(&self) -> Spec {
        Spec {
            // One reconciler of a kind per subject: the kind is its own group.
            group: Some(R::KIND),
            on_conflict: OnConflict::Refuse,
            signals: SIGNALS,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut ReconcileState) -> StepResult {
        // Every checkup that arrived before this look is answered by it.
        while cx.take(CHECKUP) {}
        let Some(subject) = cx.subject().map(str::to_owned) else {
            return Err(StepError::permanent("a reconciler needs a subject"));
        };
        let Some(desired) = self.0.desired(cx, &subject).await? else {
            return Flow::done(&json!({ "reason": "the subject is gone" }));
        };
        let observed = self.0.observe(cx, &subject, &desired).await?;
        let drift: Vec<String> = self
            .0
            .drift(&desired, &observed)
            .into_iter()
            .filter(|d| !state.reported.contains(d))
            .collect();
        for item in drift {
            cx.emit(PendingEvent::new(
                topic_for(cx.workspace().map(|w| w.to_string()).as_deref()),
                "program.drift",
                json!({ "id": cx.id().as_str(), "kind": cx.kind(), "subject": subject, "item": item }),
            ));
            state.reported.push(item);
        }
        if self.0.converged(&desired, &observed) {
            state.applied = None;
            if state.observed_generation != Some(desired.generation) {
                self.0
                    .record_observed(cx, &subject, desired.generation)
                    .await?;
                state.observed_generation = Some(desired.generation);
            }
            let wait = jittered(cx.id(), self.0.interval());
            return Ok(Flow::sleep(cx.now(), wait));
        }
        if state.applied == Some(desired.generation) {
            // The apply just made has not shown up: wait before the next one.
            state.applied = None;
            return Ok(Flow::sleep(cx.now(), RECHECK));
        }
        match self.0.apply(cx, &subject, &desired, &observed).await? {
            // Look again at once: only an observation records convergence.
            Applied::Changed => {
                state.applied = Some(desired.generation);
                Ok(Flow::next(cx.label().to_owned()))
            }
            Applied::Converging(after) => Ok(Flow::sleep(cx.now(), after)),
        }
    }
}

/// Ensures the subject's reconcile program runs, in the caller's transaction: starts it, or
/// returns the one already running.
///
/// # Errors
/// [`OneError::NotFound`] when the kind is not registered, or a storage failure.
pub async fn ensure<R: Reconciler>(
    engine: &Engine,
    conn: &mut PgConnection,
    subject: &str,
    options: StartOptions,
) -> Result<ProgramId, OneError> {
    if let Some(id) = running(conn, R::KIND, subject).await? {
        return Ok(id);
    }
    match engine
        .start::<Reconcile<R>>(conn, Some(subject), &ReconcileState::default(), options)
        .await
    {
        Ok(started) => Ok(started.id),
        // Started by someone else meanwhile.
        Err(OneError::Conflict(_)) => running(conn, R::KIND, subject)
            .await?
            .ok_or_else(|| OneError::conflict("the reconciler is starting elsewhere")),
        Err(other) => Err(other),
    }
}

/// Signals `checkup` to the subject's reconcile program after a desired-state change, in the
/// caller's transaction (the same one as the `generation` bump). `false` when none runs.
///
/// # Errors
/// A storage failure.
pub async fn checkup<R: Reconciler>(
    engine: &Engine,
    conn: &mut PgConnection,
    subject: &str,
) -> Result<bool, OneError> {
    let Some(id) = running(conn, R::KIND, subject).await? else {
        return Ok(false);
    };
    engine.signal(conn, &id, CHECKUP).await?;
    Ok(true)
}

async fn running(
    conn: &mut PgConnection,
    kind: &str,
    subject: &str,
) -> Result<Option<ProgramId>, OneError> {
    use sqlx::Row as _;
    sqlx::query(
        "SELECT id FROM one_program WHERE subject = $1 AND exclusive_group = $2
            AND status IN ('running', 'waiting')",
    )
    .bind(subject)
    .bind(kind)
    .fetch_optional(&mut *conn)
    .await
    .map_err(crate::store::sql)?
    .map(|r| {
        r.try_get::<String, _>("id")
            .map(ProgramId::from_db)
            .map_err(crate::store::sql)
    })
    .transpose()
}
