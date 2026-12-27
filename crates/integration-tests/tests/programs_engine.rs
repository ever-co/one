//! The engine — leases, steps, retries, deadlines, crash safety, wake-ups and the step budget, on
//! real Postgres. Each test makes a database of its own (`ProgramHarness`); without `DATABASE_URL`
//! they skip.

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

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::{
    BACKOFF_CAP, Faults, Flow, Point, Program, ProgramId, Spec, Status, StepCx, StepError,
    StepResult, WaitReason, backoff,
};
use programs_common::{Fake, count};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

// ── the 5-step reference program (A-H02-1) ─────────────────────────────────────────────────────

const FIVE: [&str; 5] = ["s1", "s2", "s3", "s4", "s5"];

struct Five {
    fake: Arc<Fake>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Steps {
    done: Vec<String>,
}

#[async_trait]
impl Program for Five {
    const KIND: &'static str = "tests.five";
    type State = Steps;

    fn spec(&self) -> Spec {
        Spec {
            start: "s1",
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut Steps) -> StepResult {
        let label = cx.label().to_owned();
        // The external effect, idempotent by the engine's key.
        self.fake.apply(&cx.idempotency_key(), &label);
        state.done.push(label.clone());
        match FIVE.iter().position(|l| *l == label) {
            Some(4) => Flow::done(&state.done),
            Some(i) => Ok(Flow::next(FIVE[i + 1])),
            None => Err(StepError::permanent(format!("no step {label}"))),
        }
    }
}

/// A-H02-1: a crash before, during (after the effect, before the commit) and after every step's
/// commit; each effect happens exactly once and the program succeeds.
#[tokio::test]
async fn a_crash_at_every_step_boundary_repeats_no_effect() {
    let Some(mut h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let fake = Fake::new();
    h.register(Five { fake: fake.clone() }).unwrap();
    for label in FIVE {
        for point in [Point::BeforeStep, Point::BeforeCommit, Point::AfterCommit] {
            let id = h.start::<Five>(None, &Steps::default()).await.unwrap();
            h.crash_at(label, point);
            h.run_until_idle().await.unwrap();
            assert!(
                h.crashes().hits().contains(&(label.to_owned(), point)),
                "the crash at {label} {point:?} happened"
            );
            if (label, point) != ("s5", Point::AfterCommit) {
                assert_ne!(h.status(&id).await.unwrap(), Status::Succeeded);
            }
            // A new process, after the dead one's lease.
            h = h.restart();
            h.run_until_idle().await.unwrap();
            let view = h.get(&id).await.unwrap();
            assert_eq!(
                view.status,
                Status::Succeeded,
                "{label} {point:?}: {view:?}"
            );
            let effects = fake.effects_of(&id);
            assert_eq!(
                effects.len(),
                5,
                "{label} {point:?}: every step had its effect: {effects:?}"
            );
            assert!(
                effects.values().all(|n| *n == 1),
                "{label} {point:?}: no effect happened twice: {effects:?}"
            );
            // The outcome is the steps in order, each once: the state committed with each step.
            assert_eq!(
                view.outcome,
                Some(serde_json::json!(FIVE)),
                "{label} {point:?}"
            );
        }
    }
    // The control: a crash after the effect and before the commit did call the target again
    // (with the same key), so the test above can see a repeat if the key were not stable.
    assert!(fake.calls("s3") > fake.effects()["s3"].len());
}

struct Blocking {
    fake: Arc<Fake>,
    inside: Arc<Notify>,
    hold: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl Program for Blocking {
    const KIND: &'static str = "tests.blocking";
    type State = Steps;

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut Steps) -> StepResult {
        match cx.label() {
            "start" => {
                self.fake.apply(&cx.idempotency_key(), "start");
                if self.hold.load(Ordering::SeqCst) {
                    self.inside.notify_one();
                    // Killed here, mid-step.
                    std::future::pending::<()>().await;
                }
                Ok(Flow::next("end"))
            }
            _ => Flow::done(&()),
        }
    }
}

/// A-H02-1, inside a step: the worker is killed while the step awaits, after its effect. The next
/// process re-runs the step with the same key; the effect still happens once.
#[tokio::test]
async fn a_kill_inside_a_step_resumes_at_that_step() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let fake = Fake::new();
    let inside = Arc::new(Notify::new());
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
    h.register(Blocking {
        fake: fake.clone(),
        inside: inside.clone(),
        hold: hold.clone(),
    })
    .unwrap();
    let id = h.start::<Blocking>(None, &Steps::default()).await.unwrap();
    let engine = h.engine().clone();
    let worker = tokio::spawn(async move { engine.run_due(10).await });
    inside.notified().await;
    worker.abort(); // kill -9
    let _ = worker.await;
    assert_eq!(h.status(&id).await.unwrap(), Status::Running);
    hold.store(false, Ordering::SeqCst);
    let h = h.restart();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    assert_eq!(fake.calls("start"), 2, "the step ran again");
    assert_eq!(fake.effects_of(&id)["start"], 1, "with the same key");
}

// ── leases (A-H02-2) ───────────────────────────────────────────────────────────────────────────

struct Hold {
    running: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
    inside: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Program for Hold {
    const KIND: &'static str = "tests.hold";
    type State = ();

    async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.inside.notify_one();
        self.release.notified().await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        Flow::done(&())
    }
}

/// Runs the lease scenario: worker A is inside the step when worker B looks for work.
async fn lease_scenario(faults: Faults) -> Option<(usize, usize, usize)> {
    let h = ProgramHarness::with_faults(faults).await.unwrap()?;
    let hold = Hold {
        running: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        runs: Arc::new(AtomicUsize::new(0)),
        inside: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let (peak, runs, inside, release) = (
        hold.peak.clone(),
        hold.runs.clone(),
        hold.inside.clone(),
        hold.release.clone(),
    );
    h.register(hold).unwrap();
    h.start::<Hold>(None, &()).await.unwrap();
    let a = h.worker("a");
    let b = h.worker("b");
    let run_a = tokio::spawn(async move { a.run_due(1).await.unwrap() });
    inside.notified().await;
    // B looks while A holds the program (with the control, B runs it too).
    let b_task = {
        let b = b.clone();
        tokio::spawn(async move { b.run_due(1).await.unwrap() })
    };
    // B either finds nothing to claim and returns, or (the control) enters the step too.
    let waited = std::time::Instant::now();
    while !b_task.is_finished()
        && peak.load(Ordering::SeqCst) < 2
        && waited.elapsed() < Duration::from_mins(1)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let peak_seen = peak.load(Ordering::SeqCst);
    // Let both finish (two permits: one per possible runner).
    release.notify_waiters();
    release.notify_one();
    release.notify_one();
    let a_ran = run_a.await.unwrap();
    let b_ran = tokio::time::timeout(Duration::from_mins(1), b_task)
        .await
        .map_or(0, |r| r.unwrap_or(0));
    Some((peak_seen, runs.load(Ordering::SeqCst), a_ran + b_ran))
}

/// A-H02-2: two workers never run one program at once; the control without the lease does.
#[tokio::test]
async fn two_workers_never_run_one_program_at_once() {
    let Some((peak, runs, drives)) = lease_scenario(Faults::default()).await else {
        return;
    };
    assert_eq!(peak, 1, "one runner at a time");
    assert_eq!(runs, 1, "the step ran once");
    assert_eq!(drives, 1, "the second worker found nothing to claim");

    // Known-good control: the lease disabled, the second worker runs the same program.
    let (peak, runs, _) = lease_scenario(Faults {
        ignore_lease: true,
        ..Faults::default()
    })
    .await
    .expect("database");
    assert_eq!(
        peak, 2,
        "without the lease both workers are inside the step"
    );
    assert_eq!(runs, 2);
}

/// A lease past its time is taken over by any worker; a renewing heartbeat keeps it.
#[tokio::test]
async fn an_expired_lease_is_taken_over_and_a_live_one_is_not() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let fake = Fake::new();
    h.register(Five { fake: fake.clone() }).unwrap();
    let id = h.start::<Five>(None, &Steps::default()).await.unwrap();
    h.crash_at("s2", Point::BeforeStep);
    h.run_until_idle().await.unwrap();
    // 119 s later the dead worker's lease still holds.
    h.advance(Duration::from_secs(119));
    assert_eq!(h.worker("other").run_due(10).await.unwrap(), 0);
    h.advance(Duration::from_secs(2));
    assert_eq!(h.worker("other").run_due(10).await.unwrap(), 1);
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
}

// ── retries (A-H02-5) ──────────────────────────────────────────────────────────────────────────

struct Flaky {
    /// Transient failures before each label succeeds.
    fail_first: usize,
    seen: Arc<AtomicUsize>,
}

#[async_trait]
impl Program for Flaky {
    const KIND: &'static str = "tests.flaky";
    type State = u32;

    fn spec(&self) -> Spec {
        Spec {
            max_attempts: 6,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, tries: &mut u32) -> StepResult {
        self.seen.fetch_add(1, Ordering::SeqCst);
        match cx.label() {
            "start" | "second" => {
                if usize::try_from(cx.attempt()).unwrap() <= self.fail_first {
                    return Err(StepError::transient(format!("try {}", cx.attempt())));
                }
                *tries += cx.attempt();
                if cx.label() == "start" {
                    Ok(Flow::next("second"))
                } else {
                    Flow::done(tries)
                }
            }
            other => Err(StepError::permanent(other)),
        }
    }
}

#[test]
fn backoff_doubles_from_two_seconds_with_jitter_and_caps_at_five_minutes() {
    let id = ProgramId::new();
    for failures in 1..=20 {
        let full = Duration::from_secs(2)
            .checked_mul(2_u32.pow(u32::try_from(failures - 1).unwrap().min(20)))
            .unwrap()
            .min(BACKOFF_CAP);
        let d = backoff(&id, failures);
        assert!(
            d >= full / 2 && d <= full,
            "{failures}: {d:?} within {full:?}"
        );
    }
    assert!(backoff(&id, 30) <= BACKOFF_CAP);
    // Jitter spreads programs that fail together.
    let spread: std::collections::BTreeSet<u128> = (0..20)
        .map(|_| backoff(&ProgramId::new(), 6).as_millis())
        .collect();
    assert!(spread.len() > 10, "{spread:?}");
}

/// A-H02-5: transient failures back off and retry; attempts reset when the label changes.
#[tokio::test]
async fn transient_failures_back_off_and_attempts_reset_per_label() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let seen = Arc::new(AtomicUsize::new(0));
    h.register(Flaky {
        fail_first: 3,
        seen: seen.clone(),
    })
    .unwrap();
    let id = h.start::<Flaky>(None, &0).await.unwrap();
    for (label, failures) in [("start", 1..=3), ("second", 1..=3)] {
        for n in failures {
            h.run_until_idle().await.unwrap();
            let view = h.get(&id).await.unwrap();
            assert_eq!(view.label, label);
            assert_eq!(view.status, Status::Waiting);
            assert_eq!(view.wait_reason, Some(WaitReason::Retry));
            assert_eq!(view.attempts, n, "{label}: attempts count this label only");
            let wait = view.next_run_at - h.engine().now();
            let full = Duration::from_secs(2_u64 << (n - 1));
            assert!(
                wait >= full / 2 && wait <= full,
                "{label} failure {n}: waits {wait} within {full:?}"
            );
            // Not before its time.
            h.advance(
                Duration::try_from(wait)
                    .unwrap()
                    .checked_sub(Duration::from_millis(1))
                    .unwrap(),
            );
            assert_eq!(h.run_until_idle().await.unwrap(), 0);
            h.advance(Duration::from_millis(1));
        }
    }
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Succeeded, "{view:?}");
    assert_eq!(
        view.outcome,
        Some(serde_json::json!(8)),
        "4th try of each label"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 8);
}

/// A-H02-5: past `max_attempts` a transient failure fails the program.
#[tokio::test]
async fn attempts_run_out_and_the_program_fails() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let seen = Arc::new(AtomicUsize::new(0));
    h.register(Flaky {
        fail_first: 100,
        seen: seen.clone(),
    })
    .unwrap();
    let id = h.start::<Flaky>(None, &0).await.unwrap();
    for _ in 0..10 {
        h.run_until_idle().await.unwrap();
        h.advance(BACKOFF_CAP);
    }
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Failed);
    assert_eq!(seen.load(Ordering::SeqCst), 6, "max_attempts tries");
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|e| e.contains("gave up after 6 attempts")),
        "{view:?}"
    );
}

struct Outcomes {
    seen: Arc<AtomicUsize>,
    /// Programs that already asked for a person (the person "acted" when it runs again).
    asked: std::sync::Mutex<std::collections::HashSet<ProgramId>>,
}

#[derive(Debug, Serialize, Deserialize)]
enum Mode {
    Permanent,
    Human,
}

#[async_trait]
impl Program for Outcomes {
    const KIND: &'static str = "tests.outcomes";
    type State = Mode;

    async fn step(&self, cx: &mut StepCx<'_>, mode: &mut Mode) -> StepResult {
        self.seen.fetch_add(1, Ordering::SeqCst);
        match mode {
            Mode::Permanent => Err(StepError::permanent("the target refused")),
            Mode::Human => {
                if self.asked.lock().unwrap().insert(cx.id().clone()) {
                    return Err(StepError::needs_human("approve the firewall change"));
                }
                Flow::done(&cx.attempt())
            }
        }
    }
}

/// A-H02-5: `Permanent` fails at once; `NeedsHuman` waits — not on a timer — and resumes on `wake`.
#[tokio::test]
async fn permanent_fails_at_once_and_needs_human_waits_for_wake() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let seen = Arc::new(AtomicUsize::new(0));
    h.register(Outcomes {
        seen: seen.clone(),
        asked: std::sync::Mutex::default(),
    })
    .unwrap();

    let permanent = h.start::<Outcomes>(None, &Mode::Permanent).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&permanent).await.unwrap();
    assert_eq!(view.status, Status::Failed);
    assert_eq!(view.last_error.as_deref(), Some("the target refused"));
    assert_eq!(seen.load(Ordering::SeqCst), 1, "no retry");

    let human = h.start::<Outcomes>(None, &Mode::Human).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&human).await.unwrap();
    assert_eq!(
        (view.status, view.wait_reason),
        (Status::Waiting, Some(WaitReason::Human))
    );
    assert_eq!(
        view.last_error.as_deref(),
        Some("approve the firewall change")
    );
    assert_eq!(count(h.pool(), &human, "program.needs_human").await, 1);
    // A day later it still waits.
    h.advance(Duration::from_hours(24));
    assert_eq!(h.run_until_idle().await.unwrap(), 0);
    assert_eq!(h.status(&human).await.unwrap(), Status::Waiting);
    h.signal(&human, ever_one_programs::WAKE).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&human).await.unwrap();
    assert_eq!(view.status, Status::Succeeded);
    assert_eq!(
        view.outcome,
        Some(serde_json::json!(1)),
        "fresh attempts after the wake"
    );
}

// ── deadlines (A-H02-6) ────────────────────────────────────────────────────────────────────────

struct Slow;

#[async_trait]
impl Program for Slow {
    const KIND: &'static str = "tests.slow";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            deadline: Some(Duration::from_mins(10)),
            hard_deadline: Some(Duration::from_mins(30)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        // Waiting for a server that never boots: poll every minute.
        Ok(Flow::sleep(cx.now(), Duration::from_mins(1)))
    }
}

/// A-H02-6: the soft deadline raises `program.overdue` once, the hard one fails the program with
/// `deadline_exceeded` once, on the fake clock.
#[tokio::test]
async fn soft_and_hard_deadlines_fire_once_each() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Slow).unwrap();
    let id = h.start::<Slow>(None, &()).await.unwrap();
    for minute in 0..=40 {
        h.run_until_idle().await.unwrap();
        let overdue = count(h.pool(), &id, "program.overdue").await;
        assert_eq!(overdue, usize::from(minute >= 10), "minute {minute}");
        let status = h.status(&id).await.unwrap();
        if minute < 30 {
            assert_eq!(status, Status::Waiting, "minute {minute}");
        } else {
            assert_eq!(status, Status::Failed, "minute {minute}");
        }
        h.advance(Duration::from_mins(1));
    }
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.last_error.as_deref(), Some("deadline_exceeded"));
    assert_eq!(
        view.outcome,
        Some(serde_json::json!({ "reason": "deadline_exceeded" }))
    );
    let failed = programs_common::outbox(h.pool(), &id)
        .await
        .iter()
        .filter(|(t, d)| t == "program.transition" && d["status"] == "failed")
        .count();
    assert_eq!(failed, 1, "the hard deadline fired once");
    assert_eq!(
        count(h.pool(), &id, "program.recovered").await,
        1,
        "the page closes once"
    );
}

/// A-H02-6, for a program parked with no timer: the deadline wakes it to raise the page.
#[tokio::test]
async fn a_deadline_reaches_a_program_waiting_for_a_person() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    struct Stuck;
    #[async_trait]
    impl Program for Stuck {
        const KIND: &'static str = "tests.stuck";
        type State = ();
        fn spec(&self) -> Spec {
            Spec {
                deadline: Some(Duration::from_mins(5)),
                ..Spec::DEFAULT
            }
        }
        async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
            Err(StepError::needs_human("look at me"))
        }
    }
    h.register(Stuck).unwrap();
    let id = h.start::<Stuck>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(count(h.pool(), &id, "program.overdue").await, 0);
    h.advance(Duration::from_mins(6));
    h.run_until_idle().await.unwrap();
    assert_eq!(count(h.pool(), &id, "program.overdue").await, 1);
    h.advance(Duration::from_mins(60));
    h.run_until_idle().await.unwrap();
    assert_eq!(count(h.pool(), &id, "program.overdue").await, 1, "once");
    assert_eq!(h.status(&id).await.unwrap(), Status::Waiting);
}

// ── the step budget (A-H02-14) ─────────────────────────────────────────────────────────────────

struct OverBudget;

const ONE_SECOND_TO_START: &[(&str, Duration)] = &[("start", Duration::from_secs(1))];

#[async_trait]
impl Program for OverBudget {
    const KIND: &'static str = "tests.overbudget";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            label_budgets: ONE_SECOND_TO_START,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        let key = cx.idempotency_key();
        sqlx::query("INSERT INTO t_written (key) VALUES ($1)")
            .bind(key)
            .execute(cx.tx().await?)
            .await?;
        // Far past the budget, so a drop at the budget is told apart from a finished step even
        // when the machine stands still for a while.
        tokio::time::sleep(Duration::from_mins(10)).await;
        Flow::done(&())
    }
}

/// A-H02-14: a step over its budget is dropped, and nothing it wrote commits.
#[tokio::test]
async fn a_step_over_its_budget_is_dropped_without_a_commit() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    sqlx::query("CREATE TABLE t_written (key TEXT)")
        .execute(h.pool())
        .await
        .unwrap();
    h.register(OverBudget).unwrap();
    let id = h.start::<OverBudget>(None, &()).await.unwrap();
    let started = std::time::Instant::now();
    h.run_until_idle().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_mins(5),
        "dropped at the budget (1 s), not after the step's ten minutes: {:?}",
        started.elapsed()
    );
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.wait_reason, Some(WaitReason::Retry));
    assert!(
        view.last_error
            .as_deref()
            .is_some_and(|e| e.contains("budget")),
        "{view:?}"
    );
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM t_written")
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(written, 0, "the dropped step's write did not commit");
}

/// A program started in a transaction that rolls back never existed.
#[tokio::test]
async fn a_start_in_a_rolled_back_transaction_leaves_nothing() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Slow).unwrap();
    let mut tx = h.pool().begin().await.unwrap();
    let started = h
        .engine()
        .start::<Slow>(
            &mut tx,
            None,
            &(),
            ever_one_programs::StartOptions::default(),
        )
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(h.engine().get(&started.id).await.unwrap().is_none());
    assert_eq!(h.run_until_idle().await.unwrap(), 0);
}

// ── regressions ────────────────────────────────────────────────────────────────────────────────

struct Long {
    pool: sqlx::PgPool,
    clock: Arc<ever_one_test_utils::FixedClock>,
    inside: Arc<Notify>,
    release: Arc<Notify>,
    second: Arc<AtomicUsize>,
}

#[async_trait]
impl Program for Long {
    const KIND: &'static str = "tests.long";
    type State = ();

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        if cx.label() == "start" {
            // A step that runs past the lease (130 s of a 120 s lease), the heartbeat renewing it
            // meanwhile, as time passes in steps far shorter than the lease.
            for _ in 0..10 {
                self.clock.advance(time::Duration::seconds(13));
                let renewed = ever_one_core::Clock::now(&*self.clock) + ever_one_programs::LEASE
                    - time::Duration::seconds(1);
                loop {
                    let until: Option<time::OffsetDateTime> =
                        sqlx::query_scalar("SELECT lease_until FROM one_program WHERE id = $1")
                            .bind(cx.id().to_string())
                            .fetch_one(&self.pool)
                            .await
                            .unwrap();
                    if until.is_some_and(|until| until > renewed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            return Ok(Flow::next("second"));
        }
        self.second.fetch_add(1, Ordering::SeqCst);
        self.inside.notify_one();
        self.release.notified().await;
        Flow::done(&())
    }
}

/// A step longer than the lease commits a lease that is still valid by the clock at the commit,
/// so neither this process nor another can claim the program while its next step runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_longer_than_the_lease_keeps_the_program_to_itself() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let (inside, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let second = Arc::new(AtomicUsize::new(0));
    h.register(Long {
        pool: h.pool().clone(),
        clock: h.shared_clock(),
        inside: inside.clone(),
        release: release.clone(),
        second: second.clone(),
    })
    .unwrap();
    let engine = h
        .engine()
        .with_lease(ever_one_programs::LEASE, Duration::from_millis(50));
    let id = h.start::<Long>(None, &()).await.unwrap();
    let first = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.run_due(1).await.unwrap() })
    };
    inside.notified().await;
    assert_eq!(
        engine.run_due(1).await.unwrap(),
        0,
        "the same process finds nothing"
    );
    assert_eq!(
        h.worker("other").run_due(1).await.unwrap(),
        0,
        "nor does another"
    );
    release.notify_one();
    first.await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    assert_eq!(second.load(Ordering::SeqCst), 1, "the second step ran once");
}

/// A hard deadline ends a program waiting for a person (it does not spin re-parking).
#[tokio::test]
async fn a_hard_deadline_ends_a_wait_for_a_person() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    struct Forgotten;
    #[async_trait]
    impl Program for Forgotten {
        const KIND: &'static str = "tests.forgotten";
        type State = ();
        fn spec(&self) -> Spec {
            Spec {
                hard_deadline: Some(Duration::from_mins(10)),
                ..Spec::DEFAULT
            }
        }
        async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
            Err(StepError::needs_human("nobody will come"))
        }
    }
    h.register(Forgotten).unwrap();
    let id = h.start::<Forgotten>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    h.advance(Duration::from_mins(11));
    let drives = h.run_until_idle().await.unwrap();
    assert!(drives <= 2, "{drives} drives");
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.status, Status::Failed);
    assert_eq!(view.last_error.as_deref(), Some("deadline_exceeded"));
}

/// A panicking step is a counted transient failure: retried after back-off, then failed. Its
/// payload may quote a value the step held: it is logged on the server, never kept in the program's
/// last error, which whoever may read programs sees.
#[tokio::test]
async fn a_panicking_step_is_retried_and_counted() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    struct Panics;
    #[async_trait]
    impl Program for Panics {
        const KIND: &'static str = "tests.panics";
        type State = ();
        fn spec(&self) -> Spec {
            Spec {
                max_attempts: 2,
                ..Spec::DEFAULT
            }
        }
        #[allow(clippy::panic, reason = "the panic is the test")]
        async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
            panic!("boom: secret-value-7f3k9q");
        }
    }
    h.register(Panics).unwrap();
    let id = h.start::<Panics>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    let view = h.get(&id).await.unwrap();
    assert_eq!(view.wait_reason, Some(WaitReason::Retry), "{view:?}");
    assert_eq!(view.attempts, 1);
    assert_eq!(
        view.last_error.as_deref(),
        Some("the step panicked"),
        "{view:?}"
    );
    h.advance(BACKOFF_CAP);
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Failed);
}

struct AsksLater {
    asked: std::sync::Mutex<bool>,
}

#[async_trait]
impl Program for AsksLater {
    const KIND: &'static str = "tests.askslater";
    type State = u32;

    async fn step(&self, cx: &mut StepCx<'_>, looks: &mut u32) -> StepResult {
        match cx.label() {
            "start" if *looks == 0 => {
                *looks += 1;
                Ok(Flow::sleep(cx.now(), Duration::from_hours(1)))
            }
            "start" => Ok(Flow::next("ask")),
            _ => {
                let mut asked = self.asked.lock().unwrap();
                if *asked {
                    return Flow::done(&());
                }
                *asked = true;
                Err(StepError::needs_human("approve"))
            }
        }
    }
}

/// A `wake` that arrives while nothing waits for one is spent, not kept for a later wait for a
/// person (which only a later `wake` ends).
#[tokio::test]
async fn a_stray_wake_does_not_end_a_later_wait_for_a_person() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(AsksLater {
        asked: std::sync::Mutex::default(),
    })
    .unwrap();
    let id = h.start::<AsksLater>(None, &0).await.unwrap();
    h.run_until_idle().await.unwrap(); // polling for an hour
    h.signal(&id, ever_one_programs::WAKE).await.unwrap(); // nobody asked yet
    h.run_until_idle().await.unwrap(); // looks again, then asks a person
    let view = h.get(&id).await.unwrap();
    assert_eq!(
        (view.label.as_str(), view.wait_reason),
        ("ask", Some(WaitReason::Human)),
        "the stray wake did not answer the question: {view:?}"
    );
    // The control: a wake now answers it.
    h.signal(&id, ever_one_programs::WAKE).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
}

struct Polls {
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Program for Polls {
    const KIND: &'static str = "tests.polls";
    type State = ();

    fn spec(&self) -> Spec {
        Spec {
            deadline: Some(Duration::from_mins(10)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(Flow::sleep(cx.now(), Duration::from_hours(1)))
    }
}

/// The soft deadline's page does not run a waiting step before its time.
#[tokio::test]
async fn a_soft_deadline_pages_without_running_the_step_early() {
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let runs = Arc::new(AtomicUsize::new(0));
    h.register(Polls { runs: runs.clone() }).unwrap();
    let id = h.start::<Polls>(None, &()).await.unwrap();
    h.run_until_idle().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    h.advance(Duration::from_mins(11));
    h.run_until_idle().await.unwrap();
    assert_eq!(count(h.pool(), &id, "program.overdue").await, 1);
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "the poll still waits for its hour"
    );
    h.advance(Duration::from_mins(50));
    h.run_until_idle().await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    // No transition was published for the page-only boundary.
    let transitions = programs_common::outbox(h.pool(), &id)
        .await
        .iter()
        .filter(|(t, _)| t == "program.transition")
        .count();
    assert_eq!(
        transitions, 3,
        "started, parked, parked again after the hour"
    );
}

// ── spec 082 / H61: a program found again by its request key ──────────────────────────────────

/// What an action starts for a request: it runs for an hour, then answers an address.
struct Requested;

#[async_trait]
impl Program for Requested {
    const KIND: &'static str = "tests.requested";
    type State = serde_json::Value;

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut serde_json::Value) -> StepResult {
        if state.get("begun").is_none() {
            *state = serde_json::json!({ "begun": true });
            return Ok(Flow::sleep(cx.now(), Duration::from_hours(1)));
        }
        Flow::done(&serde_json::json!({ "address": "https://requested.example.org" }))
    }
}

/// A program an action started for a request key is found again, read-only, by the same requester
/// in the same workspace only: not by another run, not by a person (with the same text as their
/// key), not in another workspace, not under another key. The same key again answers the program it
/// started and starts nothing; an ended program is found with its result; a start for a key with no
/// workspace, or by nobody, is refused.
#[tokio::test]
async fn a_program_is_found_by_its_request_key_by_its_requester_only() {
    use ever_one_core::{AccountId, Principal, SessionId, WorkspaceId};
    use ever_one_programs::{Request, StartOptions};

    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Requested).unwrap();
    let workspace = WorkspaceId::new();
    let saver = AccountId::new();
    let run = |id: &str| Principal::Workflow {
        on_behalf_of: saver,
        workspace,
        workflow: "wfl_requested".into(),
        run: id.into(),
        step: Some("go".into()),
        team_sso: false,
        sign_in_method: None,
        permissions: Vec::new(),
    };
    let ours = run("wfr_ours");
    let theirs = run("wfr_theirs");
    let person = Principal::Account {
        account: saver,
        session: SessionId::new(),
    };
    let key = "wfr_ours:go:1";
    let options = |workspace| StartOptions {
        workspace,
        created_by: None,
        on_conflict: None,
    };
    let engine = h.engine();
    let mut tx = h.pool().begin().await.unwrap();
    let started = engine
        .start_keyed(
            &mut tx,
            Requested::KIND,
            None,
            serde_json::json!({}),
            options(Some(workspace)),
            Request { key, by: &ours },
        )
        .await
        .unwrap();
    // The same key again: the program it started, nothing new.
    let again = engine
        .start_keyed(
            &mut tx,
            Requested::KIND,
            None,
            serde_json::json!({}),
            options(Some(workspace)),
            Request { key, by: &ours },
        )
        .await
        .unwrap();
    assert_eq!(again.id, started.id, "one key, one program");
    tx.commit().await.unwrap();
    let programs: i64 = sqlx::query_scalar("SELECT count(*) FROM one_program")
        .fetch_one(h.pool())
        .await
        .unwrap();
    assert_eq!(programs, 1);

    let mut conn = h.pool().acquire().await.unwrap();
    let found = engine
        .by_request(&mut conn, workspace, Request { key, by: &ours })
        .await
        .unwrap()
        .expect("found by its requester");
    assert_eq!(found.id, started.id);
    assert!(!found.status.is_final(), "{found:?}");
    for (who, by, workspace, key) in [
        ("another run", &theirs, workspace, key),
        ("a person, with the same text", &person, workspace, key),
        ("another workspace", &ours, WorkspaceId::new(), key),
        ("another key", &ours, workspace, "wfr_ours:go:2"),
    ] {
        assert!(
            engine
                .by_request(&mut conn, workspace, Request { key, by })
                .await
                .unwrap()
                .is_none(),
            "{who} finds nothing"
        );
    }
    // Nobody signed in has no keys: finds nothing, starts nothing.
    assert!(
        engine
            .by_request(
                &mut conn,
                workspace,
                Request {
                    key,
                    by: &Principal::Anonymous
                }
            )
            .await
            .unwrap()
            .is_none()
    );
    for (who, by, workspace) in [
        ("nobody", &Principal::Anonymous, Some(workspace)),
        ("no workspace", &ours, None),
    ] {
        let refused = engine
            .start_keyed(
                &mut conn,
                Requested::KIND,
                None,
                serde_json::json!({}),
                options(workspace),
                Request {
                    key: "wfr_ours:go:3",
                    by,
                },
            )
            .await;
        assert!(
            matches!(refused, Err(ever_one_core::OneError::Invalid(_))),
            "{who}: {refused:?}"
        );
    }

    // Ended: found with its result.
    h.run_until_idle().await.unwrap();
    h.advance(Duration::from_hours(1) + Duration::from_secs(1));
    h.run_until_idle().await.unwrap();
    let ended = engine
        .by_request(&mut conn, workspace, Request { key, by: &ours })
        .await
        .unwrap()
        .expect("still found once it ended");
    assert_eq!(ended.status, Status::Succeeded, "{ended:?}");
    assert_eq!(
        ended.outcome,
        Some(serde_json::json!({ "address": "https://requested.example.org" }))
    );
}

/// A request key answers only a program of the kind it started. The same key asked for another kind
/// is refused (`Conflict`) and starts nothing; the program it started stays the only one.
#[tokio::test]
async fn a_request_key_answers_only_a_program_of_its_own_kind() {
    use ever_one_core::{AccountId, Principal, WorkspaceId};
    use ever_one_programs::{Request, StartOptions};

    struct Other;
    #[async_trait]
    impl Program for Other {
        const KIND: &'static str = "tests.other";
        type State = serde_json::Value;
        async fn step(&self, _cx: &mut StepCx<'_>, _state: &mut serde_json::Value) -> StepResult {
            Flow::done(&serde_json::json!({}))
        }
    }

    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Requested).unwrap();
    h.register(Other).unwrap();
    let workspace = WorkspaceId::new();
    let by = Principal::Workflow {
        on_behalf_of: AccountId::new(),
        workspace,
        workflow: "wfl_requested".into(),
        run: "wfr_kinds".into(),
        step: Some("go".into()),
        team_sso: false,
        sign_in_method: None,
        permissions: Vec::new(),
    };
    let key = "wfr_kinds:go:1";
    let options = || StartOptions {
        workspace: Some(workspace),
        created_by: None,
        on_conflict: None,
    };
    let engine = h.engine();
    let mut tx = h.pool().begin().await.unwrap();
    let started = engine
        .start_keyed(
            &mut tx,
            Requested::KIND,
            None,
            serde_json::json!({}),
            options(),
            Request { key, by: &by },
        )
        .await
        .unwrap();
    let other = engine
        .start_keyed(
            &mut tx,
            Other::KIND,
            None,
            serde_json::json!({}),
            options(),
            Request { key, by: &by },
        )
        .await;
    assert!(
        matches!(other, Err(ever_one_core::OneError::Conflict(_))),
        "another kind under the same key: {other:?}"
    );
    tx.commit().await.unwrap();
    let programs: Vec<String> = sqlx::query_scalar("SELECT id FROM one_program")
        .fetch_all(h.pool())
        .await
        .unwrap();
    assert_eq!(
        programs,
        vec![started.id.to_string()],
        "nothing else started"
    );
}

/// Spec 082: several programs of a workspace are read at once through the starter a plugin holds,
/// each as `get` reads it, whether it ended or not; an id with no program, another workspace's
/// program and an installation program are left out; no ids read nothing.
#[tokio::test]
async fn several_programs_are_read_at_once_each_as_it_reads_alone() {
    use ever_one_core::WorkspaceId;
    use ever_one_programs::{StartOptions, Starter};

    /// Starts a program of [`Five`] on `subject` in `workspace` (none: an installation's).
    async fn start_in(
        h: &ProgramHarness,
        subject: &str,
        workspace: Option<WorkspaceId>,
    ) -> ProgramId {
        let options = StartOptions {
            workspace,
            ..StartOptions::default()
        };
        h.start_with::<Five>(Some(subject), &Steps::default(), options)
            .await
            .unwrap()
            .id
    }

    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Five { fake: Fake::new() }).unwrap();
    let workspace = WorkspaceId::new();
    let ended = start_in(&h, "srv_a", Some(workspace)).await;
    h.run_until_idle().await.unwrap();
    let going = start_in(&h, "srv_b", Some(workspace)).await;
    let elsewhere = start_in(&h, "srv_c", Some(WorkspaceId::new())).await;
    let installation = start_in(&h, "srv_d", None).await;
    let starter = Starter::new(h.engine());
    let mut conn = h.pool().acquire().await.unwrap();
    let mut read = starter
        .get_many(
            &mut conn,
            workspace,
            &[
                going.clone(),
                ProgramId::new(),
                elsewhere.clone(),
                ended.clone(),
                installation.clone(),
            ],
        )
        .await
        .unwrap();
    read.sort_by(|a, b| a.id.cmp(&b.id));
    let mut alone = Vec::new();
    for id in [&ended, &going] {
        alone.push(starter.get(&mut conn, id).await.unwrap().unwrap());
    }
    alone.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(
        read, alone,
        "each as it reads alone; the id with no program, another workspace's and an \
         installation program left out"
    );
    let ended_of = |id: &ProgramId| {
        read.iter()
            .find(|view| &view.id == id)
            .map(|view| view.status.is_final())
    };
    assert_eq!(
        (ended_of(&ended), ended_of(&going)),
        (Some(true), Some(false))
    );
    assert!(
        starter
            .get_many(&mut conn, workspace, &[])
            .await
            .unwrap()
            .is_empty()
    );
}

/// Spec 081: the newest program of a kind on a subject in a workspace is found while it runs or
/// waits, through the starter a plugin holds; not in another workspace, of another kind or on
/// another subject, and not once it ended.
#[tokio::test]
async fn an_active_program_of_a_kind_on_a_subject_is_found_until_it_ends() {
    use ever_one_core::WorkspaceId;
    use ever_one_programs::{StartOptions, Starter};

    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    h.register(Five { fake: Fake::new() }).unwrap();
    let workspace = WorkspaceId::new();
    let id = h
        .start_with::<Five>(
            Some("srv_a"),
            &Steps::default(),
            StartOptions {
                workspace: Some(workspace),
                ..StartOptions::default()
            },
        )
        .await
        .unwrap()
        .id;
    let starter = Starter::new(h.engine());
    let mut conn = h.pool().acquire().await.unwrap();
    let found = starter
        .active_of(&mut conn, workspace, Five::KIND, "srv_a")
        .await
        .unwrap()
        .expect("found while it runs");
    assert_eq!(found.id, id);
    for (why, ws, kind, subject) in [
        ("another workspace", WorkspaceId::new(), Five::KIND, "srv_a"),
        ("another kind", workspace, "tests.other", "srv_a"),
        ("another subject", workspace, Five::KIND, "srv_b"),
    ] {
        assert!(
            starter
                .active_of(&mut conn, ws, kind, subject)
                .await
                .unwrap()
                .is_none(),
            "{why}"
        );
    }
    drop(conn);
    h.run_until_idle().await.unwrap();
    assert_eq!(h.status(&id).await.unwrap(), Status::Succeeded);
    let mut conn = h.pool().acquire().await.unwrap();
    assert!(
        starter
            .active_of(&mut conn, workspace, Five::KIND, "srv_a")
            .await
            .unwrap()
            .is_none(),
        "ended: not active"
    );
}
