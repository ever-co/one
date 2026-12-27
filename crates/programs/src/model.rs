//! The vocabulary of a program: ids, statuses, what a step returns, how a step fails, and what a
//! definition declares about itself.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use ever_one_core::OneError;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use ulid::Ulid;

use crate::window::MaintenanceWindow;

/// A program id: `prg_<ULID>` (the program's id convention, H01 decision 7a).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProgramId(String);

impl ProgramId {
    /// The prefix every program id carries.
    pub const PREFIX: &'static str = "prg_";

    /// A fresh id.
    #[must_use]
    pub fn new() -> Self {
        Self(format!("{}{}", Self::PREFIX, Ulid::new()))
    }

    /// Parses `prg_<ULID>`.
    ///
    /// # Errors
    /// [`OneError::Invalid`] for anything else.
    pub fn parse(text: &str) -> Result<Self, OneError> {
        let ulid = text
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| OneError::invalid("a program id starts with `prg_`"))?;
        Ulid::from_string(ulid).map_err(|_| OneError::invalid("not a program id"))?;
        Ok(Self(text.to_owned()))
    }

    /// Wraps a value read back from the database (already well formed).
    pub(crate) const fn from_db(text: String) -> Self {
        Self(text)
    }

    /// The id as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ProgramId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ProgramId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a program is in its life (`one_program.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Runnable now, or a worker is on it.
    Running,
    /// Parked: for a time, a retry, children, a person, a window, or its turn in a group.
    Waiting,
    /// Ended with an outcome.
    Succeeded,
    /// Ended with a reason.
    Failed,
    /// Ended by a cancel (or by a newer program superseding it).
    Canceled,
}

impl Status {
    /// The column value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    /// Parses the column value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "running" => Self::Running,
            "waiting" => Self::Waiting,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "canceled" => Self::Canceled,
            _ => return None,
        })
    }

    /// Whether the program has ended.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a waiting program waits (`one_program.wait_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    /// Until a time (`Wait { until: At(..) }`), or the next poll.
    Poll,
    /// Backing off before the failed step's next attempt.
    Retry,
    /// Until every child has ended.
    Children,
    /// A person must act (`StepError::NeedsHuman`); resumes on `wake`.
    Human,
    /// Until a maintenance window opens.
    Window,
    /// Behind the running program of its exclusivity group.
    Queued,
}

impl WaitReason {
    /// The column value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Retry => "retry",
            Self::Children => "children",
            Self::Human => "human",
            Self::Window => "window",
            Self::Queued => "queued",
        }
    }

    /// Parses the column value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "poll" => Self::Poll,
            "retry" => Self::Retry,
            "children" => Self::Children,
            "human" => Self::Human,
            "window" => Self::Window,
            "queued" => Self::Queued,
            _ => return None,
        })
    }
}

/// A step label. Labels name the step that runs next; `step` dispatches on [`crate::StepCx::label`].
pub type Label = Cow<'static, str>;

/// When a wait ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Until {
    /// At this instant.
    At(OffsetDateTime),
    /// At the window's next opening (decision 9a). Time spent waiting for it does not count toward
    /// the program's deadlines.
    Window(MaintenanceWindow),
}

/// What a step decided: the flow-control half of [`StepResult`] (decision 1).
///
/// A step must return one, so a step that ends without saying what comes next does not compile.
#[derive(Debug, Clone, PartialEq)]
pub enum Flow {
    /// Run `label` next, at once, under the same lease.
    Next(Label),
    /// Park, then run **the same label** again when the wait ends: at `until`, or earlier after
    /// `poll`, or when a signal arrives.
    Wait {
        /// When the wait ends.
        until: Until,
        /// Run the label again after this long even if `until` has not come (re-check a target).
        poll: Option<Duration>,
    },
    /// Park until every child has ended, then run **the same label** again; it reads the
    /// children's outcomes with [`crate::StepCx::children`]. A child that failed fails this
    /// program instead, unless it was started with [`crate::ChildOptions::handle_failure`].
    WaitChildren,
    /// Run another definition's steps on this row (decision 6a), then resume at `then` with its
    /// outcome in [`crate::StepCx::returned`].
    Call {
        /// The callee's kind.
        kind: &'static str,
        /// The callee's initial state.
        state: serde_json::Value,
        /// The caller's label to resume at.
        then: Label,
    },
    /// End: `succeeded` with this outcome (or the status compensation was running for).
    Done(serde_json::Value),
    /// End: `failed` with this reason, after the `on_fail` compensation if the definition has one.
    Fail(String),
}

impl Flow {
    /// `Next(label)`.
    pub fn next(label: impl Into<Label>) -> Self {
        Self::Next(label.into())
    }

    /// Wait until `at`, then run this label again.
    #[must_use]
    pub const fn until(at: OffsetDateTime) -> Self {
        Self::Wait {
            until: Until::At(at),
            poll: None,
        }
    }

    /// Wait `for_`, then run this label again.
    #[must_use]
    pub fn sleep(now: OffsetDateTime, for_: Duration) -> Self {
        Self::until(now + for_)
    }

    /// Wait for the window's next opening, then run this label again.
    #[must_use]
    pub const fn window(window: MaintenanceWindow) -> Self {
        Self::Wait {
            until: Until::Window(window),
            poll: None,
        }
    }

    /// `Done(outcome)`.
    ///
    /// # Errors
    /// [`StepError::Permanent`] when the outcome does not serialise.
    pub fn done(outcome: &impl Serialize) -> StepResult {
        Ok(Self::Done(serde_json::to_value(outcome)?))
    }

    /// `Fail(reason)`.
    pub fn fail(reason: impl Into<String>) -> Self {
        Self::Fail(reason.into())
    }

    /// Calls the definition `P` with `state`, resuming at `then`.
    ///
    /// # Errors
    /// [`StepError::Permanent`] when the state does not serialise.
    pub fn call<P: crate::Program>(state: &P::State, then: impl Into<Label>) -> StepResult {
        Ok(Self::Call {
            kind: P::KIND,
            state: serde_json::to_value(state)?,
            then: then.into(),
        })
    }

    /// The event-row kind for this flow.
    pub(crate) const fn event_kind(&self) -> &'static str {
        match self {
            Self::Next(_) => "next",
            Self::Wait { .. } | Self::WaitChildren => "wait",
            Self::Call { .. } => "call",
            Self::Done(_) => "done",
            Self::Fail(_) => "failed",
        }
    }
}

/// How a step failed (decision 8).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StepError {
    /// May work later: retried with jittered exponential back-off up to `max_attempts`.
    #[error("transient: {0}")]
    Transient(String),
    /// Will not work: the program fails now (after `on_fail`).
    #[error("permanent: {0}")]
    Permanent(String),
    /// A person must act: the program waits with this reason and resumes on `wake`.
    #[error("needs a person: {0}")]
    NeedsHuman(String),
}

impl StepError {
    /// A [`StepError::Transient`].
    pub fn transient(why: impl fmt::Display) -> Self {
        Self::Transient(why.to_string())
    }

    /// A [`StepError::Permanent`].
    pub fn permanent(why: impl fmt::Display) -> Self {
        Self::Permanent(why.to_string())
    }

    /// A [`StepError::NeedsHuman`].
    pub fn needs_human(why: impl fmt::Display) -> Self {
        Self::NeedsHuman(why.to_string())
    }

    /// The message, without the kind.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Transient(m) | Self::Permanent(m) | Self::NeedsHuman(m) => m,
        }
    }
}

/// `?` on the workspace error: what may succeed later is transient, the rest permanent.
impl From<OneError> for StepError {
    fn from(error: OneError) -> Self {
        if error.is_retryable() {
            Self::Transient(error.to_string())
        } else {
            Self::Permanent(error.to_string())
        }
    }
}

/// A database failure inside a step is worth another attempt.
impl From<sqlx::Error> for StepError {
    fn from(error: sqlx::Error) -> Self {
        Self::Transient(ever_one_db::error::describe(&error))
    }
}

impl From<ever_one_db::DbError> for StepError {
    fn from(error: ever_one_db::DbError) -> Self {
        Self::Transient(error.to_string())
    }
}

/// State or outcome that does not (de)serialise will not on the next attempt either.
impl From<serde_json::Error> for StepError {
    fn from(error: serde_json::Error) -> Self {
        Self::Permanent(format!("serialisation: {error}"))
    }
}

/// What a step returns: a [`Flow`], or a [`StepError`] (so `?` works on provider calls).
pub type StepResult = Result<Flow, StepError>;

/// What happens when a program starts while another holds its exclusivity group for the same
/// subject (decision 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnConflict {
    /// Wait behind the running one (deploy after deploy).
    Queue,
    /// End the running one at its next step boundary (running its `on_cancel`), drop the queued
    /// ones, then run (a delete, a user's cancel-and-redo).
    Supersede,
    /// Refuse to start.
    Refuse,
}

/// A semaphore a definition accepts (decision 5), and the permission an outside actor needs to
/// signal it. `permission: None` means only code (the engine, another program, a reconciler) may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignalSpec {
    /// The semaphore's name.
    pub name: &'static str,
    /// The permission token a person or key needs (checked in the program's workspace).
    pub permission: Option<&'static str>,
}

impl SignalSpec {
    /// A signal outside actors may send with `permission`.
    #[must_use]
    pub const fn new(name: &'static str, permission: &'static str) -> Self {
        Self {
            name,
            permission: Some(permission),
        }
    }

    /// A signal only code sends.
    #[must_use]
    pub const fn internal(name: &'static str) -> Self {
        Self {
            name,
            permission: None,
        }
    }
}

/// The built-in semaphore that cancels a program at its next step boundary.
pub const CANCEL: &str = "cancel";
/// The built-in semaphore a reconciler is signalled with on every desired-state change.
pub const CHECKUP: &str = "checkup";
/// The built-in semaphore that resumes a program waiting for a person or skips a window.
pub const WAKE: &str = "wake";
/// The engine's own semaphore: a newer program in the group superseded this one.
pub(crate) const SUPERSEDE: &str = "__supersede";

/// The longest a single step may run before it must `Wait` (decision 4b).
pub const MAX_STEP_BUDGET: Duration = Duration::from_mins(30);
/// The step budget when a definition names none (decision 4b).
pub const DEFAULT_STEP_BUDGET: Duration = Duration::from_mins(5);
/// Attempts per step when a definition names none (decision 8).
pub const DEFAULT_MAX_ATTEMPTS: u32 = 10;

/// What a definition declares about itself: everything the engine needs without running a step.
///
/// Build one from [`Spec::DEFAULT`]: `Spec { group: Some("resource-lifecycle"), ..Spec::DEFAULT }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// The first label.
    pub start: &'static str,
    /// The exclusivity group: one active program per (subject, group).
    pub group: Option<&'static str>,
    /// What a start does when the group is taken for the subject.
    pub on_conflict: OnConflict,
    /// The semaphores the program accepts. Signalling any other name is refused.
    pub signals: &'static [SignalSpec],
    /// The label that runs before the program ends `canceled`.
    pub on_cancel: Option<&'static str>,
    /// The label that runs before the program ends `failed`.
    pub on_fail: Option<&'static str>,
    /// Tries of one step before a transient failure fails the program.
    pub max_attempts: u32,
    /// The step budget (decision 4b).
    pub budget: Duration,
    /// Budgets for particular labels, each at most [`MAX_STEP_BUDGET`].
    pub label_budgets: &'static [(&'static str, Duration)],
    /// The soft deadline from the start: `program.overdue` once.
    pub deadline: Option<Duration>,
    /// The hard deadline from the start: the program fails `deadline_exceeded`.
    pub hard_deadline: Option<Duration>,
    /// Soft deadlines per label, from when the label began.
    pub label_deadlines: &'static [(&'static str, Duration)],
}

impl Spec {
    /// The defaults: label `start`, no group, five-minute steps, ten attempts, no deadlines.
    pub const DEFAULT: Self = Self {
        start: "start",
        group: None,
        on_conflict: OnConflict::Queue,
        signals: &[],
        on_cancel: None,
        on_fail: None,
        max_attempts: DEFAULT_MAX_ATTEMPTS,
        budget: DEFAULT_STEP_BUDGET,
        label_budgets: &[],
        deadline: None,
        hard_deadline: None,
        label_deadlines: &[],
    };

    /// The budget of `label`.
    #[must_use]
    pub fn budget_for(&self, label: &str) -> Duration {
        self.label_budgets
            .iter()
            .find(|(l, _)| *l == label)
            .map_or(self.budget, |(_, d)| *d)
    }

    /// The soft deadline of `label`, if it has one.
    #[must_use]
    pub fn label_deadline(&self, label: &str) -> Option<Duration> {
        self.label_deadlines
            .iter()
            .find(|(l, _)| *l == label)
            .map(|(_, d)| *d)
    }

    /// The declared signal `name`.
    #[must_use]
    pub fn signal(&self, name: &str) -> Option<&SignalSpec> {
        self.signals.iter().find(|s| s.name == name)
    }

    /// Whether the program accepts `name`.
    #[must_use]
    pub fn accepts(&self, name: &str) -> bool {
        self.signal(name).is_some()
    }

    /// Checks the declaration for mistakes a boot should refuse.
    ///
    /// # Errors
    /// A sentence naming the mistake.
    pub fn validate(&self) -> Result<(), String> {
        if self.start.is_empty() {
            return Err("the start label is empty".to_owned());
        }
        if self.max_attempts == 0 {
            return Err("max_attempts must be at least 1".to_owned());
        }
        for budget in std::iter::once(&self.budget).chain(self.label_budgets.iter().map(|(_, d)| d))
        {
            if budget.is_zero() || *budget > MAX_STEP_BUDGET {
                return Err(format!(
                    "a step budget must be between 1 s and 30 minutes (got {budget:?}); longer \
                     work waits"
                ));
            }
        }
        let mut names: Vec<&str> = self.signals.iter().map(|s| s.name).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        if names.len() != total {
            return Err("a signal is declared twice".to_owned());
        }
        if names.iter().any(|n| n.starts_with("__") || n.is_empty()) {
            return Err("signal names are non-empty and do not start with `__`".to_owned());
        }
        if let (Some(soft), Some(hard)) = (self.deadline, self.hard_deadline)
            && soft > hard
        {
            return Err("the soft deadline comes after the hard one".to_owned());
        }
        Ok(())
    }
}

impl Default for Spec {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// How a program is started.
#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    /// The workspace it belongs to (`None`: an installation program, staff only).
    pub workspace: Option<ever_one_core::WorkspaceId>,
    /// Who asked (`system`, or an account id), for the view and the audit trail.
    pub created_by: Option<String>,
    /// Override the definition's conflict policy for this start.
    pub on_conflict: Option<OnConflict>,
}

/// What a start did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The new program.
    pub id: ProgramId,
    /// Whether it waits behind a running program of its group.
    pub queued: bool,
    /// The program it superseded, if any.
    pub superseded: Option<ProgramId>,
}

/// How a child is started (decision 6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChildOptions {
    /// The parent reads this child's failure itself instead of failing with it.
    pub handle_failure: bool,
}

/// A child as its parent sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Child {
    /// Its id.
    pub id: ProgramId,
    /// Its kind.
    pub kind: String,
    /// Its subject.
    pub subject: Option<String>,
    /// Where it is.
    pub status: Status,
    /// Its outcome, once succeeded (or the reason, once failed).
    pub outcome: Option<serde_json::Value>,
    /// Its last error.
    pub last_error: Option<String>,
}

/// What a callee returned to its caller's `then` step (decision 6a).
#[derive(Debug, Clone, PartialEq)]
pub enum Returned {
    /// The callee's `Done` outcome.
    Done(serde_json::Value),
    /// The callee's failure reason.
    Failed(String),
}
