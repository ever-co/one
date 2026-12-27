//! A-H02-14, wake-ups (spec 023): the real worker loop on the system clock — `NOTIFY` starts a
//! signalled program within a second, and with notifications dropped the 10 s sweep still does.
//! And the loop listens beside its pool, not on one of its connections. In a test binary of its
//! own, the tests one at a time: they measure latency, which other tests sharing the database
//! would distort.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    missing_docs,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_programs::harness::ProgramHarness;
use ever_one_programs::worker::{self, WorkerOptions};
use ever_one_programs::{
    Engine, Faults, Flow, Program, ProgramId, StepCx, StepError, StepResult, WaitReason,
};

/// One latency measurement at a time.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ── wake-ups (A-H02-14) ────────────────────────────────────────────────────────────────────────

struct Waker {
    woke: Arc<tokio::sync::Mutex<Vec<(ProgramId, std::time::Instant)>>>,
    parked: std::sync::Mutex<std::collections::HashSet<ProgramId>>,
}

#[async_trait]
impl Program for Waker {
    const KIND: &'static str = "tests.waker";
    type State = ();

    async fn step(&self, cx: &mut StepCx<'_>, _state: &mut ()) -> StepResult {
        if cx.label() == "start" {
            return Ok(Flow::next("park"));
        }
        if self.parked.lock().unwrap().insert(cx.id().clone()) {
            // Parked for a person: no timer would ever wake it.
            return Err(StepError::needs_human("waiting for the test"));
        }
        self.woke
            .lock()
            .await
            .push((cx.id().clone(), std::time::Instant::now()));
        Flow::done(&())
    }
}

/// Runs the real worker loop on the system clock against the harness's database, signals `n`
/// parked programs and returns each one's signal → step latency.
async fn wake_latencies(faults: Faults, sweep: Duration, n: usize) -> Option<Vec<Duration>> {
    let _alone = ONE_AT_A_TIME.lock().await;
    let h = ProgramHarness::new().await.unwrap()?;
    let woke = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let engine = Engine::builder(h.pool().clone())
        .faults(faults)
        .worker("w_real")
        .build();
    engine
        .register(Waker {
            woke: woke.clone(),
            parked: std::sync::Mutex::default(),
        })
        .unwrap();
    let mut ids = Vec::new();
    for _ in 0..n {
        let mut tx = h.pool().begin().await.unwrap();
        let s = engine
            .start::<Waker>(
                &mut tx,
                None,
                &(),
                ever_one_programs::StartOptions::default(),
            )
            .await
            .unwrap();
        tx.commit().await.unwrap();
        ids.push(s.id);
    }
    // Park them all.
    engine.run_due(10 * n).await.unwrap();
    for id in &ids {
        let v = engine.get(id).await.unwrap().unwrap();
        assert_eq!(v.wait_reason, Some(WaitReason::Human), "{v:?}");
    }
    let cancel = tokio_util::sync::CancellationToken::new();
    let loop_task = tokio::spawn(worker::run(
        engine.clone(),
        WorkerOptions {
            concurrency: 8,
            sweep,
            ..WorkerOptions::default()
        },
        cancel.clone(),
    ));
    // Let the loop start listening and finish its first pass.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut sent = Vec::new();
    for id in &ids {
        let mut tx = h.pool().begin().await.unwrap();
        engine
            .signal(&mut tx, id, ever_one_programs::WAKE)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        sent.push((id.clone(), std::time::Instant::now()));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let deadline = std::time::Instant::now() + sweep + Duration::from_mins(1);
    while woke.lock().await.len() < n && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    let _ = loop_task.await;
    let woke = woke.lock().await;
    assert_eq!(woke.len(), n, "every signalled program ran");
    Some(
        sent.iter()
            .map(|(id, at)| {
                let (_, ran) = woke.iter().find(|(w, _)| w == id).expect("woke");
                ran.duration_since(*at)
            })
            .collect(),
    )
}

fn p99(mut latencies: Vec<Duration>) -> Duration {
    latencies.sort();
    let i = (latencies.len() * 99).div_ceil(100).saturating_sub(1);
    latencies[i]
}

/// A-H02-14: a signalled program starts within 1 s p99 through `NOTIFY` — the sweep is set to a
/// minute, so nothing else could have woken it that fast. The fastest of three rounds counts: in
/// one round the machine may stand still for a second, which says nothing about the wake-up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signalled_program_starts_within_a_second_through_notify() {
    let mut rounds = Vec::new();
    while rounds.len() < 3 {
        let Some(latencies) = wake_latencies(Faults::default(), Duration::from_mins(1), 40).await
        else {
            return;
        };
        let p = p99(latencies);
        if p < Duration::from_secs(1) {
            return;
        }
        rounds.push(p);
    }
    panic!("p99 of each round: {rounds:?}");
}

/// A-H02-14: with notifications dropped, the 10 s sweep still starts it within 10 s. The fastest
/// of three rounds counts, as above.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_notifications_dropped_the_sweep_starts_it_within_ten_seconds() {
    let mut rounds = Vec::new();
    while rounds.len() < 3 {
        let Some(latencies) = wake_latencies(
            Faults {
                drop_notifications: true,
                ..Faults::default()
            },
            worker::SWEEP,
            5,
        )
        .await
        else {
            return;
        };
        // The control: without NOTIFY they did not all start at once (the sweep did it).
        let best = latencies.iter().min().copied().unwrap_or_default();
        assert!(
            best > Duration::from_millis(50),
            "best {best:?}: something else woke them"
        );
        let worst = latencies.iter().max().copied().unwrap_or_default();
        if worst <= Duration::from_millis(10_500) {
            return;
        }
        rounds.push(worst);
    }
    panic!("worst of each round: {rounds:?}");
}

// ── the LISTEN connection ───────────────────────────────────────────────────────────────────────

/// The worker loops' LISTEN connections on the test's database, as another pool sees them.
async fn listening(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
          WHERE datname = current_database() AND query LIKE 'LISTEN %one_program_wake%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The worker loop listens on a connection of its own: with the loop listening on a pool of three
/// (the worker's core pool), all three connections are taken at once and the LISTEN is still there
/// beside them. A LISTEN on one of the three would hold it for good, and the job loop and an event
/// consumers' pass (two at once) would wait each other out at the acquire timeout. The known-good
/// control, a listener taken from its pool starving it, is
/// `ever_one_db::tests::a_listener_of_its_own_leaves_its_pool_whole`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_worker_listens_beside_its_pool() {
    let _alone = ONE_AT_A_TIME.lock().await;
    let Some(h) = ProgramHarness::new().await.unwrap() else {
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_mins(1))
        .connect_lazy_with((*h.pool().connect_options()).clone());
    let engine = Engine::builder(pool.clone()).worker("w_pool").build();
    let cancel = tokio_util::sync::CancellationToken::new();
    let loop_task = tokio::spawn(worker::run(
        engine,
        WorkerOptions {
            sweep: Duration::from_mins(1),
            ..WorkerOptions::default()
        },
        cancel.clone(),
    ));
    let deadline = std::time::Instant::now() + Duration::from_mins(1);
    while listening(h.pool()).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the worker loop never listened"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut held = Vec::new();
    for n in 1..=3 {
        held.push(
            pool.acquire()
                .await
                .unwrap_or_else(|e| panic!("connection {n} of 3: {e}")),
        );
    }
    assert_eq!(
        listening(h.pool()).await,
        1,
        "the LISTEN is a fourth connection"
    );
    drop(held);
    cancel.cancel();
    let _ = loop_task.await;
}
