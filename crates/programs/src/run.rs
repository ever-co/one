//! Running programs: claim under a lease, take a step, commit its transition (decisions 3–10).
//!
//! One boundary, in order:
//!
//! 1. **Snapshot** the semaphores and `signal_seq` (one statement).
//! 2. **Engine decisions** that need no step: a cancel or a superseding start (compensation), a
//!    wait that is not over (children still running, no `wake` yet, the window not open or too
//!    short), the hard deadline, the soft deadlines' `program.overdue`.
//! 3. **The step**, under its budget and the lease's heartbeat, with no transaction open until the
//!    step asks for one.
//! 4. **The commit**: the row under `FOR UPDATE`, the lease checked, the taken semaphores
//!    decremented by what was taken, the transition, the timeline row, the outbox events, the
//!    wake-ups — one transaction with the step's own writes.

use std::collections::BTreeMap;
use std::time::Duration;

use ever_one_core::{OneError, PendingEvent};
use serde_json::json;
use sqlx::{Postgres, Row as _, Transaction};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::cx::{Facts, StepCx};
use crate::definition::ErasedProgram;
use crate::engine::{Engine, transition_event};
use crate::hooks::Point;
use crate::model::{
    CANCEL, Flow, ProgramId, Returned, SUPERSEDE, Spec, Status, StepError, Until, WAKE, WaitReason,
};
use crate::store::{self, EventRow, FAR, Frame, Row, sql, topic_for};
use crate::window::MaintenanceWindow;

/// The first retry waits about this long (decision 8).
pub const BACKOFF_BASE: Duration = Duration::from_secs(2);
/// No retry waits longer than this.
pub const BACKOFF_CAP: Duration = Duration::from_mins(5);

/// The wait before the retry that follows failure number `failures` (1 for the first): doubling
/// from [`BACKOFF_BASE`], capped at [`BACKOFF_CAP`], with "equal jitter" (half fixed, half spread
/// by the program id and the failure count, so a burst of failures does not retry in lockstep and
/// a test can still predict the bounds).
#[must_use]
pub fn backoff(id: &ProgramId, failures: i32) -> Duration {
    let exponent = u32::try_from(failures.saturating_sub(1).clamp(0, 30)).unwrap_or(30);
    let full = BACKOFF_BASE
        .checked_mul(2_u32.saturating_pow(exponent))
        .unwrap_or(BACKOFF_CAP)
        .min(BACKOFF_CAP);
    let half = full / 2;
    // FNV-1a over the id and the count: deterministic, spread.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.as_str().bytes().chain(failures.to_le_bytes()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let spread = u64::try_from(half.as_millis()).unwrap_or(u64::MAX).max(1);
    half + Duration::from_millis(hash % spread)
}

/// Why a drive stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Parked: waiting for a time, children, a person, a window or its turn.
    Parked,
    /// Ended.
    Ended,
    /// The lease was lost (or another worker holds the program): nothing committed.
    Lost,
    /// A fault-injection hook "killed" the worker.
    Crashed,
    /// A storage failure; the program is released for a later attempt.
    Error,
}

/// The semaphores of one boundary: the snapshot, and what the engine consumed from it.
struct Sems {
    counts: BTreeMap<String, i32>,
    taken: BTreeMap<String, i32>,
}

impl Sems {
    fn take(&mut self, name: &str) -> bool {
        match self.counts.get_mut(name) {
            Some(n) if *n > 0 => {
                *n -= 1;
                *self.taken.entry(name.to_owned()).or_default() += 1;
                true
            }
            _ => false,
        }
    }
}

/// What step 2 decided.
enum Pre {
    /// Run the step at the (possibly new) label.
    Run,
    /// Commit what was decided; no step runs.
    Commit,
}

/// One boundary's change to a row, and everything its commit writes.
struct Change {
    row: Row,
    /// The label the boundary began at (what a step ran, what the hooks name).
    ran: String,
    /// The definition that ran (whose plugin's pool the commit runs on).
    ran_kind: String,
    now: OffsetDateTime,
    snapshot_seq: i64,
    events: Vec<EventRow>,
    outbox: Vec<PendingEvent>,
    notify: Vec<ProgramId>,
    ended: bool,
    started_at: OffsetDateTime,
    /// A `wake` resumed this boundary (a person answered, or skipped a window).
    woken: bool,
    /// What subscribers last saw: a boundary that changes none of it (no step committed, nothing
    /// moved: a re-park for a page or a signal the wait ignores) publishes no transition.
    seen: (Status, String, String, i32, Option<WaitReason>, i64),
}

impl Change {
    fn new(row: Row, now: OffsetDateTime, snapshot_seq: i64) -> Self {
        Self {
            ran: row.label.clone(),
            ran_kind: row.active_kind.clone(),
            seen: (
                row.status,
                row.label.clone(),
                row.active_kind.clone(),
                row.attempts,
                row.wait_reason,
                row.step_seq,
            ),
            row,
            now,
            snapshot_seq,
            events: Vec::new(),
            outbox: Vec::new(),
            notify: Vec::new(),
            ended: false,
            started_at: now,
            woken: false,
        }
    }

    /// Whether subscribers would see a difference.
    fn visible(&self) -> bool {
        let r = &self.row;
        self.ended
            || self.seen
                != (
                    r.status,
                    r.label.clone(),
                    r.active_kind.clone(),
                    r.attempts,
                    r.wait_reason,
                    r.step_seq,
                )
    }

    fn event(&mut self, label: String, kind: &'static str, attempt: i32, message: Option<String>) {
        self.events.push(EventRow {
            seq: self.row.step_seq,
            label,
            kind,
            status: self.row.status,
            attempt,
            message,
            started_at: Some(self.started_at),
        });
    }

    fn page(&mut self, event_type: &str, kind: &'static str, label: String) {
        let row = &self.row;
        self.outbox.push(PendingEvent::new(
            topic_for(row.workspace_id.as_deref()),
            event_type,
            json!({
                "id": row.id.as_str(),
                "kind": row.kind,
                "subject": row.subject,
                "label": label,
            }),
        ));
        self.events.push(EventRow {
            seq: self.row.step_seq,
            label,
            kind,
            status: self.row.status,
            attempt: self.row.attempts,
            message: None,
            started_at: None,
        });
    }

    /// Closes an open `program.overdue` (decision 15a).
    fn recover(&mut self) {
        if let Some(label) = self.row.overdue_label.take() {
            self.page("program.recovered", "recovered", label);
        }
    }

    /// Raises `program.overdue` once per (program, label).
    fn overdue(&mut self) {
        if self.row.overdue_label.as_deref() == Some(self.row.label.as_str()) {
            return;
        }
        self.recover();
        self.row.overdue_label = Some(self.row.label.clone());
        let label = self.row.label.clone();
        self.page("program.overdue", "overdue", label);
    }

    /// The soft deadlines: the program's (once) and the label's (once per label).
    fn check_deadlines(&mut self, spec: Option<&Spec>) {
        let now = self.now;
        if !self.row.overdue_sent && self.row.deadline_at.is_some_and(|d| d <= now) {
            self.row.overdue_sent = true;
            self.overdue();
        }
        if let Some(d) = spec.and_then(|s| s.label_deadline(&self.row.label))
            && self.row.label_started_at + d <= now
        {
            self.overdue();
        }
    }

    /// When a parked program must be looked at again: its wake-up, or a deadline before it.
    fn park_time(&self, wake: Option<OffsetDateTime>, spec: Option<&Spec>) -> OffsetDateTime {
        let row = &self.row;
        let mut at = wake.unwrap_or(FAR);
        if !row.overdue_sent
            && let Some(d) = row.deadline_at
        {
            at = at.min(d);
        }
        if row.ending.is_none()
            && let Some(h) = row.hard_deadline_at
        {
            at = at.min(h);
        }
        if row.overdue_label.as_deref() != Some(row.label.as_str())
            && let Some(d) = spec.and_then(|s| s.label_deadline(&row.label))
        {
            at = at.min(row.label_started_at + d);
        }
        at.max(self.now)
    }

    fn release(&mut self) {
        self.row.lease_owner = None;
        self.row.lease_until = None;
    }

    /// Parks with `reason`, deadlines counted unless it is a window.
    fn park(&mut self, reason: WaitReason, wake: Option<OffsetDateTime>, spec: Option<&Spec>) {
        self.row.status = Status::Waiting;
        self.row.wait_reason = Some(reason);
        if self.row.waiting_since.is_none() {
            self.row.waiting_since = Some(self.now);
        }
        self.row.wait_until = match reason {
            WaitReason::Poll | WaitReason::Retry => wake,
            _ => None,
        };
        self.row.next_run_at = if reason == WaitReason::Window {
            wake.unwrap_or(FAR).max(self.now)
        } else {
            self.park_time(wake, spec)
        };
        self.release();
    }

    /// Runnable at once (the lease is kept by the commit).
    fn run_now(&mut self) {
        self.row.status = Status::Running;
        self.row.wait_reason = None;
        self.row.waiting_since = None;
        self.row.wait_until = None;
        self.row.next_run_at = self.now;
    }

    /// A step finished: the next one gets a fresh key and fresh attempts.
    fn step_done(&mut self) {
        self.row.step_seq += 1;
        self.row.attempts = 0;
        self.row.last_error = None;
    }

    /// Moves to another label. What a callee returned and the window opening a step ran in
    /// belong to the label they were given to (a `then` step that waits still reads them).
    fn label_to(&mut self, label: String) {
        if label != self.row.label {
            self.recover();
            self.row.label = label;
            self.row.label_started_at = self.now;
            self.row.returned = None;
            self.row.window_end = None;
            self.row.wait_window = None;
        }
    }

    /// Ends the program now.
    fn end(&mut self, status: Status, outcome: Option<serde_json::Value>) {
        self.recover();
        self.row.status = status;
        self.row.ending = None;
        self.row.wait_reason = None;
        self.row.waiting_since = None;
        self.row.wait_window = None;
        self.row.window_end = None;
        self.row.queued_group = None;
        self.row.ended_at = Some(self.now);
        if outcome.is_some() {
            self.row.outcome = outcome;
        }
        if status == Status::Failed && self.row.last_error.is_none() {
            // After a compensation's own successful step: the failure is still the reason.
            self.row.last_error = self
                .row
                .outcome
                .as_ref()
                .and_then(|o| o.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
        }
        self.release();
        self.ended = true;
    }

    /// Starts ending with `status`: runs the root's compensation label first if it declares one
    /// (decision 10), else ends at once.
    fn begin_end(&mut self, status: Status, reason: &str, root: Option<&Spec>) -> Pre {
        let compensation = root.and_then(|s| match status {
            Status::Canceled => s.on_cancel,
            _ => s.on_fail,
        });
        // Inside a call the row holds the callee's state; the root's is the first frame's.
        if let Some(root_frame) = self.row.frames.first() {
            self.row.state = root_frame.state.clone();
        }
        self.row.frames.clear();
        self.row.returned = None;
        self.row.active_kind = self.row.kind.clone();
        self.row.outcome = Some(json!({ "reason": reason }));
        if status == Status::Failed {
            self.row.last_error = Some(reason.to_owned());
        }
        let kind = if status == Status::Canceled {
            "canceled"
        } else {
            "failed"
        };
        let label = self.row.label.clone();
        if let Some(compensation) = compensation {
            self.row.ending = Some(status);
            self.row.step_seq += 1;
            self.row.attempts = 0;
            self.label_to(compensation.to_owned());
            self.run_now();
            self.event(label, kind, 0, Some(format!("{reason}: compensating")));
            Pre::Run
        } else {
            self.end(status, None);
            self.event(label, kind, 0, Some(reason.to_owned()));
            Pre::Commit
        }
    }

    /// Back from a window wait: the waited time does not count toward the deadlines (9a).
    fn resume_from_window(&mut self, window_end: OffsetDateTime) {
        if let Some(since) = self.row.waiting_since {
            let waited = self.now - since;
            if waited.is_positive() {
                self.row.deadline_at = self.row.deadline_at.map(|d| d + waited);
                self.row.hard_deadline_at = self.row.hard_deadline_at.map(|d| d + waited);
                self.row.label_started_at += waited;
            }
        }
        self.row.window_end = Some(window_end);
        self.run_now();
    }

    /// Whether the step at this label already holds an opening of `window` that fits `need`.
    fn in_opening(&self, window: &MaintenanceWindow, need: time::Duration) -> bool {
        self.row
            .window_end
            .is_some_and(|end| end - self.now >= need)
            && self.row.wait_window == serde_json::to_value(window).ok()
    }
}

/// Renews the lease every heartbeat while a program is driven; cancels the token the moment a
/// renewal fails (decision 4b: a lease is never used after it expired).
struct LeaseWatch {
    lost: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl LeaseWatch {
    fn start(engine: &Engine, id: &ProgramId, owner: &str) -> Self {
        let lost = CancellationToken::new();
        let task = {
            let (engine, id, lost, owner) =
                (engine.clone(), id.clone(), lost.clone(), owner.to_owned());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(engine.inner.heartbeat).await;
                    if engine.inner.faults.ignore_lease {
                        continue;
                    }
                    match engine.renew(&id, &owner).await {
                        Ok(true) => {}
                        Ok(false) => {
                            tracing::warn!(program = %id, "programs: lease lost; dropping the step");
                            lost.cancel();
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(program = %id, %error, "programs: heartbeat failed; dropping the step");
                            lost.cancel();
                            return;
                        }
                    }
                }
            })
        };
        Self { lost, task }
    }
}

impl Drop for LeaseWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const CLAIM: &str = "WITH c AS (
        SELECT id, lease_owner AS prior_owner, next_run_at AS due FROM one_program
         WHERE status IN ('running', 'waiting') AND next_run_at <= $3
           AND (lease_until IS NULL OR lease_until < $3 OR $5)
           AND kind = ANY($4)
           AND (wait_reason IS NULL OR wait_reason <> 'queued')
           AND ($6::text IS NULL OR id = $6)
         ORDER BY next_run_at, id
         FOR UPDATE SKIP LOCKED LIMIT 1)
    UPDATE one_program p SET lease_owner = $1, lease_until = $2, updated_at = $3
      FROM c WHERE p.id = c.id
    RETURNING p.*, c.prior_owner, c.due";

/// A claimed program, with what the claim saw (for the lease metrics).
pub(crate) struct Claimed {
    pub(crate) row: Row,
    /// The worker whose lease had expired, if it was taken over.
    pub(crate) expired_from: Option<String>,
    /// When it was due.
    pub(crate) due: OffsetDateTime,
}

impl Engine {
    async fn claim(&self, only: Option<&ProgramId>) -> Result<Option<Claimed>, OneError> {
        let now = self.now();
        let kinds = self.kinds();
        if kinds.is_empty() {
            return Ok(None);
        }
        // A lease names the drive, not only the worker: a process can never run one program
        // twice at once, even if it re-claims a program whose lease it let expire.
        let owner = format!("{}:{}", self.inner.worker, ulid::Ulid::new());
        let row = sqlx::query(CLAIM)
            .bind(&owner)
            .bind(now + self.inner.lease)
            .bind(now)
            .bind(&kinds)
            .bind(self.inner.faults.ignore_lease)
            .bind(only.map(ProgramId::as_str))
            .fetch_optional(&self.inner.pool)
            .await
            .map_err(sql)?;
        row.map(|r| {
            Ok(Claimed {
                row: Row::from_pg(&r)?,
                expired_from: r.try_get("prior_owner").map_err(sql)?,
                due: r.try_get("due").map_err(sql)?,
            })
        })
        .transpose()
    }

    /// Claims the most overdue program this worker runs, if one is due.
    ///
    /// # Errors
    /// A storage failure.
    pub(crate) async fn claim_due(&self) -> Result<Option<Claimed>, OneError> {
        self.claim(None).await
    }

    /// Claims one program by id, if it is due and nobody holds it.
    ///
    /// # Errors
    /// A storage failure.
    pub(crate) async fn claim_id(&self, id: &ProgramId) -> Result<Option<Claimed>, OneError> {
        self.claim(Some(id)).await
    }

    /// Renews a drive's lease on a program; `false` when it is no longer that drive's.
    async fn renew(&self, id: &ProgramId, owner: &str) -> Result<bool, OneError> {
        let now = self.now();
        let r = sqlx::query(
            "UPDATE one_program SET lease_until = $3
              WHERE id = $1 AND lease_owner = $2 AND lease_until > $4",
        )
        .bind(id.as_str())
        .bind(owner)
        .bind(now + self.inner.lease)
        .bind(now)
        .execute(&self.inner.pool)
        .await
        .map_err(sql)?;
        Ok(r.rows_affected() == 1)
    }

    /// Lets go of a program after a storage failure, a little later than now.
    async fn release_after_error(&self, id: &ProgramId, owner: &str) {
        let later = self.now() + Duration::from_secs(5);
        if let Err(error) = sqlx::query(
            "UPDATE one_program SET lease_owner = NULL, lease_until = NULL,
                    next_run_at = GREATEST(next_run_at, $3)
              WHERE id = $1 AND lease_owner = $2",
        )
        .bind(id.as_str())
        .bind(owner)
        .bind(later)
        .execute(&self.inner.pool)
        .await
        {
            tracing::warn!(program = %id, %error, "programs: releasing after an error");
        }
    }

    /// Claims and drives every due program, one after another, until none is due (at most
    /// `limit` drives). What the harness and the job handler use; the worker loop drives
    /// concurrently.
    ///
    /// # Errors
    /// A storage failure while claiming.
    pub async fn run_due(&self, limit: usize) -> Result<usize, OneError> {
        let mut n = 0;
        while n < limit {
            let Some(claimed) = self.claim_due().await? else {
                break;
            };
            self.drive(claimed).await;
            n += 1;
        }
        Ok(n)
    }

    /// Runs one program now if it is due and free (the `programs.run` job, a notification).
    ///
    /// # Errors
    /// A storage failure while claiming.
    pub async fn run_program(&self, id: &ProgramId) -> Result<Option<Stop>, OneError> {
        match self.claim_id(id).await? {
            Some(claimed) => Ok(Some(self.drive(claimed).await)),
            None => Ok(None),
        }
    }

    /// Drives a claimed program until it parks, ends, or the lease is lost.
    pub(crate) async fn drive(&self, claimed: Claimed) -> Stop {
        let delay = self.now() - claimed.due;
        self.inner
            .measures
            .lease_delay
            .observe(if delay.is_positive() {
                delay.unsigned_abs()
            } else {
                std::time::Duration::ZERO
            });
        if claimed.expired_from.is_some() {
            self.inner
                .measures
                .leases_expired
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(prior) = &claimed.expired_from {
            tracing::info!(program = %claimed.row.id, prior, "programs: took over an expired lease");
        }
        tracing::debug!(program = %claimed.row.id, waited = %(self.now() - claimed.due), "programs: claimed");
        let mut row = claimed.row;
        let owner = row.lease_owner.clone().unwrap_or_default();
        let watch = LeaseWatch::start(self, &row.id, &owner);
        loop {
            match self.turn(&mut row, &owner, &watch.lost).await {
                Ok(None) => {}
                Ok(Some(stop)) => return stop,
                Err(error) => {
                    tracing::warn!(program = %row.id, kind = %row.kind, %error, "programs: a step boundary failed");
                    self.release_after_error(&row.id, &owner).await;
                    return Stop::Error;
                }
            }
        }
    }

    /// One step boundary. `None`: the program keeps running under this lease.
    #[allow(
        clippy::too_many_lines,
        reason = "the boundary of the module docs, in order"
    )]
    async fn turn(
        &self,
        row: &mut Row,
        owner: &str,
        lost: &CancellationToken,
    ) -> Result<Option<Stop>, OneError> {
        let inner = &self.inner;
        if inner
            .hooks
            .at(Point::BeforeStep, &row.id, &row.label)
            .is_err()
        {
            return Ok(Some(Stop::Crashed));
        }
        let now = self.now();
        let (snapshot_seq, counts) = {
            let mut conn = inner.pool.acquire().await.map_err(sql)?;
            store::snapshot(&mut conn, &row.id).await?
        };
        let mut sems = Sems {
            counts,
            taken: BTreeMap::new(),
        };
        let mut ch = Change::new(row.clone(), now, snapshot_seq);
        let root = inner.registry.get(&row.kind);
        let active = inner.registry.get(&row.active_kind);

        let pre = self
            .before_step(&mut ch, root.as_deref(), active.as_deref(), &mut sems)
            .await?;
        // A `wake` ends a wait for a person or a window; any other is spent here, so a stray
        // one never ends a later wait nobody asked to skip.
        while sems.take(WAKE) {}
        if let Pre::Commit = pre {
            return self.commit(row, owner, lost, ch, None, sems.taken).await;
        }
        // Compensation may have moved the active frame back to the root.
        let active = inner.registry.get(&ch.row.active_kind);
        let Some(definition) = active else {
            ch.end(Status::Failed, Some(json!({ "reason": "unknown kind" })));
            return self.commit(row, owner, lost, ch, None, sems.taken).await;
        };
        let spec = definition.spec().clone();
        let facts = Facts {
            id: ch.row.id.clone(),
            kind: ch.row.kind.clone(),
            active_kind: ch.row.active_kind.clone(),
            subject: ch.row.subject.clone(),
            workspace: ch.row.workspace_id.clone(),
            label: ch.row.label.clone(),
            attempt: u32::try_from(ch.row.attempts.saturating_add(1)).unwrap_or(1),
            step_seq: ch.row.step_seq,
            returned: ch.row.returned.clone(),
            window_end: ch.row.window_end,
            woken: ch.woken,
            ending: ch.row.ending.map(|status| {
                let reason = ch
                    .row
                    .outcome
                    .as_ref()
                    .and_then(|o| o.get("reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                (status, reason)
            }),
        };
        let budget = spec.budget_for(&facts.label);
        let mut state = ch.row.state.clone();
        let stepped = std::time::Instant::now();
        let outcome = {
            let mut cx = StepCx::new(self, &facts, owner, lost, sems.counts.clone(), now, budget);
            // A panicking step is a transient failure, counted like any other (not a dead worker
            // whose lease must expire, retried for ever).
            let step = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
                definition.step(&mut cx, &mut state),
            ));
            let ran = tokio::select! {
                r = tokio::time::timeout(budget, step) => Some(r.map(|r| {
                    r.unwrap_or_else(|panic| {
                        // The payload may quote a value the step held (a secret): it goes to the
                        // server's log, never into the program's last error, which whoever may
                        // read programs sees.
                        tracing::error!(
                            program = %facts.id,
                            label = %facts.label,
                            panic = %panic_message(panic.as_ref()),
                            "programs: a step panicked"
                        );
                        Err(StepError::transient("the step panicked"))
                    })
                })),
                () = lost.cancelled() => None,
            };
            ran.map(|r| (r, cx.into_parts()))
        };
        inner
            .measures
            .step(&facts.active_kind, &facts.label, stepped.elapsed());
        let Some((result, parts)) = outcome else {
            return Ok(Some(Stop::Lost));
        };
        if inner
            .hooks
            .at(Point::BeforeCommit, &facts.id, &facts.label)
            .is_err()
        {
            return Ok(Some(Stop::Crashed));
        }
        let root_spec = root.as_deref().map(|r| r.spec().clone());
        match result {
            Ok(Ok(flow)) => {
                ch.row.state = state;
                let mut taken = sems.taken;
                for (name, n) in parts.taken {
                    *taken.entry(name).or_default() += n;
                }
                ch.outbox.extend(parts.events);
                ch.notify.extend(parts.notify);
                self.apply_flow(&mut ch, flow, &spec, root_spec.as_ref());
                self.commit(row, owner, lost, ch, parts.tx, taken).await
            }
            Ok(Err(error)) => {
                drop(parts.tx);
                apply_error(&mut ch, error, &spec, root_spec.as_ref());
                self.commit(row, owner, lost, ch, None, sems.taken).await
            }
            Err(_elapsed) => {
                // Over budget: the future is dropped and nothing it wrote commits (4b).
                drop(parts.tx);
                apply_error(
                    &mut ch,
                    StepError::transient(format!("the step ran past its budget of {budget:?}")),
                    &spec,
                    root_spec.as_ref(),
                );
                self.commit(row, owner, lost, ch, None, sems.taken).await
            }
        }
    }

    /// Step 2: what the engine decides before (or instead of) a step.
    #[allow(
        clippy::too_many_lines,
        reason = "one arm per wait reason, in the order of the spec"
    )]
    async fn before_step(
        &self,
        ch: &mut Change,
        root: Option<&dyn ErasedProgram>,
        active: Option<&dyn ErasedProgram>,
        sems: &mut Sems,
    ) -> Result<Pre, OneError> {
        let root_spec = root.map(ErasedProgram::spec);
        let active_spec = active.map(ErasedProgram::spec);
        if root.is_none() || active.is_none() {
            let missing = if root.is_none() {
                ch.row.kind.clone()
            } else {
                ch.row.active_kind.clone()
            };
            ch.end(
                Status::Failed,
                Some(json!({ "reason": format!("no program `{missing}` in this build") })),
            );
            ch.row.last_error = Some(format!("no program `{missing}` in this build"));
            return Ok(Pre::Commit);
        }
        if ch.row.ending.is_none() {
            if sems.take(SUPERSEDE) {
                return Ok(ch.begin_end(Status::Canceled, "superseded", root_spec));
            }
            if root_spec.is_some_and(|s| s.accepts(CANCEL)) && sems.take(CANCEL) {
                return Ok(ch.begin_end(Status::Canceled, "canceled", root_spec));
            }
        }
        // The hard deadline first (a person or children may never come); a window wait does not
        // count toward it (9a), so it is checked again after a window resumes.
        if ch.row.ending.is_none()
            && ch.row.wait_reason != Some(WaitReason::Window)
            && ch.row.hard_deadline_at.is_some_and(|h| h <= ch.now)
        {
            return Ok(ch.begin_end(Status::Failed, "deadline_exceeded", root_spec));
        }
        let signalled = sems.counts.values().any(|n| *n > 0);
        if ch.row.status == Status::Waiting {
            match ch.row.wait_reason {
                Some(WaitReason::Children) => {
                    let mut conn = self.inner.pool.acquire().await.map_err(sql)?;
                    if store::active_children(&mut conn, &ch.row.id).await? > 0 {
                        ch.check_deadlines(active_spec);
                        ch.park(WaitReason::Children, None, active_spec);
                        return Ok(Pre::Commit);
                    }
                    if let Some((child, why)) = store::failed_child(&mut conn, &ch.row.id).await? {
                        let reason = format!(
                            "child {child} failed: {}",
                            why.unwrap_or_else(|| "no reason".to_owned())
                        );
                        if ch.row.ending.is_none() {
                            return Ok(ch.begin_end(Status::Failed, &reason, root_spec));
                        }
                    }
                    ch.run_now();
                }
                Some(WaitReason::Human) => {
                    if sems.take(WAKE) {
                        ch.row.attempts = 0;
                        ch.woken = true;
                        ch.run_now();
                    } else {
                        ch.check_deadlines(active_spec);
                        ch.park(WaitReason::Human, None, active_spec);
                        return Ok(Pre::Commit);
                    }
                }
                Some(WaitReason::Window) => {
                    if sems.take(WAKE) {
                        // "Run now" (Q-H02-5) for this wait: the step gets its whole budget.
                        let need = active_spec.map_or(crate::model::DEFAULT_STEP_BUDGET, |s| {
                            s.budget_for(&ch.row.label)
                        });
                        let end = ch.now + need;
                        ch.woken = true;
                        ch.resume_from_window(end);
                    } else if ch.now < ch.row.next_run_at {
                        ch.park(WaitReason::Window, Some(ch.row.next_run_at), active_spec);
                        return Ok(Pre::Commit);
                    } else {
                        let window: Option<MaintenanceWindow> = ch
                            .row
                            .wait_window
                            .clone()
                            .and_then(|w| serde_json::from_value(w).ok());
                        let need = active_spec.map_or(crate::model::DEFAULT_STEP_BUDGET, |s| {
                            s.budget_for(&ch.row.label)
                        });
                        let fit = window.as_ref().and_then(|w| {
                            crate::window::next_fitting(
                                w,
                                ch.now,
                                time::Duration::try_from(need).ok()?,
                            )
                        });
                        match fit {
                            Some(open) if open.start <= ch.now => ch.resume_from_window(open.end),
                            Some(open) => {
                                ch.park(WaitReason::Window, Some(open.start), active_spec);
                                return Ok(Pre::Commit);
                            }
                            None => {
                                return Ok(ch.begin_end(
                                    Status::Failed,
                                    "the maintenance window is never open long enough for the step",
                                    root_spec,
                                ));
                            }
                        }
                    }
                }
                Some(WaitReason::Queued) => {
                    // Promotion moves it; a claim here is a stale row.
                    ch.row.next_run_at = FAR;
                    ch.release();
                    return Ok(Pre::Commit);
                }
                Some(reason @ (WaitReason::Poll | WaitReason::Retry)) => {
                    // Woken for a deadline's page before its time: page, then wait on. A signal
                    // ends the wait early (decision 5).
                    match ch.row.wait_until {
                        Some(until) if until > ch.now && !signalled => {
                            ch.check_deadlines(active_spec);
                            ch.park(reason, Some(until), active_spec);
                            return Ok(Pre::Commit);
                        }
                        _ => ch.run_now(),
                    }
                }
                None => ch.run_now(),
            }
        }
        if ch.row.ending.is_none() && ch.row.hard_deadline_at.is_some_and(|h| h <= ch.now) {
            return Ok(ch.begin_end(Status::Failed, "deadline_exceeded", root_spec));
        }
        ch.check_deadlines(active_spec);
        Ok(Pre::Run)
    }

    /// Step 3's result, when the step returned a flow.
    #[allow(clippy::too_many_lines, reason = "one arm per flow of decision 1")]
    fn apply_flow(&self, ch: &mut Change, flow: Flow, spec: &Spec, root: Option<&Spec>) {
        let ran = ch.row.label.clone();
        let attempt = ch.row.attempts + 1;
        let kind = flow.event_kind();
        match flow {
            Flow::Next(label) => {
                ch.step_done();
                ch.label_to(label.into_owned());
                ch.run_now();
            }
            Flow::Wait { until, poll } => {
                ch.step_done();
                match until {
                    Until::At(at) => {
                        let wake = poll.map_or(at, |p| at.min(ch.now + p));
                        ch.park(WaitReason::Poll, Some(wake), Some(spec));
                    }
                    Until::Window(window) => {
                        let need = spec.budget_for(&ch.row.label);
                        let need_t = time::Duration::try_from(need).unwrap_or(time::Duration::MAX);
                        if ch.in_opening(&window, need_t) {
                            ch.run_now();
                        } else {
                            match crate::window::next_fitting(&window, ch.now, need_t) {
                                Some(open) if open.start <= ch.now => {
                                    ch.row.window_end = Some(open.end);
                                    ch.row.wait_window = serde_json::to_value(&window).ok();
                                    ch.run_now();
                                }
                                Some(open) => {
                                    ch.row.window_end = None;
                                    ch.row.wait_window = serde_json::to_value(&window).ok();
                                    let wake =
                                        poll.map_or(open.start, |p| open.start.min(ch.now + p));
                                    ch.park(WaitReason::Window, Some(wake), Some(spec));
                                }
                                None => {
                                    let why = "the maintenance window is never open long enough for the step";
                                    fail(ch, why, root, &ran, attempt);
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            Flow::WaitChildren => {
                ch.step_done();
                ch.park(WaitReason::Children, None, Some(spec));
            }
            Flow::Call {
                kind: callee,
                state,
                then,
            } => {
                let Some(definition) = self.inner.registry.get(callee) else {
                    apply_error(
                        ch,
                        StepError::permanent(format!("no program `{callee}` to call")),
                        spec,
                        root,
                    );
                    return;
                };
                ch.step_done();
                let caller_state = std::mem::replace(&mut ch.row.state, state);
                ch.row.frames.push(Frame {
                    kind: std::mem::replace(&mut ch.row.active_kind, callee.to_owned()),
                    then: then.into_owned(),
                    state: caller_state,
                });
                ch.label_to(definition.spec().start.to_owned());
                ch.run_now();
            }
            Flow::Done(outcome) => {
                ch.step_done();
                if let Some(frame) = ch.row.frames.pop() {
                    ret(ch, frame, Returned::Done(outcome));
                    ch.event(ran, "return", attempt, None);
                    return;
                }
                let status = ch.row.ending.unwrap_or(Status::Succeeded);
                let outcome = if ch.row.ending.is_some() {
                    None
                } else {
                    Some(outcome)
                };
                ch.end(status, outcome);
                let kind = match status {
                    Status::Canceled => "canceled",
                    Status::Failed => "failed",
                    _ => "done",
                };
                ch.event(ran, kind, attempt, None);
                return;
            }
            Flow::Fail(reason) => {
                fail(ch, &reason, root, &ran, attempt);
                return;
            }
        }
        ch.event(ran, kind, attempt, None);
    }

    /// Step 4: commits a boundary's change (with the step's own transaction, if it opened one).
    #[allow(
        clippy::too_many_arguments,
        reason = "the boundary's change and the drive it belongs to"
    )]
    async fn commit(
        &self,
        row: &mut Row,
        owner: &str,
        lost: &CancellationToken,
        mut ch: Change,
        tx: Option<Transaction<'static, Postgres>>,
        taken: BTreeMap<String, i32>,
    ) -> Result<Option<Stop>, OneError> {
        let inner = &self.inner;
        if lost.is_cancelled() && !inner.faults.ignore_lease {
            return Ok(Some(Stop::Lost));
        }
        let mut tx = match tx {
            Some(tx) => tx,
            None => self
                .pool_for(crate::definition::owner_of(&ch.ran_kind))
                .begin()
                .await
                .map_err(sql)?,
        };
        let Some(locked) = store::lock(&mut tx, &ch.row.id).await? else {
            return Ok(Some(Stop::Lost));
        };
        // The lease is judged, and renewed, by the clock now, not by the step's start, which a
        // long step leaves minutes behind.
        let now = self.now();
        if !inner.faults.ignore_lease {
            let mine = locked.lease_owner.as_deref() == Some(owner)
                && locked.lease_until.is_some_and(|until| until > now);
            if !mine || locked.status.is_final() {
                tracing::warn!(program = %ch.row.id, "programs: lease lost before the commit; nothing written");
                return Ok(Some(Stop::Lost));
            }
        }
        let parked = ch.row.status == Status::Waiting;
        if parked
            && locked.signal_seq != ch.snapshot_seq
            && ch.row.wait_reason != Some(WaitReason::Queued)
        {
            // A signal arrived during the step: look at the program again at once.
            ch.row.next_run_at = ch.row.next_run_at.min(ch.now);
        }
        if parked
            && ch.row.wait_reason == Some(WaitReason::Children)
            && store::active_children(&mut tx, &ch.row.id).await? == 0
        {
            ch.row.next_run_at = ch.now;
        }
        store::consume(
            &mut tx,
            &ch.row.id,
            &taken,
            inner.faults.decrement_live,
            now,
        )
        .await?;
        ch.row.updated_at = now;
        let continuing = ch.row.status == Status::Running && !ch.ended;
        if continuing {
            ch.row.lease_owner = Some(owner.to_owned());
            ch.row.lease_until = Some(now + inner.lease);
        } else {
            ch.release();
            if parked && ch.row.next_run_at <= ch.now {
                ch.notify.push(ch.row.id.clone());
            }
        }
        store::save(&mut tx, &ch.row).await?;
        if ch.ended {
            self.after_end(&mut tx, &mut ch).await?;
        }
        store::record(&mut tx, &ch.row.id, &ch.events, now).await?;
        if ch.visible() {
            ch.outbox.push(transition_event(&ch.row));
        }
        store::publish(&mut tx, &ch.outbox).await?;
        if !inner.faults.drop_notifications {
            ch.notify.sort();
            ch.notify.dedup();
            store::notify(&mut tx, &ch.notify).await?;
        }
        tx.commit().await.map_err(sql)?;
        let label = std::mem::take(&mut ch.ran);
        ch.row.signal_seq = locked.signal_seq;
        let ended = ch.ended;
        *row = ch.row;
        if inner.hooks.at(Point::AfterCommit, &row.id, &label).is_err() {
            return Ok(Some(Stop::Crashed));
        }
        Ok(if continuing {
            None
        } else if ended {
            Some(Stop::Ended)
        } else {
            Some(Stop::Parked)
        })
    }

    /// What an end sets in motion (decisions 6, 7): the next queued program of the group, the
    /// parent waiting for its children, and cancel for the children still running.
    async fn after_end(
        &self,
        conn: &mut sqlx::PgConnection,
        ch: &mut Change,
    ) -> Result<(), OneError> {
        let now = ch.now;
        if let (Some(subject), Some(group)) =
            (ch.row.subject.clone(), ch.row.exclusive_group.clone())
            && let Some(promoted) = self.promote(conn, &subject, &group, now).await?
        {
            ch.notify.push(promoted);
        }
        if let Some(parent) = ch.row.parent_id.clone()
            && store::wake_parent(conn, &parent, now).await?
        {
            ch.notify.push(parent);
        }
        if ch.row.status != Status::Succeeded {
            let children = sqlx::query(
                "SELECT * FROM one_program WHERE parent_id = $1 AND status IN ('running', 'waiting')
                  ORDER BY created_at, id FOR UPDATE",
            )
            .bind(ch.row.id.as_str())
            .fetch_all(&mut *conn)
            .await
            .map_err(sql)?;
            for child in &children {
                let child = Row::from_pg(child)?;
                if child.wait_reason == Some(WaitReason::Queued) {
                    // Never started: it ends without a compensation for work it never did.
                    crate::engine::end_queued(conn, &child, "parent ended", Some(&ch.row.id), now)
                        .await?;
                    continue;
                }
                let accepts = self
                    .inner
                    .registry
                    .get(&child.kind)
                    .is_some_and(|d| d.spec().accepts(CANCEL));
                if accepts {
                    store::bump(conn, &child.id, CANCEL, now).await?;
                    ch.notify.push(child.id);
                }
            }
        }
        Ok(())
    }

    /// Promotes the oldest queued program of a group for a subject, if the slot is free.
    pub(crate) async fn promote(
        &self,
        conn: &mut sqlx::PgConnection,
        subject: &str,
        group: &str,
        now: OffsetDateTime,
    ) -> Result<Option<ProgramId>, OneError> {
        let busy = sqlx::query(
            "SELECT 1 AS x FROM one_program WHERE subject = $1 AND exclusive_group = $2
                AND status IN ('running', 'waiting')",
        )
        .bind(subject)
        .bind(group)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql)?;
        if busy.is_some() {
            return Ok(None);
        }
        let Some(next) = sqlx::query(
            "SELECT * FROM one_program WHERE subject = $1 AND queued_group = $2
                AND wait_reason = 'queued' AND status = 'waiting'
              ORDER BY created_at, id LIMIT 1 FOR UPDATE",
        )
        .bind(subject)
        .bind(group)
        .fetch_optional(&mut *conn)
        .await
        .map_err(sql)?
        else {
            return Ok(None);
        };
        let mut row = Row::from_pg(&next)?;
        let spec = self.inner.registry.get(&row.kind).map(|d| d.spec().clone());
        row.exclusive_group = Some(group.to_owned());
        row.queued_group = None;
        row.status = Status::Running;
        row.wait_reason = None;
        row.waiting_since = None;
        row.next_run_at = now;
        row.label_started_at = now;
        row.deadline_at = spec.as_ref().and_then(|s| s.deadline).map(|d| now + d);
        row.hard_deadline_at = spec.as_ref().and_then(|s| s.hard_deadline).map(|d| now + d);
        row.updated_at = now;
        store::save(conn, &row).await?;
        store::record(
            conn,
            &row.id,
            &[EventRow {
                seq: row.step_seq,
                label: row.label.clone(),
                kind: "promoted",
                status: row.status,
                attempt: 0,
                message: None,
                started_at: None,
            }],
            now,
        )
        .await?;
        store::publish(conn, &[transition_event(&row)]).await?;
        Ok(Some(row.id))
    }
}

impl Change {
    fn page_needs_human(&mut self, label: &str) {
        let row = &self.row;
        self.outbox.push(PendingEvent::new(
            topic_for(row.workspace_id.as_deref()),
            "program.needs_human",
            json!({
                "id": row.id.as_str(),
                "kind": row.kind,
                "subject": row.subject,
                "label": label,
            }),
        ));
    }
}

/// The message of a caught panic.
fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned())
}

/// Pops a frame: the caller resumes at `then` with what the callee returned.
fn ret(ch: &mut Change, frame: Frame, returned: Returned) {
    ch.row.active_kind = frame.kind;
    ch.row.state = frame.state;
    ch.label_to(frame.then);
    ch.row.returned = Some(returned);
    ch.run_now();
}

/// A permanent failure of the step that ran (`Fail`, a permanent error, attempts exhausted).
fn fail(ch: &mut Change, reason: &str, root: Option<&Spec>, ran: &str, attempt: i32) {
    if let Some(frame) = ch.row.frames.pop() {
        ch.row.step_seq += 1;
        ch.row.attempts = 0;
        ret(ch, frame, Returned::Failed(reason.to_owned()));
        ch.event(ran.to_owned(), "return", attempt, Some(reason.to_owned()));
        return;
    }
    if ch.row.ending.is_some() {
        // The compensation itself failed: the program ends failed with both reasons.
        ch.row.last_error = Some(format!("compensation failed: {reason}"));
        ch.end(
            Status::Failed,
            Some(json!({ "reason": format!("compensation failed: {reason}") })),
        );
        ch.event(ran.to_owned(), "failed", attempt, Some(reason.to_owned()));
        return;
    }
    ch.begin_end(Status::Failed, reason, root);
}

/// Step 3's result, when the step returned an error (decision 8).
fn apply_error(ch: &mut Change, error: StepError, spec: &Spec, root: Option<&Spec>) {
    let ran = ch.row.label.clone();
    let attempt = ch.row.attempts + 1;
    match error {
        StepError::Transient(message) => {
            ch.row.attempts += 1;
            let max = i32::try_from(spec.max_attempts).unwrap_or(i32::MAX);
            if ch.row.attempts >= max {
                let reason = format!("gave up after {} attempts: {message}", ch.row.attempts);
                fail(ch, &reason, root, &ran, attempt);
                return;
            }
            ch.row.last_error = Some(message.clone());
            let wake = ch.now + backoff(&ch.row.id, ch.row.attempts);
            ch.park(WaitReason::Retry, Some(wake), Some(spec));
            ch.event(ran, "retry", attempt, Some(message));
        }
        StepError::Permanent(message) => {
            ch.row.last_error = Some(message.clone());
            fail(ch, &message, root, &ran, attempt);
        }
        StepError::NeedsHuman(message) => {
            ch.row.last_error = Some(message.clone());
            ch.park(WaitReason::Human, None, Some(spec));
            ch.event(ran.clone(), "human", attempt, Some(message));
            ch.page_needs_human(&ran);
        }
    }
}
