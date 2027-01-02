//! The scheduler on the fake engine with a fake clock (spec 040 / H19): one run per occurrence, the
//! concurrency policies (A-H19-3, node), the per-node cap (A-H19-15), deadlines, retries and exit
//! reasons (A-H19-5), what an apply accepts, reports through a cut link (A-H19-2) and the catch-up
//! after the agent was down (A-H19-4).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test: a failed assertion is the failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_node_proto::job::{Concurrency, JobReport, JobSpec, JobsSuspend};
use ever_one_node_proto::runtime::{
    Limits, NetworkSpec, NodeState, ProcessSpec, Restart, network_name,
};
use time::OffsetDateTime;
use time::macros::datetime;

use super::{BufferedReports, Clock, ReportBuffer, Reports, Scheduler, ms};
use crate::engine::FakeEngine;
use crate::link::Outbox;
use crate::runs::Runs;
use crate::workloads::{ApplyError, Workloads};

struct FakeClock(Mutex<OffsetDateTime>);

impl FakeClock {
    fn set(&self, t: OffsetDateTime) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = t;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct Collected(Mutex<Vec<JobReport>>);

impl Reports for Collected {
    fn report(&self, report: &JobReport) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(report.clone());
    }
}

impl Collected {
    fn all(&self) -> Vec<JobReport> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn count(&self, state: &str) -> usize {
        self.all().iter().filter(|r| r.state == state).count()
    }
}

const T0: OffsetDateTime = datetime!(2026-11-29 10:00:30 UTC);

fn web() -> ProcessSpec {
    ProcessSpec {
        volumes: Vec::new(),
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "env_1".into(),
        resource: "res_1".into(),
        process: "web".into(),
        release: "rel_1".into(),
        image: "ghcr.io/acme/web@sha256:0000000000000000000000000000000000000000000000000000000000000001".into(),
        command: vec![],
        args: vec![],
        env: BTreeMap::new(),
        ports: vec![],
        limits: Limits::default(),
        restart: Restart::default(),
        user: None,
        template: None,
        spec_hash: None,
        replicas: 1,
        network: network_name("prj_1", "env_1"),
        extra_networks: Vec::new(),
        app_aliases: Vec::new(),
        app_only: false,
        aliases: Vec::new(),
        readiness: None,
        liveness: None,
        runtime: None,
        rollout: None,
        stop_grace_s: None,
        depends_on: Vec::new(),
        secret_env: Vec::new(),
        files: Vec::new(),
        metrics: None,
    }
}

fn job(name: &str, command: &[&str], concurrency: Concurrency) -> JobSpec {
    JobSpec {
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "env_1".into(),
        resource: "res_1".into(),
        name: name.into(),
        process: "web".into(),
        release: "rel_1".into(),
        cron: "* * * * *".into(),
        timezone: None,
        suspended: false,
        command: command.iter().map(|s| (*s).to_owned()).collect(),
        env: BTreeMap::new(),
        volumes: true,
        concurrency,
        starting_deadline_s: 30,
        active_deadline_s: 3600,
        retries: 0,
        backoff_base_s: 10,
        backoff_max_s: 600,
        cpu_millis: 0,
        memory_mib: 0,
        exec: false,
    }
}

fn state(generation: u64, jobs: Vec<JobSpec>) -> NodeState {
    NodeState {
        generation,
        networks: vec![NetworkSpec {
            name: network_name("prj_1", "env_1"),
            labels: BTreeMap::new(),
        }],
        processes: vec![web()],
        jobs,
        ..NodeState::default()
    }
}

struct Node {
    engine: Arc<FakeEngine>,
    workloads: Arc<Workloads>,
    runs: Arc<Runs>,
    clock: Arc<FakeClock>,
    reports: Arc<Collected>,
    scheduler: Scheduler,
}

async fn node(jobs: Vec<JobSpec>, cap: usize) -> Node {
    node_at(jobs, cap, None, T0).await
}

/// A node whose agent starts at `first`, keeping the scheduler's state in `dir`.
async fn node_at(
    jobs: Vec<JobSpec>,
    cap: usize,
    dir: Option<&Path>,
    first: OffsetDateTime,
) -> Node {
    let engine = Arc::new(FakeEngine::new());
    let workloads = Arc::new(Workloads::new(engine.clone(), None));
    workloads.apply(&state(1, jobs)).await.unwrap();
    let runs = Runs::new(workloads.clone(), None).with_poll(Duration::from_millis(5));
    let clock = Arc::new(FakeClock(Mutex::new(first)));
    let reports = Arc::new(Collected::default());
    let scheduler = Scheduler::new(
        runs.clone(),
        workloads.clone(),
        clock.clone(),
        reports.clone(),
        cap,
    )
    .with_state_dir(dir);
    // The scheduler first sees the jobs at `first`: each fires from its next occurrence after
    // it, or catches up from what was kept.
    scheduler.tick().await;
    Node {
        engine,
        workloads,
        runs,
        clock,
        reports,
        scheduler,
    }
}

impl Node {
    /// Sets the clock to `at` and passes once.
    async fn at(&self, at: OffsetDateTime) {
        self.clock.set(at);
        self.scheduler.tick().await;
    }

    /// Passes until no run it started is going (the runs end on their own, in real time).
    async fn settle(&self) {
        for _ in 0..12_000 {
            self.scheduler.tick().await;
            if self.scheduler.active().await == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the runs never ended: {:?}", self.reports.all());
    }

    /// Passes at `at` until `done` holds for the reports (the runs end in real time).
    async fn until(&self, at: OffsetDateTime, done: impl Fn(&Collected) -> bool) {
        self.clock.set(at);
        for _ in 0..12_000 {
            self.scheduler.tick().await;
            if done(&self.reports) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("never: {:?}", self.reports.all());
    }

    /// Stops every run still going.
    async fn stop_all(&self) {
        for r in self.reports.all().iter().filter(|r| r.state == "running") {
            self.runs.cancel(&r.run_key).await;
        }
    }
}

fn minute(n: i64) -> OffsetDateTime {
    datetime!(2026-11-29 10:00:00 UTC) + time::Duration::minutes(n)
}

/// An empty directory of the test's own.
fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ever-one-jobs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A-H19-4: after the agent was down, each job runs its newest occurrence still within its
/// starting deadline, once; the others are `missed`; a run that was going is `unknown`.
#[tokio::test]
async fn after_the_agent_was_down_the_newest_occurrence_within_its_deadline_runs_once() {
    let dir = scratch("catch-up");
    let jobs = || {
        vec![
            job("echo", &["echo", "hi"], Concurrency::Forbid),
            job("long", &["sleep", "600"], Concurrency::Forbid),
        ]
    };
    let n = node_at(jobs(), 0, Some(&dir), T0).await;
    n.until(minute(1), |r| {
        r.count("succeeded") == 1 && r.count("running") == 2
    })
    .await;
    // The agent stops while `long` runs, and starts again at 10:04:10.
    drop(n);
    let m = node_at(
        jobs(),
        0,
        Some(&dir),
        minute(4) + time::Duration::seconds(10),
    )
    .await;
    let all = m.reports.all();
    let lost: Vec<&JobReport> = all.iter().filter(|r| r.state == "unknown").collect();
    assert_eq!(lost.len(), 1, "{all:?}");
    assert_eq!(lost[0].job, "env_1/res_1/long");
    assert_eq!(lost[0].occurrence_ms, ms(minute(1)));
    let missed: Vec<&JobReport> = all.iter().filter(|r| r.state == "missed").collect();
    assert_eq!(missed.len(), 4, "10:02 and 10:03 of each: {all:?}");
    assert!(
        missed
            .iter()
            .all(|r| r.error.as_deref() == Some("the agent was not running"))
    );
    assert_eq!(
        missed
            .iter()
            .map(|r| r.occurrence_ms)
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([ms(minute(2)), ms(minute(3))])
    );
    let running: Vec<&JobReport> = all.iter().filter(|r| r.state == "running").collect();
    assert_eq!(running.len(), 2, "{all:?}");
    assert!(running.iter().all(|r| r.occurrence_ms == ms(minute(4))));
    m.stop_all().await;
    m.settle().await;
    drop(m);
    // Started again at the same instant: 10:04 does not run twice.
    let again = node_at(
        jobs(),
        0,
        Some(&dir),
        minute(4) + time::Duration::seconds(10),
    )
    .await;
    assert!(again.reports.all().is_empty(), "{:?}", again.reports.all());
    drop(again);
    // Down again until 10:05:45: 10:05 is past its starting deadline.
    let k = node_at(
        jobs(),
        0,
        Some(&dir),
        minute(5) + time::Duration::seconds(45),
    )
    .await;
    let all = k.reports.all();
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(all.iter().all(|r| r.state == "missed"
        && r.occurrence_ms == ms(minute(5))
        && r.error.as_deref() == Some("it could not start within its starting deadline")));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A-H19-2: with the link cut for ten minutes the runs go on, and once it is back each report
/// arrives once.
#[tokio::test]
async fn with_the_link_cut_the_runs_go_on_and_each_report_arrives_once() {
    let engine = Arc::new(FakeEngine::new());
    let workloads = Arc::new(Workloads::new(engine, None));
    let echo = job("echo", &["echo", "hi"], Concurrency::Forbid);
    workloads.apply(&state(1, vec![echo])).await.unwrap();
    let runs = Runs::new(workloads.clone(), None).with_poll(Duration::from_millis(5));
    let clock = Arc::new(FakeClock(Mutex::new(T0)));
    let buffer = Arc::new(ReportBuffer::open(None, T0));
    let outbox = Outbox::with_capacity(8, 4);
    let told = buffer.clone();
    outbox.on_sent(move |e| told.sent(e));
    let reports = Arc::new(BufferedReports {
        buffer: buffer.clone(),
        clock: clock.clone(),
    });
    let scheduler = Scheduler::new(runs, workloads, clock.clone(), reports, 0);
    scheduler.tick().await;
    for n in 1..=10 {
        clock.set(minute(n));
        for _ in 0..12_000 {
            scheduler.tick().await;
            if scheduler.active().await == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Nothing takes the lane: what it does not hold waits in the buffer.
        buffer.deliver(clock.now(), outbox.is_idle(), |e| outbox.event(e));
    }
    assert_eq!(buffer.len(), 20, "ten started, ten ended");
    // The link is back: a writer sends what the lane holds, and the buffer hands the rest.
    let mut arrived = Vec::new();
    for _ in 0..100 {
        let frames: Vec<ever_one_node_proto::Frame> = {
            let mut rx = outbox.control_rx.lock().await;
            std::iter::from_fn(|| rx.try_recv().ok()).collect()
        };
        outbox.sent(&frames);
        arrived.extend(frames);
        if buffer.is_empty() {
            break;
        }
        buffer.deliver(clock.now(), outbox.is_idle(), |e| outbox.event(e));
    }
    assert!(buffer.is_empty());
    let keys: Vec<(String, String)> = arrived
        .iter()
        .filter_map(|f| match f {
            ever_one_node_proto::Frame::Event(e) => Some((
                e.data["run_key"].as_str().unwrap().to_owned(),
                e.data["state"].as_str().unwrap().to_owned(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(keys.len(), 20);
    assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 20, "each once");
    assert_eq!(keys.iter().filter(|(_, s)| s == "succeeded").count(), 10);
}

#[tokio::test]
async fn each_occurrence_runs_once_with_its_exit_code() {
    // A starting deadline of 0 still starts what the scheduler sees within one look.
    let mut echo = job("echo", &["echo", "hi"], Concurrency::Forbid);
    echo.starting_deadline_s = 0;
    let n = node(vec![echo], 0).await;
    let late = time::Duration::milliseconds(900);
    n.at(T0).await;
    assert!(n.reports.all().is_empty(), "nothing is due before 10:01");
    n.at(minute(1) + late).await;
    n.settle().await;
    // The same instant again fires nothing more.
    n.at(minute(1) + late).await;
    n.at(minute(2) + late).await;
    n.settle().await;
    let ended: Vec<JobReport> = n
        .reports
        .all()
        .into_iter()
        .filter(|r| r.state == "succeeded")
        .collect();
    assert_eq!(ended.len(), 2, "{:?}", n.reports.all());
    assert_eq!(n.reports.count("running"), 2);
    assert_eq!(ended[0].occurrence_ms, minute(1).unix_timestamp() * 1000);
    assert_eq!(ended[0].job, "env_1/res_1/echo");
    assert_eq!(
        (ended[0].exit_code, ended[0].reason.as_deref()),
        (Some(0), Some("completed"))
    );
    assert_eq!(ended[0].tail.as_deref(), Some("hi"));
    assert_eq!(ended[0].release, "rel_1");
    assert_ne!(ended[0].run_key, ended[1].run_key);
}

/// A-H19-6 (node): a new release changes a job's image from its next occurrence; a run still
/// going keeps the image it started with.
#[tokio::test]
async fn a_new_release_changes_the_image_from_the_next_occurrence_and_a_running_run_keeps_its_own()
{
    let n = node(
        vec![job("sleepy", &["sleep", "600"], Concurrency::Allow)],
        10,
    )
    .await;
    n.at(minute(1)).await;
    // The second release: a new digest for `web`, so for its job.
    let mut web = web();
    web.release = "rel_2".into();
    web.image = web.image.replace("0001", "0002");
    let mut sleepy = job("sleepy", &["sleep", "600"], Concurrency::Allow);
    sleepy.release = "rel_2".into();
    let mut next = state(2, vec![sleepy]);
    next.processes = vec![web.clone()];
    n.workloads.apply(&next).await.unwrap();
    n.at(minute(2)).await;
    let running: Vec<JobReport> = n
        .reports
        .all()
        .into_iter()
        .filter(|r| r.state == "running")
        .collect();
    assert_eq!(running.len(), 2, "{:?}", n.reports.all());
    let image_of = |r: &JobReport| {
        let container = n.runs.status(&r.run_key).container.unwrap();
        n.engine.spec(&container).unwrap().image
    };
    assert_eq!(
        (running[0].release.as_str(), image_of(&running[0])),
        ("rel_1", self::web().image)
    );
    assert_eq!(
        (running[1].release.as_str(), image_of(&running[1])),
        ("rel_2", web.image)
    );
    assert_eq!(n.scheduler.active().await, 2, "the first run still goes");
    n.stop_all().await;
}

#[tokio::test]
async fn forbid_skips_allow_overlaps_and_replace_replaces() {
    let n = node(
        vec![
            job("forbid", &["sleep", "600"], Concurrency::Forbid),
            job("allow", &["sleep", "600"], Concurrency::Allow),
            job("replace", &["sleep", "600"], Concurrency::Replace),
        ],
        10,
    )
    .await;
    n.at(minute(1)).await;
    n.at(minute(2)).await;
    // The replaced run ends on its own time.
    n.until(minute(2), |r| r.count("replaced") == 1).await;
    let all = n.reports.all();
    let of = |job: &str, state: &str| {
        all.iter()
            .filter(|r| r.job.ends_with(&format!("/{job}")) && r.state == state)
            .count()
    };
    assert_eq!(
        (of("forbid", "running"), of("forbid", "skipped")),
        (1, 1),
        "{all:?}"
    );
    assert_eq!(
        (of("allow", "running"), of("allow", "skipped")),
        (2, 0),
        "{all:?}"
    );
    assert_eq!(
        (of("replace", "running"), of("replace", "replaced")),
        (2, 1),
        "{all:?}"
    );
    let replaced = all.iter().find(|r| r.state == "replaced").unwrap();
    assert_eq!(replaced.reason.as_deref(), Some("replaced"));
    assert_eq!(n.scheduler.active().await, 4);
    n.stop_all().await;
}

#[tokio::test]
async fn the_cap_holds_and_the_rest_start_within_their_deadline_or_are_missed() {
    let jobs = (0..10)
        .map(|i| job(&format!("j{i}"), &["sleep", "600"], Concurrency::Forbid))
        .collect();
    let n = node(jobs, 4).await;
    n.at(minute(1)).await;
    assert_eq!(n.scheduler.active().await, 4);
    assert_eq!(n.reports.count("running"), 4);
    // Two end within the starting deadline: two more start.
    let first: Vec<String> = n
        .reports
        .all()
        .iter()
        .take(2)
        .map(|r| r.run_key.clone())
        .collect();
    for key in &first {
        n.runs.cancel(key).await;
    }
    n.until(minute(1) + time::Duration::seconds(10), |r| {
        r.count("running") == 6
    })
    .await;
    assert_eq!(n.scheduler.active().await, 4);
    // Past the deadline (and the one look more) the other four are missed.
    n.at(minute(1) + time::Duration::seconds(32)).await;
    assert_eq!(n.reports.count("missed"), 4, "{:?}", n.reports.all());
    assert_eq!(n.scheduler.active().await, 4);
    n.stop_all().await;
}

#[tokio::test]
async fn a_failed_run_is_tried_again_after_its_back_off() {
    let mut failing = job("flaky", &["sh", "-c", "exit 1"], Concurrency::Forbid);
    failing.cron = "0 * * * *".into();
    failing.retries = 2;
    let n = node(vec![failing], 0).await;
    let hour = datetime!(2026-11-29 11:00:00 UTC);
    n.at(hour).await;
    n.settle().await;
    // The second attempt waits 10 s, the third 20 s more.
    n.at(hour + time::Duration::seconds(5)).await;
    assert_eq!(n.reports.count("running"), 1);
    n.at(hour + time::Duration::seconds(10)).await;
    n.settle().await;
    n.at(hour + time::Duration::seconds(25)).await;
    assert_eq!(n.reports.count("running"), 2, "{:?}", n.reports.all());
    n.at(hour + time::Duration::seconds(30)).await;
    n.settle().await;
    n.at(hour + time::Duration::seconds(3000)).await;
    let failed: Vec<JobReport> = n
        .reports
        .all()
        .into_iter()
        .filter(|r| r.state == "failed")
        .collect();
    assert_eq!(
        failed.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(failed.iter().all(|r| r.exit_code == Some(1)));
    assert!(
        failed
            .iter()
            .all(|r| r.occurrence_ms == hour.unix_timestamp() * 1000)
    );
}

#[tokio::test]
async fn a_run_past_its_deadline_times_out_and_an_oom_kill_says_so() {
    let mut slow = job("slow", &["sleep", "600"], Concurrency::Forbid);
    slow.active_deadline_s = 1;
    let n = node(vec![slow, job("big", &["oom"], Concurrency::Forbid)], 0).await;
    n.at(minute(1)).await;
    n.settle().await;
    let all = n.reports.all();
    let ended = |job: &str| {
        all.iter()
            .find(|r| r.job.ends_with(job) && r.state != "running")
            .cloned()
            .unwrap()
    };
    let slow = ended("/slow");
    assert_eq!(
        (slow.state.as_str(), slow.reason.as_deref()),
        ("timed_out", Some("timeout"))
    );
    let big = ended("/big");
    assert_eq!(
        (big.state.as_str(), big.reason.as_deref()),
        ("failed", Some("oom"))
    );
}

/// A-H19-11 (node): a suspension sent between two applies stops the job from its next
/// occurrence; an apply compiled before it does not undo it; a resume fires the next occurrence
/// (none of those passed while suspended is missed); an apply newer than it carries the set.
#[tokio::test]
async fn a_suspension_between_applies_holds_until_a_newer_apply_and_a_resume_fires_again() {
    let echo = || job("echo", &["echo", "x"], Concurrency::Forbid);
    let n = node(vec![echo()], 0).await;
    let scope = echo().scope();
    let suspend = |as_of: u64, names: &[&str]| JobsSuspend {
        scope: scope.clone(),
        as_of,
        suspended: names.iter().map(|s| (*s).to_owned()).collect(),
    };
    assert!(n.workloads.suspend(&suspend(5, &["echo"])).await);
    assert!(n.workloads.jobs().await[0].suspended);
    n.at(minute(1)).await;
    n.settle().await;
    assert!(n.reports.all().is_empty(), "{:?}", n.reports.all());
    // An apply compiled before the suspension, the job not suspended in it.
    n.workloads.apply(&state(3, vec![echo()])).await.unwrap();
    n.at(minute(2)).await;
    n.settle().await;
    assert!(n.reports.all().is_empty(), "{:?}", n.reports.all());
    // A suspension older than the last apply changes nothing.
    assert!(!n.workloads.suspend(&suspend(2, &[])).await);
    assert!(n.workloads.jobs().await[0].suspended);
    // Resumed: the next occurrence fires.
    assert!(n.workloads.suspend(&suspend(6, &[])).await);
    n.at(minute(3)).await;
    n.settle().await;
    assert_eq!(n.reports.count("succeeded"), 1, "{:?}", n.reports.all());
    assert_eq!(n.reports.count("missed"), 0);
    // An apply newer than every suspension carries the set itself.
    let mut paused = echo();
    paused.suspended = true;
    n.workloads.apply(&state(7, vec![paused])).await.unwrap();
    n.at(minute(4)).await;
    n.settle().await;
    assert_eq!(n.reports.count("succeeded"), 1, "{:?}", n.reports.all());
    n.workloads.apply(&state(8, vec![echo()])).await.unwrap();
    assert!(
        !n.workloads.jobs().await[0].suspended,
        "no suspension holds"
    );
}

#[tokio::test]
async fn a_suspended_or_removed_job_fires_nothing_and_a_busy_agent_reports_what_it_missed() {
    let mut paused = job("paused", &["echo", "x"], Concurrency::Forbid);
    paused.suspended = true;
    let n = node(
        vec![paused, job("gone", &["echo", "x"], Concurrency::Forbid)],
        0,
    )
    .await;
    n.at(T0).await;
    // Three occurrences pass between two looks: two are missed, the newest runs.
    n.at(minute(3)).await;
    n.settle().await;
    assert_eq!(n.reports.count("missed"), 2, "{:?}", n.reports.all());
    assert_eq!(n.reports.count("succeeded"), 1);
    assert!(n.reports.all().iter().all(|r| !r.job.ends_with("/paused")));
    // The job leaves the state: it fires no more.
    n.workloads.apply(&state(2, Vec::new())).await.unwrap();
    n.at(minute(4)).await;
    n.settle().await;
    assert_eq!(n.reports.count("succeeded"), 1);
}

#[tokio::test]
async fn an_apply_refuses_a_job_it_cannot_fire_and_a_scoped_one_keeps_the_others() {
    let n = node(vec![job("keep", &["true"], Concurrency::Forbid)], 0).await;
    let mut ghost = job("ghost", &["true"], Concurrency::Forbid);
    ghost.process = "worker".into();
    let refused = n.workloads.apply(&state(2, vec![ghost])).await.unwrap_err();
    assert!(
        matches!(&refused, ApplyError::Job(why) if why.contains("no process `worker`")),
        "{refused:?}"
    );
    let mut bad = job("bad", &["true"], Concurrency::Forbid);
    bad.cron = "61 * * * *".into();
    assert!(matches!(
        n.workloads.apply(&state(3, vec![bad])).await,
        Err(ApplyError::Job(_))
    ));
    let mut zone = job("zone", &["true"], Concurrency::Forbid);
    zone.timezone = Some("Mars/Olympus".into());
    assert!(matches!(
        n.workloads.apply(&state(4, vec![zone])).await,
        Err(ApplyError::Job(_))
    ));
    assert_eq!(n.workloads.jobs().await.len(), 1, "nothing was applied");
    // A scoped apply of another workload leaves this one's jobs.
    let mut other = state(5, Vec::new());
    other.processes.clear();
    other.networks.clear();
    other.scope = Some(vec!["env_1/res_2".into()]);
    n.workloads.apply(&other).await.unwrap();
    let names: Vec<String> = n
        .workloads
        .jobs()
        .await
        .into_iter()
        .map(|j| j.name)
        .collect();
    assert_eq!(names, ["keep"]);
}

/// A run of `command` inside a ready replica of `web` (spec 040 decision 16), with `DAY` set.
fn exec_run(key: &str, command: &[&str], deadline_s: u32) -> ever_one_node_proto::run::RunStart {
    ever_one_node_proto::run::RunStart {
        key: key.into(),
        kind: "user".into(),
        workspace: "ws_1".into(),
        project: "prj_1".into(),
        environment: "env_1".into(),
        resource: "res_1".into(),
        template: ever_one_node_proto::run::RunTemplate::Process("web".into()),
        command: command.iter().map(|s| (*s).to_owned()).collect(),
        env: vec![ever_one_node_proto::run::RunEnv {
            name: "DAY".into(),
            value: Some("monday".into()),
            value_from: None,
        }],
        volumes: None,
        helper_bin: false,
        scratch_mib: None,
        no_network: false,
        cpu_millis: 0,
        memory_mib: 0,
        deadline_s,
        labels: BTreeMap::new(),
        stdin: None,
        exec: true,
    }
}

async fn run_ended(runs: &Runs, key: &str) -> ever_one_node_proto::run::RunReport {
    for _ in 0..12_000 {
        let r = runs.status(key);
        if !matches!(r.state.as_str(), "pending" | "running") {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the run never ended: {:?}", runs.status(key));
}

/// Spec 040 decision 16: a run inside a ready replica runs its command there, with its own
/// variables over the replica's, and ends with its exit code and output; a canceled one gets
/// `TERM`, and one past its deadline times out. With no replica ready (the replica crashed) it
/// fails to start, and with no such process on the node too.
#[tokio::test]
async fn a_run_inside_a_replica_runs_there_and_none_ready_refuses_it() {
    let engine = Arc::new(FakeEngine::new());
    let workloads = Arc::new(Workloads::new(engine.clone(), None));
    let runs = Runs::new(workloads.clone(), None).with_poll(Duration::from_millis(5));
    // Nothing applied yet: the process does not run here.
    runs.start(exec_run("early", &["echo", "x"], 60))
        .await
        .unwrap();
    let r = run_ended(&runs, "early").await;
    assert_eq!(
        (r.state.as_str(), r.reason.as_deref()),
        ("failed", Some("start_error"))
    );
    assert!(r.error.unwrap().contains("does not run on this node"));

    workloads.apply(&state(1, Vec::new())).await.unwrap();
    let replica = engine.running("res_1", "web").unwrap();
    runs.start(exec_run("hello", &["echo", "hello"], 60))
        .await
        .unwrap();
    let r = run_ended(&runs, "hello").await;
    assert_eq!((r.state.as_str(), r.exit_code), ("succeeded", Some(0)));
    assert_eq!(
        (r.tail.as_deref(), r.container.as_deref()),
        (Some("hello"), Some(replica.as_str()))
    );
    let (inside, argv, env) = engine.execs().pop().unwrap();
    assert_eq!(
        (inside, argv),
        (replica.clone(), vec!["echo".to_owned(), "hello".to_owned()])
    );
    assert_eq!(env.get("DAY").map(String::as_str), Some("monday"));
    let creates = engine
        .take_calls()
        .iter()
        .filter(|c| c.starts_with("create ever-run-"))
        .count();
    assert_eq!(creates, 0, "no container of its own");

    runs.start(exec_run("bad", &["sh", "-c", "exit 3"], 60))
        .await
        .unwrap();
    let r = run_ended(&runs, "bad").await;
    assert_eq!(
        (r.state.as_str(), r.exit_code, r.reason.as_deref()),
        ("failed", Some(3), Some("failed"))
    );

    runs.start(exec_run("long", &["sleep", "600"], 60))
        .await
        .unwrap();
    runs.cancel("long").await;
    let r = run_ended(&runs, "long").await;
    assert_eq!(
        (r.state.as_str(), r.reason.as_deref()),
        ("canceled", Some("killed"))
    );
    assert!(
        engine
            .take_calls()
            .iter()
            .any(|c| c.starts_with("exec-signal ") && c.ends_with(" TERM"))
    );

    runs.start(exec_run("slow", &["sleep", "600"], 1))
        .await
        .unwrap();
    let r = run_ended(&runs, "slow").await;
    assert_eq!(
        (r.state.as_str(), r.reason.as_deref()),
        ("timed_out", Some("timeout"))
    );

    // Its replica crashed: no replica is ready, and nothing is run inside one.
    engine.exit(&replica, 1);
    runs.start(exec_run("late", &["echo", "x"], 60))
        .await
        .unwrap();
    let r = run_ended(&runs, "late").await;
    assert_eq!(
        (r.state.as_str(), r.reason.as_deref()),
        ("failed", Some("start_error"))
    );
    assert!(r.error.unwrap().contains("no replica of `web` is ready"));
    assert_eq!(engine.execs().len(), 4, "the refused runs ran nothing");
}

/// Spec 040 decision 16: a scheduled job with `exec` fires inside the ready replica of its process,
/// with its variables, and no container of its own; its run reports as any other.
#[tokio::test]
async fn an_exec_job_fires_inside_the_replica() {
    let mut flush = job("flush", &["echo", "flushed"], Concurrency::Forbid);
    flush.exec = true;
    flush.cpu_millis = 250;
    flush.env.insert("LEVEL".into(), "2".into());
    let n = node(vec![flush], 4).await;
    let _ = n.engine.take_calls();
    n.until(minute(1), |r| r.count("succeeded") == 1).await;
    let replica = n.engine.running("res_1", "web").unwrap();
    let (inside, argv, env) = n.engine.execs().pop().unwrap();
    assert_eq!(
        (inside, argv),
        (replica, vec!["echo".to_owned(), "flushed".to_owned()])
    );
    assert_eq!(env.get("LEVEL").map(String::as_str), Some("2"));
    assert!(
        !n.engine
            .take_calls()
            .iter()
            .any(|c| c.starts_with("create ever-run-")),
        "no container of its own"
    );
    let ended = n
        .reports
        .all()
        .into_iter()
        .find(|r| r.state == "succeeded")
        .unwrap();
    assert_eq!(ended.exit_code, Some(0));
}
