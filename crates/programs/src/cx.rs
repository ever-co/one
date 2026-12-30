//! What a step sees and may do: [`StepCx`].

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ever_one_core::{Clock, PendingEvent, Principal, WorkspaceId};
use ever_one_db::PgPool;
use serde::de::DeserializeOwned;
use sqlx::{PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::lease::StepLease;

use crate::definition::{Program, owner_of};
use crate::engine::{Engine, NewProgram};
use crate::model::{Child, ChildOptions, ProgramId, Returned, StartOptions, Status, StepError};
use crate::store::{self, sql};

/// The facts of the row a step runs on (copied at the step boundary).
#[derive(Debug, Clone)]
pub(crate) struct Facts {
    pub(crate) id: ProgramId,
    pub(crate) kind: String,
    pub(crate) active_kind: String,
    pub(crate) subject: Option<String>,
    pub(crate) workspace: Option<String>,
    pub(crate) label: String,
    pub(crate) attempt: u32,
    pub(crate) step_seq: i64,
    pub(crate) returned: Option<Returned>,
    pub(crate) window_end: Option<OffsetDateTime>,
    pub(crate) woken: bool,
    /// While the program ends through its compensation label: how it ends and why.
    pub(crate) ending: Option<(Status, Option<String>)>,
}

/// What a step may use while it runs: the program's facts, its semaphores, a transaction that
/// commits with the step's transition, children, signals, events and the clock.
///
/// **No transaction is open across a step's network calls** (the handover's rule): [`StepCx::tx`]
/// begins one on first use, so make outbound calls first and write afterwards. Reads that need no
/// transaction go through [`StepCx::pool`].
pub struct StepCx<'a> {
    engine: &'a Engine,
    /// The owner plugin's pool (spec 010): what the step writes, it writes as its plugin.
    pool: PgPool,
    facts: &'a Facts,
    owner: &'a str,
    lost: &'a CancellationToken,
    lifetime: OnceLock<Arc<()>>,
    now: OffsetDateTime,
    budget_until: tokio::time::Instant,
    tx: Option<Transaction<'static, Postgres>>,
    /// Counts at the step's start, less what the engine already consumed.
    pending: BTreeMap<String, i32>,
    taken: BTreeMap<String, i32>,
    events: Vec<PendingEvent>,
    notify: Vec<ProgramId>,
}

/// What a finished step leaves for the commit.
pub(crate) struct Parts {
    pub(crate) tx: Option<Transaction<'static, Postgres>>,
    pub(crate) taken: BTreeMap<String, i32>,
    pub(crate) events: Vec<PendingEvent>,
    pub(crate) notify: Vec<ProgramId>,
}

impl<'a> StepCx<'a> {
    pub(crate) fn new(
        engine: &'a Engine,
        facts: &'a Facts,
        owner: &'a str,
        lost: &'a CancellationToken,
        pending: BTreeMap<String, i32>,
        now: OffsetDateTime,
        budget: Duration,
    ) -> Self {
        Self {
            pool: engine.pool_for(owner_of(&facts.active_kind)),
            engine,
            facts,
            owner,
            lost,
            lifetime: OnceLock::new(),
            now,
            budget_until: tokio::time::Instant::now() + budget,
            tx: None,
            pending,
            taken: BTreeMap::new(),
            events: Vec::new(),
            notify: Vec::new(),
        }
    }

    pub(crate) fn into_parts(self) -> Parts {
        Parts {
            tx: self.tx,
            taken: self.taken,
            events: self.events,
            notify: self.notify,
        }
    }

    /// A read-only check for an adapter which must revalidate this claim after
    /// waiting on external work. A saved handle stops working when this step
    /// returns, even if the worker drives the next step under the same claim.
    #[must_use]
    pub fn lease(&self) -> StepLease {
        StepLease::new(
            self.engine,
            self.facts,
            self.owner,
            self.lost,
            self.budget_until,
            self.lifetime.get_or_init(Arc::default),
        )
    }

    /// The program's id.
    #[must_use]
    pub fn id(&self) -> &ProgramId {
        &self.facts.id
    }

    /// The program's (root) kind.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.facts.kind
    }

    /// The definition this step belongs to (a callee's inside a call).
    #[must_use]
    pub fn active_kind(&self) -> &str {
        &self.facts.active_kind
    }

    /// What the program acts on.
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        self.facts.subject.as_deref()
    }

    /// The program's workspace.
    #[must_use]
    pub fn workspace(&self) -> Option<WorkspaceId> {
        self.facts
            .workspace
            .as_deref()
            .and_then(|w| WorkspaceId::from_str(w).ok())
    }

    /// The step to run: dispatch on it.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.facts.label
    }

    /// Which try of this step this is (1 for the first).
    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.facts.attempt
    }

    /// Now, by the engine's clock (taken at the step boundary).
    #[must_use]
    pub const fn now(&self) -> OffsetDateTime {
        self.now
    }

    /// While the program ends (its `on_cancel` or `on_fail` label runs, decision 10): the status it
    /// ends with and why (`"hard deadline"`, the failing step's error, ...). `None` in an ordinary
    /// step. Read it here, not from the row: the compensation can run in the same turn that
    /// decided to end, before anything is committed.
    #[must_use]
    pub fn ending(&self) -> Option<(Status, Option<&str>)> {
        self.facts
            .ending
            .as_ref()
            .map(|(status, reason)| (*status, reason.as_deref()))
    }

    /// The engine's clock, for a step that waits on something within its budget.
    #[must_use]
    pub fn clock(&self) -> &dyn Clock {
        self.engine.inner.clock.as_ref()
    }

    /// The key an external side effect is made idempotent by (decision 3):
    /// `<program id>:<label>:<step counter>`. A retried or re-run step gets the same key; the next
    /// step, or the same label run again after a `Wait`, gets another.
    #[must_use]
    pub fn idempotency_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.facts.id, self.facts.label, self.facts.step_seq
        )
    }

    /// How long the step may still run (decision 4b): give outbound calls at most this as their
    /// timeout. At zero the step is dropped and nothing it wrote commits.
    #[must_use]
    pub fn budget_left(&self) -> Duration {
        self.budget_until
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// After a maintenance-window wait (decision 9a): how long the opening still lasts. `Some`
    /// means the step may run now; a `wake` that skipped the window leaves the gate open for the
    /// rest of the program. `None` outside a window.
    #[must_use]
    pub fn window_left(&self) -> Option<Duration> {
        let end = self.facts.window_end?;
        let left = end - self.now;
        (left.is_positive()).then(|| left.unsigned_abs())
    }

    /// Whether a `wake` resumed this step: a person answered its `NeedsHuman` (or skipped a
    /// maintenance window). The step that asked runs again; this is how it knows it was answered.
    #[must_use]
    pub const fn woken(&self) -> bool {
        self.facts.woken
    }

    /// What a callee returned, in the caller's `then` step (decision 6a).
    #[must_use]
    pub const fn returned(&self) -> Option<&Returned> {
        self.facts.returned.as_ref()
    }

    /// The callee's `Done` outcome as `T`.
    ///
    /// # Errors
    /// [`StepError::Permanent`] when nothing was returned, the callee failed (its reason), or the
    /// outcome is not a `T`.
    pub fn returned_as<T: DeserializeOwned>(&self) -> Result<T, StepError> {
        match self.returned() {
            Some(Returned::Done(v)) => Ok(serde_json::from_value(v.clone())?),
            Some(Returned::Failed(why)) => Err(StepError::Permanent(why.clone())),
            None => Err(StepError::permanent("no call returned to this step")),
        }
    }

    /// How many `name` signals are waiting for this step (as of its start).
    #[must_use]
    pub fn pending(&self, name: &str) -> u32 {
        self.pending
            .get(name)
            .map_or(0, |n| u32::try_from(*n).unwrap_or(0))
    }

    /// Consumes one `name` signal, if one was waiting when the step began (decision 5). The
    /// semaphore is decremented only if the step commits, and only by what it took, so a signal
    /// that arrives during the step stays for the next boundary.
    pub fn take(&mut self, name: &str) -> bool {
        match self.pending.get_mut(name) {
            Some(n) if *n > 0 => {
                *n -= 1;
                *self.taken.entry(name.to_owned()).or_default() += 1;
                true
            }
            _ => false,
        }
    }

    /// The pool, for reads that need no transaction.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The step's transaction, begun on first use: what the step writes here commits together
    /// with its transition, its events and its audit rows, or not at all.
    ///
    /// # Errors
    /// [`StepError::Transient`] when no transaction can be begun.
    pub async fn tx(&mut self) -> Result<&mut PgConnection, StepError> {
        if self.tx.is_none() {
            self.tx = Some(self.pool.begin().await?);
        }
        match self.tx.as_mut() {
            Some(tx) => Ok(&mut **tx),
            None => Err(StepError::transient("no transaction")),
        }
    }

    /// Starts a child program in the step's transaction (decision 6). By default a child that
    /// fails fails this program; [`ChildOptions::handle_failure`] leaves it to the step.
    ///
    /// # Errors
    /// [`StepError::Permanent`] when `P` is not registered or its group refuses the start.
    pub async fn start_child<P: Program>(
        &mut self,
        subject: Option<&str>,
        state: &P::State,
        options: ChildOptions,
    ) -> Result<ProgramId, StepError> {
        let state = serde_json::to_value(state)?;
        let engine = self.engine;
        let definition = engine
            .definition(P::KIND)
            .ok_or_else(|| StepError::permanent(format!("program kind `{}`", P::KIND)))?;
        let parent = self.facts.id.clone();
        let workspace = self.workspace();
        let created_by = Some(self.facts.id.to_string());
        let conn = self.tx().await?;
        let started = engine
            .insert(
                conn,
                NewProgram {
                    definition: definition.as_ref(),
                    subject,
                    state,
                    options: StartOptions {
                        workspace,
                        created_by,
                        on_conflict: None,
                    },
                    parent: Some((&parent, options)),
                },
            )
            .await
            .map_err(StepError::from)?;
        Ok(started.id)
    }

    /// This program's children with their status and outcome, oldest first.
    ///
    /// # Errors
    /// [`StepError::Transient`] when they cannot be read.
    pub async fn children(&mut self) -> Result<Vec<Child>, StepError> {
        let id = self.facts.id.clone();
        if let Some(tx) = self.tx.as_mut() {
            return Ok(store::children(tx, &id).await?);
        }
        let mut conn = self.pool.acquire().await.map_err(sql)?;
        Ok(store::children(&mut conn, &id).await?)
    }

    /// Signals another program in the step's transaction.
    ///
    /// # Errors
    /// [`StepError::Permanent`] when the program does not exist or does not accept `name`.
    pub async fn signal(&mut self, program: &ProgramId, name: &str) -> Result<(), StepError> {
        let engine = self.engine;
        let conn = self.tx().await?;
        engine
            .signal(conn, program, name)
            .await
            .map_err(StepError::from)?;
        self.notify.push(program.clone());
        Ok(())
    }

    /// Publishes an event when the step commits (the outbox, in the step's transaction).
    pub fn emit(&mut self, event: PendingEvent) {
        self.events.push(event);
    }

    /// Writes an audit row in the step's transaction, as the platform, in the program's
    /// workspace, targeting the program's subject (or the program).
    ///
    /// # Errors
    /// [`StepError::Transient`] when it cannot be written.
    pub async fn audit(&mut self, action: &str, data: serde_json::Value) -> Result<(), StepError> {
        let target = self
            .facts
            .subject
            .clone()
            .unwrap_or_else(|| self.facts.id.to_string());
        let workspace = self.workspace();
        let actor = Principal::System;
        let conn = self.tx().await?;
        let mut entry = ever_one_audit::Entry::new(&actor, action)
            .target(target)
            .data(data);
        if let Some(w) = workspace {
            entry = entry.in_workspace(w);
        }
        ever_one_audit::record(conn, &entry).await?;
        Ok(())
    }
}
