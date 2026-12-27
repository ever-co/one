//! Coordination — semaphores and cancel with compensation, children, exclusivity groups, the
//! reconcile helper, snapshot semantics, call/return and the maintenance-window gate, on real
//! Postgres (a database per test; skips without `DATABASE_URL`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::items_after_statements,
    missing_docs,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

mod programs_common;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal};
use ever_one_programs::harness::{EPOCH, ProgramHarness};
use ever_one_programs::reconcile::{self, Applied, Desired, Reconcile, Reconciler};
use ever_one_programs::{
    CANCEL, ChildOptions, Faults, Flow, MaintenanceWindow, OnConflict, Point, Program, ProgramId,
    Returned, SignalSpec, Spec, StartOptions, Status, StepCx, StepError, StepResult, WAKE,
    WaitReason, Weekday,
};
use programs_common::Fake;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row as _;
use time::macros::datetime;
use tokio::sync::Notify;

async fn rows(h: &ProgramHarness) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM one_program")
        .fetch_one(h.pool())
        .await
        .unwrap()
}

// ── cancel and compensation (A-H02-3) ──────────────────────────────────────────────────────────

/// A builder slot: held between `acquire` and the end, released by the compensation.
#[derive(Default)]
struct SlotPool {
    held: Mutex<HashSet<ProgramId>>,
}

struct Build {
    slots: Arc<SlotPool>,
}

const BUILD_LABELS: [&str; 4] = ["acquire", "compile", "push", "finish"];
const CANCELABLE: &[SignalSpec] = &[SignalSpec::new(CANCEL, "tests:write")];

#[derive(Debug, Default, Serialize, Deserialize)]
struct BuildState {
    entered: Vec<String>,
    slot: bool,
}

#[async_trait]
impl Program for Build {
    const KIND: &'static str = "tests.build";
    type State = BuildState;

    fn spec(&self) -> Spec {
        Spec {
            start: "acquire",
            signals: CANCELABLE,
            on_cancel: Some("release"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut BuildState) -> StepResult {
        let label = cx.label().to_owned();
        if label == "release" {
            if state.slot {
                self.slots.held.lock().unwrap().remove(cx.id());
            }
            return Flow::done(&"released");
        }
        if !state.entered.contains(&label) {
            // Each label parks once (waiting for a builder, a push, …).
            if label == "acquire" {
                self.slots.held.lock().unwrap().insert(cx.id().clone());
                state.slot = true;
            }
            state.entered.push(label);
            return Ok(Flow::sleep(cx.now(), Duration::from_mins(1)));
        }
        match BUILD_LABELS.iter().position(|l| *l == label) {
            Some(3) => {
                self.slots.held.lock().unwrap().remove(cx.id());
                state.slot = false;
                Flow::done(&"built")
            }
            Some(i) => Ok(Flow::next(BUILD_LABELS[i + 1])),
            None => Err(StepError::permanent(label)),
        }
    }
}

/// A-H02-3: a cancel at every step (and before the first) runs the compensation, ends
/// `canceled` and leaks no slot.
#[tokio::test]
async fn cancel_at_every_step_runs_compensation_and_leaks_nothing() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let slots = Arc::new(SlotPool::default());
    h.register(Build {
        slots: slots.clone(),
    })
    .unwrap();
    for parked_at in 0..=BUILD_LABELS.len() {
        let id = h
            .start::<Build>(None, &BuildState::default())
            .await
            .unwrap();
        for _ in 0..parked_at {
            h.run_until_idle().await.unwrap();
            h.advance(Duration::from_mins(1));
        }
        if parked_at > 0 {
            let view = h.get(&id).await.unwrap();
            assert_eq!(view.label, BUILD_LABELS[parked_at - 1], "{view:?}");
            assert_eq!(view.status, Status::Waiting);
        }
        h.signal(&id, CANCEL).await.unwrap();
        h.run_until_idle().await.unwrap();
        let view = h.get(&id).await.unwrap();
        assert_eq!(
            view.status,
            Status::Canceled,
            "parked at {parked_at}: {view:?}"
        );
        assert_eq!(view.outcome, Some(json!({ "reason": "canceled" })));
        let timeline = h.engine().events(&id).await.unwrap();
        assert!(
            timeline.iter().any(|e| e.kind == "canceled"),
            "{timeline:?}"
        );
        assert!(
            timeline.iter().any(|e| e.label == "release"),
            "the compensation ran: {timeline:?}"
        );
        assert!(slots.held.lock().unwrap().is_empty(), "no slot leaks");
    }
    // The control: the same build, not canceled, keeps its slot until it finishes.
    let id = h
        .start::<Build>(None, &BuildState::default())
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    assert!(slots.held.lock().unwrap().contains(&id));
    for _ in 0..8 {
        h.advance(Duration::from_mins(1));
        h.run_until_idle().await.unwrap();
    }
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    assert!(slots.held.lock().unwrap().is_empty());
}

/// A-H02-3: signalling a name the definition does not declare is refused.
#[tokio::test]
async fn undeclared_signals_are_refused() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Build {
        slots: Arc::new(SlotPool::default()),
    })
    .unwrap();
    struct Plain;
    #[async_trait]
    impl Program for Plain {
        const KIND: &'static str = "tests.plain";
        type State = ();
        async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
            Ok(Flow::sleep(cx.now(), Duration::from_hours(1)))
        }
    }
    h.register(Plain).unwrap();
    let build = h
        .start::<Build>(None, &BuildState::default())
        .await
        .unwrap();
    let plain = h.start::<Plain>(None, &()).await.unwrap();
    for (id, name) in [
        (&build, "restart"),
        (&build, "__supersede"),
        (&plain, CANCEL),
        (&plain, "checkup"),
    ] {
        let refused = h.signal(id, name).await;
        assert!(
            matches!(refused, Err(OneError::Invalid(_))),
            "{name}: {refused:?}"
        );
    }
    // Known-good control: a declared name is accepted.
    h.signal(&build, CANCEL).await.unwrap();
    let unknown = h.signal(&ProgramId::new(), CANCEL).await;
    assert!(matches!(unknown, Err(OneError::NotFound(_))), "{unknown:?}");
}

// ── children ───────────────────────────────────────────────────────────────────────────────────

struct Kid;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KidState {
    n: u32,
    fail: bool,
    park: bool,
}

#[async_trait]
impl Program for Kid {
    const KIND: &'static str = "tests.kid";
    type State = KidState;

    fn spec(&self) -> Spec {
        Spec {
            signals: CANCELABLE,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut KidState) -> StepResult {
        if state.park {
            return Ok(Flow::sleep(cx.now(), Duration::from_hours(1)));
        }
        if state.fail {
            return Err(StepError::permanent("the replica did not come up"));
        }
        Flow::done(&(state.n * 10))
    }
}

struct Parent;

#[derive(Debug, Serialize, Deserialize)]
struct ParentState {
    kids: Vec<KidState>,
    handle: bool,
}

#[async_trait]
impl Program for Parent {
    const KIND: &'static str = "tests.parent";
    type State = ParentState;

    fn spec(&self) -> Spec {
        Spec {
            signals: CANCELABLE,
            on_fail: Some("undo"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut ParentState) -> StepResult {
        if cx.label() == "undo" {
            return Flow::done(&"undone");
        }
        let children = cx.children().await?;
        if children.is_empty() {
            for kid in &state.kids {
                cx.start_child::<Kid>(
                    None,
                    kid,
                    ChildOptions {
                        handle_failure: state.handle,
                    },
                )
                .await?;
            }
            return Ok(Flow::WaitChildren);
        }
        let sum: u64 = children
            .iter()
            .filter(|c| c.status == Status::Succeeded)
            .filter_map(|c| c.outcome.as_ref().and_then(serde_json::Value::as_u64))
            .sum();
        let failed = children
            .iter()
            .filter(|c| c.status == Status::Failed)
            .count();
        Flow::done(&json!({ "sum": sum, "failed": failed }))
    }
}

fn kid(n: u32) -> KidState {
    KidState {
        n,
        fail: false,
        park: false,
    }
}

/// A parent waits for its children and reads their outcomes; a failing child fails the parent
/// (through its `on_fail`) unless the parent handles it; canceling the parent cancels the children
/// still running.
#[tokio::test]
async fn children_report_to_their_parent_and_failures_propagate() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Kid).unwrap();
    h.register(Parent).unwrap();

    let ok = h
        .start::<Parent>(
            None,
            &ParentState {
                kids: vec![kid(1), kid(2), kid(3)],
                handle: false,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&ok).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(view.outcome, Some(json!({ "sum": 60, "failed": 0 })));

    let broken = KidState {
        n: 2,
        fail: true,
        park: false,
    };
    let fails = h
        .start::<Parent>(
            None,
            &ParentState {
                kids: vec![kid(1), broken.clone(), kid(3)],
                handle: false,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&fails).await.unwrap();
    assert_eq!(view.status, Status::Failed, "{view:?}");
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|e| e.contains("child") && e.contains("did not come up")),
        "{view:?}"
    );
    assert!(
        h.engine()
            .events(&fails)
            .await
            .unwrap()
            .iter()
            .any(|e| e.label == "undo"),
        "on_fail ran"
    );

    // The control: the same failure, handled by the parent.
    let handled = h
        .start::<Parent>(
            None,
            &ParentState {
                kids: vec![kid(1), broken, kid(3)],
                handle: true,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&handled).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(view.outcome, Some(json!({ "sum": 40, "failed": 1 })));

    // Cancel the parent while its children wait.
    let parked = KidState {
        n: 0,
        fail: false,
        park: true,
    };
    let waiting = h
        .start::<Parent>(
            None,
            &ParentState {
                kids: vec![parked.clone(), parked],
                handle: false,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(
        h.get(&waiting).await.unwrap().wait_reason,
        Some(WaitReason::Children)
    );
    h.signal(&waiting, CANCEL).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&waiting).await.unwrap(), Status::Canceled);
    let statuses: Vec<String> = sqlx::query("SELECT status FROM one_program WHERE parent_id = $1")
        .bind(waiting.as_str())
        .fetch_all(h.pool())
        .await
        .unwrap()
        .iter()
        .map(|r| r.get("status"))
        .collect();
    assert_eq!(statuses, ["canceled", "canceled"]);
}

// ── exclusivity (A-H02-4, scenario 3) ──────────────────────────────────────────────────────────

/// What runs on the fake target, per subject.
#[derive(Default)]
struct Target {
    active: Mutex<BTreeMap<String, ProgramId>>,
    overlaps: AtomicUsize,
    began: Mutex<Vec<ProgramId>>,
    containers: Mutex<BTreeMap<ProgramId, String>>,
}

struct Lifecycle {
    target: Arc<Target>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Op {
    op: String,
    begun: bool,
}

#[async_trait]
impl Program for Lifecycle {
    const KIND: &'static str = "tests.lifecycle";
    type State = Op;

    fn spec(&self) -> Spec {
        Spec {
            group: Some("resource-lifecycle"),
            on_conflict: OnConflict::Queue,
            on_cancel: Some("undo"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, op: &mut Op) -> StepResult {
        let subject = cx.subject().unwrap_or_default().to_owned();
        let t = &self.target;
        if cx.label() == "undo" {
            if op.begun {
                t.active.lock().unwrap().remove(&subject);
                t.containers.lock().unwrap().remove(cx.id());
            }
            return Flow::done(&"undone");
        }
        if !op.begun {
            if t.active
                .lock()
                .unwrap()
                .insert(subject.clone(), cx.id().clone())
                .is_some()
            {
                t.overlaps.fetch_add(1, Ordering::SeqCst);
            }
            t.began.lock().unwrap().push(cx.id().clone());
            if op.op == "deploy" {
                t.containers
                    .lock()
                    .unwrap()
                    .insert(cx.id().clone(), subject.clone());
            } else {
                t.containers.lock().unwrap().retain(|_, s| *s != subject);
            }
            op.begun = true;
            // A rollout takes a while: the next boundary is where a newer program can win.
            return Ok(Flow::sleep(cx.now(), Duration::from_mins(1)));
        }
        t.active.lock().unwrap().remove(&subject);
        Flow::done(&op.op)
    }
}

/// A tiny deterministic generator for the random arrivals.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

async fn active_in_group(h: &ProgramHarness, subject: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM one_program WHERE subject = $1 AND exclusive_group IS NOT NULL
            AND status IN ('running', 'waiting')",
    )
    .bind(subject)
    .fetch_one(h.pool())
    .await
    .unwrap()
}

/// A-H02-4: random arrivals of `Queue`, `Supersede` and `Refuse` starts on one subject: never
/// two running at once, `Refuse` refused exactly when the group is taken, programs begin in the
/// order they were started (a superseded or dropped program never begins after a newer one),
/// and at the end everything ended and nothing is left on the target.
#[tokio::test]
async fn exclusivity_groups_hold_under_random_arrivals() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let target = Arc::new(Target::default());
    h.register(Lifecycle {
        target: target.clone(),
    })
    .unwrap();
    for seed in [7_u64, 42, 1_234_567, 99_991, 31_337] {
        let subject = format!("res_{seed}");
        let mut rng = XorShift(seed);
        let mut started: Vec<ProgramId> = Vec::new();
        let mut supersedes = 0;
        for _ in 0..40 {
            let roll = rng.next() % 10;
            let policy = match roll {
                0..=3 => Some(OnConflict::Queue),
                4..=5 => Some(OnConflict::Supersede),
                6 => Some(OnConflict::Refuse),
                _ => None,
            };
            if let Some(policy) = policy {
                let taken = active_in_group(&h, &subject).await > 0;
                let op = Op {
                    op: if policy == OnConflict::Supersede {
                        "delete".into()
                    } else {
                        "deploy".into()
                    },
                    begun: false,
                };
                let result = h
                    .start_with::<Lifecycle>(
                        Some(&subject),
                        &op,
                        StartOptions {
                            on_conflict: Some(policy),
                            ..StartOptions::default()
                        },
                    )
                    .await;
                match (policy, result) {
                    (OnConflict::Refuse, Err(OneError::Conflict(_))) => {
                        assert!(taken, "refused only when the group is taken");
                    }
                    (OnConflict::Refuse, Ok(s)) => {
                        assert!(!taken, "a refuse start succeeded on a taken group");
                        started.push(s.id);
                    }
                    (_, Ok(s)) => {
                        assert_eq!(s.queued, taken, "queued exactly when taken");
                        if policy == OnConflict::Supersede {
                            supersedes += 1;
                        }
                        started.push(s.id);
                    }
                    (_, Err(e)) => panic!("{policy:?}: {e}"),
                }
            } else {
                h.advance(Duration::from_mins(1));
                h.run_until_idle().await.unwrap();
            }
            assert!(active_in_group(&h, &subject).await <= 1);
            assert_eq!(target.overlaps.load(Ordering::SeqCst), 0, "seed {seed}");
        }
        for _ in 0..200 {
            h.advance(Duration::from_mins(1));
            h.run_until_idle().await.unwrap();
            let left: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM one_program WHERE subject = $1 AND status IN ('running', 'waiting')",
            )
            .bind(&subject)
            .fetch_one(h.pool())
            .await
            .unwrap();
            if left == 0 {
                break;
            }
        }
        // Everything ended.
        for id in &started {
            let status = h.status(id).await.unwrap();
            assert!(status.is_final(), "seed {seed}: {id} is {status}");
        }
        // Begun in start order.
        let began: Vec<usize> = target
            .began
            .lock()
            .unwrap()
            .iter()
            .filter_map(|b| started.iter().position(|s| s == b))
            .collect();
        assert!(
            began.windows(2).all(|w| w[0] < w[1]),
            "seed {seed}: begun out of order: {began:?}"
        );
        assert!(target.active.lock().unwrap().get(&subject).is_none());
        assert!(supersedes > 0, "seed {seed} exercised supersede");
    }
    assert_eq!(target.overlaps.load(Ordering::SeqCst), 0);
}

/// Scenario 3: a deploy and a delete arrive together; the delete waits for the deploy's step
/// boundary, the deploy is superseded (its compensation removes its container), the delete
/// runs. Final state: deleted, no container left.
#[tokio::test]
async fn a_delete_supersedes_a_running_deploy_at_its_boundary() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let target = Arc::new(Target::default());
    h.register(Lifecycle {
        target: target.clone(),
    })
    .unwrap();
    let op = |op: &str| Op {
        op: op.into(),
        begun: false,
    };
    let deploy = h
        .start::<Lifecycle>(Some("res_1"), &op("deploy"))
        .await
        .unwrap();
    let queued_deploy = h
        .start::<Lifecycle>(Some("res_1"), &op("deploy"))
        .await
        .unwrap();
    h.run_until_idle().await.unwrap(); // the first deploy creates its container
    assert_eq!(target.containers.lock().unwrap().len(), 1);
    let delete = h
        .start_with::<Lifecycle>(
            Some("res_1"),
            &op("delete"),
            StartOptions {
                on_conflict: Some(OnConflict::Supersede),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(delete.queued);
    assert_eq!(delete.superseded.as_ref(), Some(&deploy));
    for _ in 0..5 {
        h.run_until_idle().await.unwrap();
        h.advance(Duration::from_mins(1));
    }
    assert_eq!(h.status(&deploy).await.unwrap(), Status::Canceled);
    let dropped = h.get(&queued_deploy).await.unwrap();
    assert_eq!(dropped.status, Status::Canceled);
    assert_eq!(dropped.outcome.as_ref().unwrap()["reason"], "superseded");
    assert_eq!(h.status(&delete.id).await.unwrap(), Status::Succeeded);
    assert!(
        target.containers.lock().unwrap().is_empty(),
        "no orphaned container"
    );
    assert_eq!(target.overlaps.load(Ordering::SeqCst), 0);
}

// ── semaphore snapshots (A-H02-12) ─────────────────────────────────────────────────────────────

struct Restarts {
    applied: Arc<AtomicUsize>,
    inside: Arc<Notify>,
    release: Arc<Notify>,
    first: Mutex<bool>,
}

const RESTART: &[SignalSpec] = &[SignalSpec::internal("restart")];

#[async_trait]
impl Program for Restarts {
    const KIND: &'static str = "tests.restarts";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            signals: RESTART,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        while cx.take("restart") {
            self.applied.fetch_add(1, Ordering::SeqCst);
        }
        let first = std::mem::replace(&mut *self.first.lock().unwrap(), false);
        if first {
            self.inside.notify_one();
            self.release.notified().await;
        }
        Ok(Flow::sleep(cx.now(), Duration::from_hours(1)))
    }
}

async fn snapshot_scenario(faults: Faults) -> Option<usize> {
    let h = ProgramHarness::with_faults(faults).await.unwrap()?;
    let applied = Arc::new(AtomicUsize::new(0));
    let (inside, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    h.register(Restarts {
        applied: applied.clone(),
        inside: inside.clone(),
        release: release.clone(),
        first: Mutex::new(true),
    })
    .unwrap();
    let id = h.start::<Restarts>(None, &()).await.unwrap();
    h.signal(&id, "restart").await.unwrap(); // before the step: in its snapshot
    let engine = h.engine().clone();
    let run = tokio::spawn(async move { engine.run_due(1).await.unwrap() });
    inside.notified().await;
    h.signal(&id, "restart").await.unwrap(); // during the step
    release.notify_one();
    run.await.unwrap();
    // Later boundaries, with time passing.
    for _ in 0..3 {
        h.run_until_idle().await.unwrap();
        h.advance(Duration::from_hours(1));
    }
    Some(applied.load(Ordering::SeqCst))
}

/// A-H02-12: a signal sent while a step runs is applied exactly once, at the next boundary; the
/// control that decrements the live count instead of the snapshot loses it.
#[tokio::test]
async fn a_signal_during_a_step_is_applied_once_at_the_next_boundary() {
    let Some(applied) = snapshot_scenario(Faults::default()).await else {
        return;
    };
    assert_eq!(applied, 2, "both signals applied, each once");
    let lost = snapshot_scenario(Faults {
        decrement_live: true,
        ..Faults::default()
    })
    .await
    .unwrap();
    assert_eq!(
        lost, 1,
        "decrementing the live count loses the second signal"
    );
}

// ── call / return (A-H02-13) ───────────────────────────────────────────────────────────────────

struct Caller;
struct Callee {
    fake: Arc<Fake>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CalleeState {
    x: u64,
    fail: bool,
}

#[async_trait]
impl Program for Caller {
    const KIND: &'static str = "tests.caller";
    type State = bool;

    async fn step(&self, cx: &mut StepCx<'_>, fail: &mut bool) -> StepResult {
        match cx.label() {
            "start" => Flow::call::<Callee>(&CalleeState { x: 5, fail: *fail }, "after"),
            "after" => match cx.returned() {
                Some(Returned::Done(v)) => Flow::done(&json!({ "got": v })),
                Some(Returned::Failed(why)) => Flow::done(&json!({ "failed": why })),
                None => Err(StepError::permanent("nothing returned")),
            },
            other => Err(StepError::permanent(other.to_owned())),
        }
    }
}

#[async_trait]
impl Program for Callee {
    const KIND: &'static str = "tests.callee";
    type State = CalleeState;

    fn spec(&self) -> Spec {
        Spec {
            start: "c1",
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut CalleeState) -> StepResult {
        let label = cx.label().to_owned();
        self.fake.apply(&cx.idempotency_key(), &label);
        match label.as_str() {
            "c1" => {
                state.x += 1;
                Ok(Flow::next("c2"))
            }
            "c2" if state.fail => Ok(Flow::fail("the engine install failed")),
            "c2" => Flow::done(&(state.x * 2)),
            other => Err(StepError::permanent(other.to_owned())),
        }
    }
}

/// A-H02-13: `Call` runs the callee on the same row and returns its outcome to `then`; a crash
/// inside the callee resumes inside it; no second row is created; a failure pops to the caller.
#[tokio::test]
async fn call_runs_a_sub_program_on_the_same_row() {
    let Some(mut h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let fake = Fake::new();
    h.register(Caller).unwrap();
    h.register(Callee { fake: fake.clone() }).unwrap();

    let id = h.start::<Caller>(None, &false).await.unwrap();
    h.crash_at("c2", Point::BeforeCommit);
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(
        (view.active_kind.as_str(), view.label.as_str()),
        ("tests.callee", "c2"),
        "crashed inside the callee: {view:?}"
    );
    assert_eq!(rows(&h).await, 1, "no second row");
    h = h.restart();
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(view.outcome, Some(json!({ "got": 12 })));
    assert_eq!(view.kind, "tests.caller");
    assert_eq!(rows(&h).await, 1);
    let effects = fake.effects_of(&id);
    assert_eq!(effects.get("c1"), Some(&1), "{effects:?}");
    assert_eq!(effects.get("c2"), Some(&1), "{effects:?}");
    assert_eq!(
        fake.calls("c2"),
        2,
        "re-run inside the callee after the crash"
    );
    let kinds: Vec<String> = h
        .engine()
        .events(&id)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"call".to_owned()) && kinds.contains(&"return".to_owned()));

    let failing = h.start::<Caller>(None, &true).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&failing).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "the caller handled it");
    assert_eq!(
        view.outcome,
        Some(json!({ "failed": "the engine install failed" }))
    );
}

// ── the maintenance-window gate (A-H02-11) ─────────────────────────────────────────────────────

/// Sunday 23:00 UTC for 90 minutes: across midnight into Monday.
fn sunday_night() -> MaintenanceWindow {
    MaintenanceWindow::new(vec![Weekday::Sun], "23:00", 90).unwrap()
}

struct Maintain;

const HALF_HOUR_PATCH: &[(&str, Duration)] = &[("patch", Duration::from_mins(30))];
const WAKEABLE: &[SignalSpec] = &[SignalSpec::new(WAKE, "tests:manage")];

#[async_trait]
impl Program for Maintain {
    const KIND: &'static str = "tests.maintain";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            signals: WAKEABLE,
            label_budgets: HALF_HOUR_PATCH,
            hard_deadline: Some(Duration::from_hours(1)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        match cx.label() {
            "start" => Ok(Flow::next("patch")),
            _ => match cx.window_left() {
                None => Ok(Flow::window(sunday_night())),
                Some(left) => Flow::done(&json!({
                    "at": cx.now().unix_timestamp(),
                    "left_min": left.as_secs() / 60,
                })),
            },
        }
    }
}

async fn ran_at(h: &ProgramHarness, id: &ProgramId) -> Option<time::OffsetDateTime> {
    let outcome = h.get(id).await.unwrap().outcome?;
    time::OffsetDateTime::from_unix_timestamp(outcome["at"].as_i64()?).ok()
}

/// A-H02-11: a program waiting for a window resumes at its next opening and not before (across
/// the week's end); a step whose budget does not fit what is left waits for the next one; the
/// waiting does not count toward the hard deadline; `wake` skips the wait with an audit row.
#[tokio::test]
async fn the_window_gate_opens_on_time_fits_the_budget_and_skips_on_wake() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Maintain).unwrap();
    // The harness starts on Monday 00:00, inside the opening that began on Sunday 23:00: a step
    // that fits the 30 minutes left runs at once.
    let inside = h.start::<Maintain>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(ran_at(&h, &inside).await, Some(EPOCH));
    assert_eq!(
        h.get(&inside).await.unwrap().outcome.unwrap()["left_min"],
        30
    );
    // Monday 01:00, closed: the next opening is Sunday 2026-11-15 23:00, six days later — far past
    // the one-hour hard deadline, which the window does not count.
    h.advance(Duration::from_hours(1));
    let id = h.start::<Maintain>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.wait_reason, Some(WaitReason::Window));
    assert_eq!(view.next_run_at, datetime!(2026-11-15 23:00 UTC));
    h.advance(Duration::try_from(datetime!(2026-11-15 22:59 UTC) - h.engine().now()).unwrap());
    assert_eq!(
        h.run_until_idle().await.unwrap(),
        0,
        "not before the opening"
    );
    h.advance(Duration::from_mins(1));
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(ran_at(&h, &id).await, Some(datetime!(2026-11-15 23:00 UTC)));
    assert_eq!(view.outcome.unwrap()["left_min"], 90);

    // Monday 00:10, inside the opening (20 minutes left) but a 30-minute step: next Sunday.
    h.advance(Duration::from_mins(70));
    assert_eq!(h.engine().now(), datetime!(2026-11-16 00:10 UTC));
    let late = h.start::<Maintain>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(
        h.get(&late).await.unwrap().next_run_at,
        datetime!(2026-11-22 23:00 UTC),
        "the remaining 20 minutes do not fit a 30-minute step"
    );

    // Sunday 23:30 (60 minutes left): it fits and runs at once.
    h.advance(Duration::try_from(datetime!(2026-11-22 23:30 UTC) - h.engine().now()).unwrap());
    let fits = h.start::<Maintain>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(
        ran_at(&h, &fits).await,
        Some(datetime!(2026-11-22 23:30 UTC))
    );
    assert_eq!(
        h.status(&late).await.unwrap(),
        Status::Succeeded,
        "opened for the late one too"
    );

    // `wake` skips the wait ("run now") and is audited with its reason.
    h.advance(Duration::from_hours(2)); // Monday 01:30, closed
    let urgent = h.start::<Maintain>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(
        h.get(&urgent).await.unwrap().wait_reason,
        Some(WaitReason::Window)
    );
    let mut tx = h.pool().begin().await.unwrap();
    h.engine()
        .signal_by(
            &mut tx,
            &urgent,
            WAKE,
            &Principal::System,
            Some("the CVE patch cannot wait"),
        )
        .await
        .unwrap();
    tx.commit().await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&urgent).await.unwrap(), Status::Succeeded);
    let audit = sqlx::query(
        "SELECT reason, data FROM one_audit WHERE action = 'programs.signal' AND target = $1",
    )
    .bind(urgent.as_str())
    .fetch_one(h.pool())
    .await
    .unwrap();
    assert_eq!(
        audit.get::<Option<String>, _>("reason").as_deref(),
        Some("the CVE patch cannot wait")
    );
    assert_eq!(audit.get::<serde_json::Value, _>("data")["signal"], "wake");
}

/// The control of "window time does not count": the same wait as a plain timer fails the hard
/// deadline.
#[tokio::test]
async fn a_timer_wait_counts_toward_the_hard_deadline() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    struct Timer;
    #[async_trait]
    impl Program for Timer {
        const KIND: &'static str = "tests.timer";
        type State = ();
        fn spec(&self) -> Spec {
            Spec {
                hard_deadline: Some(Duration::from_hours(1)),
                ..Spec::DEFAULT
            }
        }
        async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
            if cx.now() >= datetime!(2026-11-15 23:00 UTC) {
                return Flow::done(&());
            }
            Ok(Flow::until(datetime!(2026-11-15 23:00 UTC)))
        }
    }
    h.register(Timer).unwrap();
    let id = h.start::<Timer>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    h.advance(Duration::from_hours(24 * 7));
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Failed);
    assert_eq!(view.last_error.as_deref(), Some("deadline_exceeded"));
}

// ── the reconcile helper ───────────────────────────────────────────────────────────────────────

/// A target that runs one spec per subject and counts applies.
#[derive(Default)]
struct Runtime {
    runs: Mutex<BTreeMap<String, (i64, String)>>,
    applies: AtomicUsize,
    stuck: bool,
    /// Accepts every apply and never runs it.
    ignores: bool,
    orphans: Vec<String>,
}

struct ResourceReconciler {
    runtime: Arc<Runtime>,
}

#[async_trait]
impl Reconciler for ResourceReconciler {
    const KIND: &'static str = "tests.reconcile_resource";
    type Desired = String;
    type Observed = Option<(i64, String)>;

    async fn desired(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
    ) -> Result<Option<Desired<String>>, StepError> {
        let row = sqlx::query("SELECT generation, spec FROM t_res WHERE id = $1")
            .bind(subject)
            .fetch_optional(cx.pool())
            .await?;
        Ok(row.map(|r| Desired {
            generation: r.get("generation"),
            spec: r.get("spec"),
        }))
    }

    async fn observe(
        &self,
        _cx: &mut StepCx<'_>,
        subject: &str,
        _desired: &Desired<String>,
    ) -> Result<Self::Observed, StepError> {
        Ok(self.runtime.runs.lock().unwrap().get(subject).cloned())
    }

    fn converged(&self, desired: &Desired<String>, observed: &Self::Observed) -> bool {
        observed
            .as_ref()
            .is_some_and(|(g, s)| *g == desired.generation && *s == desired.spec)
    }

    async fn apply(
        &self,
        _cx: &mut StepCx<'_>,
        subject: &str,
        desired: &Desired<String>,
        _observed: &Self::Observed,
    ) -> Result<Applied, StepError> {
        self.runtime.applies.fetch_add(1, Ordering::SeqCst);
        if self.runtime.stuck {
            return Ok(Applied::Converging(Duration::from_mins(1)));
        }
        if self.runtime.ignores {
            return Ok(Applied::Changed);
        }
        self.runtime.runs.lock().unwrap().insert(
            subject.to_owned(),
            (desired.generation, desired.spec.clone()),
        );
        Ok(Applied::Changed)
    }

    async fn record_observed(
        &self,
        cx: &mut StepCx<'_>,
        subject: &str,
        generation: i64,
    ) -> Result<(), StepError> {
        sqlx::query("UPDATE t_res SET observed_generation = $2 WHERE id = $1")
            .bind(subject)
            .bind(generation)
            .execute(cx.tx().await?)
            .await?;
        Ok(())
    }

    fn drift(&self, _desired: &Desired<String>, _observed: &Self::Observed) -> Vec<String> {
        self.runtime.orphans.clone()
    }
}

async fn observed(h: &ProgramHarness, id: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT observed_generation FROM t_res WHERE id = $1")
        .bind(id)
        .fetch_one(h.pool())
        .await
        .unwrap()
}

/// Bumps a resource's generation and signals its reconciler in the same transaction.
async fn bump(h: &ProgramHarness, id: &str, spec: &str) {
    let mut tx = h.pool().begin().await.unwrap();
    sqlx::query("UPDATE t_res SET generation = generation + 1, spec = $2 WHERE id = $1")
        .bind(id)
        .bind(spec)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(
        reconcile::checkup::<ResourceReconciler>(h.engine(), &mut tx, id)
            .await
            .unwrap()
    );
    tx.commit().await.unwrap();
}

/// A fake target converges a resource after three generation bumps with one apply per bump;
/// `observed_generation` follows only an observed convergence; drift is reported once.
#[tokio::test]
async fn a_reconciler_converges_each_generation_with_one_apply() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    sqlx::query(
        "CREATE TABLE t_res (id TEXT PRIMARY KEY, generation BIGINT NOT NULL, spec TEXT NOT NULL,
             observed_generation BIGINT)",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let runtime = Arc::new(Runtime {
        orphans: vec!["ctr_left_behind".into()],
        ..Runtime::default()
    });
    h.register(Reconcile(ResourceReconciler {
        runtime: runtime.clone(),
    }))
    .unwrap();
    sqlx::query("INSERT INTO t_res (id, generation, spec) VALUES ('res_a', 1, 'image:1')")
        .execute(h.pool())
        .await
        .unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    let id = reconcile::ensure::<ResourceReconciler>(
        h.engine(),
        &mut tx,
        "res_a",
        StartOptions::default(),
    )
    .await
    .unwrap();
    let again = reconcile::ensure::<ResourceReconciler>(
        h.engine(),
        &mut tx,
        "res_a",
        StartOptions::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(id, again, "one reconciler per subject");

    h.run_until_idle().await.unwrap();
    assert_eq!(runtime.applies.load(Ordering::SeqCst), 1);
    assert_eq!(observed(&h, "res_a").await, Some(1));
    for (n, spec) in [(2, "image:2"), (3, "image:3")] {
        bump(&h, "res_a", spec).await;
        h.run_until_idle().await.unwrap();
        assert_eq!(
            runtime.applies.load(Ordering::SeqCst),
            n,
            "one apply per bump"
        );
        assert_eq!(observed(&h, "res_a").await, Some(i64::try_from(n).unwrap()));
    }
    // The periodic look finds nothing to do.
    for _ in 0..3 {
        h.advance(Duration::from_mins(6));
        h.run_until_idle().await.unwrap();
    }
    assert_eq!(runtime.applies.load(Ordering::SeqCst), 3);
    assert_eq!(
        programs_common::count(h.pool(), &id, "program.drift").await,
        1,
        "drift reported once"
    );
    assert_eq!(
        runtime.runs.lock().unwrap().get("res_a").cloned(),
        Some((3, "image:3".to_owned()))
    );
    // The subject goes away: the reconciler ends.
    sqlx::query("DELETE FROM t_res WHERE id = 'res_a'")
        .execute(h.pool())
        .await
        .unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    reconcile::checkup::<ResourceReconciler>(h.engine(), &mut tx, "res_a")
        .await
        .unwrap();
    tx.commit().await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
}

/// The control of decision 12: a target that has not converged leaves `observed_generation`
/// alone, however many applies returned.
#[tokio::test]
async fn observed_generation_waits_for_an_observed_convergence() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    sqlx::query(
        "CREATE TABLE t_res (id TEXT PRIMARY KEY, generation BIGINT NOT NULL, spec TEXT NOT NULL,
             observed_generation BIGINT)",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let runtime = Arc::new(Runtime {
        stuck: true,
        ..Runtime::default()
    });
    h.register(Reconcile(ResourceReconciler {
        runtime: runtime.clone(),
    }))
    .unwrap();
    sqlx::query("INSERT INTO t_res (id, generation, spec) VALUES ('res_b', 1, 'image:1')")
        .execute(h.pool())
        .await
        .unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    reconcile::ensure::<ResourceReconciler>(h.engine(), &mut tx, "res_b", StartOptions::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for _ in 0..5 {
        h.run_until_idle().await.unwrap();
        h.advance(Duration::from_mins(1));
    }
    assert!(runtime.applies.load(Ordering::SeqCst) >= 5);
    assert_eq!(observed(&h, "res_b").await, None);
}

// ── regressions (coordination) ─────────────────────────────────────────────────────────────────

struct Napper;

#[derive(Debug, Serialize, Deserialize)]
struct NapState {
    minutes: u64,
}

#[async_trait]
impl Program for Napper {
    const KIND: &'static str = "tests.napper";
    type State = NapState;

    fn spec(&self) -> Spec {
        Spec {
            start: "nap",
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut NapState) -> StepResult {
        if state.minutes == 0 {
            return Flow::done(&7_u64);
        }
        Ok(Flow::sleep(cx.now(), Duration::from_mins(state.minutes)))
    }
}

struct Bootstrap {
    compensated_for: Arc<Mutex<Vec<String>>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BootstrapState {
    server: String,
    nap: u64,
    waited: bool,
}

#[async_trait]
impl Program for Bootstrap {
    const KIND: &'static str = "tests.bootstrap";
    type State = BootstrapState;

    fn spec(&self) -> Spec {
        Spec {
            signals: CANCELABLE,
            on_cancel: Some("undo"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut BootstrapState) -> StepResult {
        match cx.label() {
            "start" => Flow::call::<Napper>(&NapState { minutes: state.nap }, "after"),
            "after" if !state.waited => {
                // A `then` step that waits before it reads what the callee returned.
                state.waited = true;
                Ok(Flow::sleep(cx.now(), Duration::from_mins(1)))
            }
            "after" => Flow::done(&cx.returned_as::<u64>()?),
            "undo" => {
                self.compensated_for
                    .lock()
                    .unwrap()
                    .push(state.server.clone());
                Flow::done(&"undone")
            }
            other => Err(StepError::permanent(other.to_owned())),
        }
    }
}

/// A cancel while a callee runs: the root's compensation runs on the root's own state; and a
/// `then` step that waits still reads what the callee returned.
#[tokio::test]
async fn a_cancel_inside_a_call_compensates_with_the_root_state() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let compensated_for = Arc::new(Mutex::new(Vec::new()));
    h.register(Napper).unwrap();
    h.register(Bootstrap {
        compensated_for: compensated_for.clone(),
    })
    .unwrap();
    let id = h
        .start::<Bootstrap>(
            None,
            &BootstrapState {
                server: "srv_1".into(),
                nap: 60,
                waited: false,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.get(&id).await.unwrap().active_kind, "tests.napper");
    h.signal(&id, CANCEL).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Canceled, "{view:?}");
    assert_eq!(*compensated_for.lock().unwrap(), ["srv_1"]);

    let waits = h
        .start::<Bootstrap>(
            None,
            &BootstrapState {
                server: "srv_2".into(),
                nap: 0,
                waited: false,
            },
        )
        .await
        .unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&waits).await.unwrap(), Status::Waiting);
    h.advance(Duration::from_mins(1));
    h.run_until_idle().await.unwrap();
    let view = h.get(&waits).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(view.outcome, Some(json!(7)));
}

/// Holds the `tests-slot` group of a subject (a deploy already running there).
struct Holder;

#[async_trait]
impl Program for Holder {
    const KIND: &'static str = "tests.holder";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            group: Some("tests-slot"),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        if cx.attempt() == 1 && cx.now() < EPOCH + Duration::from_hours(2) {
            return Ok(Flow::sleep(cx.now(), Duration::from_hours(2)));
        }
        Flow::done(&())
    }
}

struct SlotKid {
    ran: Arc<AtomicUsize>,
}

#[async_trait]
impl Program for SlotKid {
    const KIND: &'static str = "tests.slotkid";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            group: Some("tests-slot"),
            signals: CANCELABLE,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Flow::done(&())
    }
}

struct SlotParent;

#[async_trait]
impl Program for SlotParent {
    const KIND: &'static str = "tests.slotparent";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            signals: CANCELABLE,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        let children = cx.children().await?;
        if children.is_empty() {
            cx.start_child::<SlotKid>(Some("res_slot"), &(), ChildOptions::default())
                .await?;
            return Ok(Flow::WaitChildren);
        }
        Flow::done(&children[0].status)
    }
}

/// A queued child that is canceled wakes its parent; a parent that ends ends its queued children,
/// which then never run.
#[tokio::test]
async fn queued_children_end_with_their_parent_and_wake_it_when_canceled() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let ran = Arc::new(AtomicUsize::new(0));
    h.register(Holder).unwrap();
    h.register(SlotKid { ran: ran.clone() }).unwrap();
    h.register(SlotParent).unwrap();
    let holder = h.start::<Holder>(Some("res_slot"), &()).await.unwrap();

    // The child queues behind the holder; canceling it wakes the parent.
    let parent = h.start::<SlotParent>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    let child: String = sqlx::query_scalar("SELECT id FROM one_program WHERE parent_id = $1")
        .bind(parent.as_str())
        .fetch_one(h.pool())
        .await
        .unwrap();
    let child = ProgramId::parse(&child).unwrap();
    assert_eq!(
        h.get(&child).await.unwrap().wait_reason,
        Some(WaitReason::Queued)
    );
    h.signal(&child, CANCEL).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&parent).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "the parent woke: {view:?}");
    assert_eq!(view.outcome, Some(json!("canceled")));

    // The parent ends first: its queued child ends with it and never runs.
    let parent = h.start::<SlotParent>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    h.signal(&parent, CANCEL).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&parent).await.unwrap(), Status::Canceled);
    let child_status: String =
        sqlx::query_scalar("SELECT status FROM one_program WHERE parent_id = $1")
            .bind(parent.as_str())
            .fetch_one(h.pool())
            .await
            .unwrap();
    assert_eq!(child_status, "canceled");
    h.advance(Duration::from_hours(3));
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&holder).await.unwrap(), Status::Succeeded);
    assert_eq!(ran.load(Ordering::SeqCst), 0, "no queued child ever ran");
}

/// A target that accepts every apply and never runs it is not hammered: after an apply that did
/// not show up, the reconciler waits before the next one.
#[tokio::test]
async fn a_target_that_never_converges_is_not_hammered() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    sqlx::query(
        "CREATE TABLE t_res (id TEXT PRIMARY KEY, generation BIGINT NOT NULL, spec TEXT NOT NULL,
             observed_generation BIGINT)",
    )
    .execute(h.pool())
    .await
    .unwrap();
    let runtime = Arc::new(Runtime {
        ignores: true,
        ..Runtime::default()
    });
    h.register(Reconcile(ResourceReconciler {
        runtime: runtime.clone(),
    }))
    .unwrap();
    sqlx::query("INSERT INTO t_res (id, generation, spec) VALUES ('res_c', 1, 'image:1')")
        .execute(h.pool())
        .await
        .unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    reconcile::ensure::<ResourceReconciler>(h.engine(), &mut tx, "res_c", StartOptions::default())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let drives = h.run_until_idle().await.unwrap();
    assert_eq!(drives, 1, "it parked instead of spinning");
    assert_eq!(runtime.applies.load(Ordering::SeqCst), 1);
    for _ in 0..10 {
        h.advance(reconcile::RECHECK);
        h.run_until_idle().await.unwrap();
    }
    // One apply per recheck interval at most (5 minutes: 10 more looks, every other one applies).
    let applies = runtime.applies.load(Ordering::SeqCst);
    assert!((5..=11).contains(&applies), "{applies} applies");
    assert_eq!(observed(&h, "res_c").await, None);
}
