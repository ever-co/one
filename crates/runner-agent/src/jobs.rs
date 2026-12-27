//! Scheduled jobs on the node (spec 040 / H19 decisions 8 and 11–15).
//!
//! The applied states carry the node's jobs ([`JobSpec`], kept by [`Workloads`]). Every
//! [`TICK`] the [`Scheduler`]:
//!
//! 1. takes the jobs as applied: a new job fires from its next occurrence after now; a job whose
//!    schedule or zone changed starts over from now; a removed job fires no more (a run of it
//!    still going ends as it would, on the image it started with);
//! 2. looks at the runs it started (through [`Runs`], the same containers as `run.start`'s): an
//!    ended one is reported, and a failed or timed-out one is tried again while the job has
//!    retries left, after its back-off ([`JobSpec::backoff_s`]);
//! 3. fires each occurrence due, newest first: older ones passed over while the agent was busy are
//!    reported `missed`. While a run (or a retry waiting) of the job goes, `forbid` reports the
//!    occurrence `skipped`, `replace` stops the run (reported `replaced`) and `allow` runs both;
//! 4. starts what waits, oldest first, while fewer than the node's cap
//!    ([`MAX_CONCURRENT_DEFAULT`]) run; one that could not start within its starting deadline is
//!    reported `missed`.
//!
//! Deadlines are the runs': at `active_deadline_s` the run is stopped (its grace, then killed) and
//! ends `timed_out`; a 137 exit the engine calls an out-of-memory kill ends `failed` with reason
//! `oom`. Every report ([`JobReport`]) goes to [`Reports`]: on a linked agent, the buffer on disk
//! ([`ReportBuffer`]), from which the link sends each as an event ([`deliver_loop`]).
//!
//! The scheduler keeps its state in the agent's state directory ([`saved`]): after the agent or
//! its host was down, each job runs at most its newest occurrence still within its starting
//! deadline and the others are reported `missed`; a run that was going is reported `unknown`.
//! Neither a report nor the scheduler's state holds a variable's value.
//!
//! Not the agent's: the history and missed-run detection in One.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ever_one_node_proto::frame::Event;
use ever_one_node_proto::job::{
    Concurrency, JobReport, JobSpec, LABEL_JOB, LABEL_OCCURRENCE, MAX_CONCURRENT_DEFAULT,
};
use ever_one_node_proto::run::{RunEnv, RunReport, RunStart, RunTemplate};
use ever_one_schedule_api::{Cron, Zone};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::runs::Runs;
use crate::workloads::Workloads;

mod buffer;
pub mod saved;

pub use buffer::ReportBuffer;

/// How often the scheduler looks.
pub const TICK: Duration = Duration::from_secs(1);
/// The most occurrences one pass reports `missed` for one job; older ones are passed over.
pub const MAX_MISSED_PER_PASS: usize = 100;

/// The scheduler's clock (a fake one in tests).
pub trait Clock: Send + Sync {
    /// Now.
    fn now(&self) -> OffsetDateTime;
}

/// The system's clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// Where the scheduler's reports go.
pub trait Reports: Send + Sync {
    /// One report.
    fn report(&self, report: &JobReport);
}

/// Reports into the buffer on disk, from which [`deliver_loop`] hands them to the link.
pub struct BufferedReports {
    /// The buffer.
    pub buffer: Arc<ReportBuffer>,
    /// The time a report is made at.
    pub clock: Arc<dyn Clock>,
}

impl Reports for BufferedReports {
    fn report(&self, report: &JobReport) {
        self.buffer.push(report.clone(), self.clock.now());
    }
}

/// Hands the buffer's reports to the link's control lane, when one comes and every [`TICK`],
/// until `cancel`. A report leaves the buffer once the link has sent it.
pub async fn deliver_loop(
    buffer: Arc<ReportBuffer>,
    outbox: Arc<crate::link::Outbox>,
    clock: Arc<dyn Clock>,
    cancel: CancellationToken,
) {
    let told = buffer.clone();
    outbox.on_sent(move |event: &Event| told.sent(event));
    loop {
        buffer.deliver(clock.now(), outbox.is_idle(), |event| outbox.event(event));
        tokio::select! {
            () = cancel.cancelled() => return,
            () = buffer.wake.notified() => {}
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

fn ms(t: OffsetDateTime) -> i64 {
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

/// One attempt of one occurrence, waiting to start.
#[derive(Debug, Clone)]
struct Attempt {
    job: String,
    occurrence: OffsetDateTime,
    /// 1 for the first.
    number: u32,
    /// When it may start: its occurrence, or the end of its back-off.
    due: OffsetDateTime,
}

/// A run the scheduler started.
#[derive(Debug, Clone)]
struct Active {
    attempt: Attempt,
    run_key: String,
    release: String,
    workspace: String,
    resource: String,
    replaced: bool,
}

/// A job as the scheduler holds it.
struct Held {
    spec: JobSpec,
    cron: Cron,
    zone: Zone,
    /// The last instant it accounted for: its newest occurrence due, or when it was first seen.
    last: OffsetDateTime,
    /// Its next occurrence.
    next: Option<OffsetDateTime>,
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<String, Held>,
    waiting: Vec<Attempt>,
    active: Vec<Active>,
    /// The first pass since the agent started: an occurrence before it passed while the agent
    /// was not running.
    since: Option<OffsetDateTime>,
    /// Kept jobs not seen again yet: each catches up from its last instant when it is.
    restored: BTreeMap<String, saved::Job>,
    /// What was last kept.
    stored: Option<saved::Saved>,
}

/// The node's scheduled jobs.
pub struct Scheduler {
    runs: Arc<Runs>,
    workloads: Arc<Workloads>,
    clock: Arc<dyn Clock>,
    reports: Arc<dyn Reports>,
    cap: usize,
    /// Where its state is kept (none: in memory only).
    saved: Option<PathBuf>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Scheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scheduler")
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

/// A run's key for an attempt: the same for every report of it, distinct per occurrence and
/// attempt.
fn run_key(job: &str, occurrence: OffsetDateTime, attempt: u32) -> String {
    format!("job:{job}:{}:{attempt}", ms(occurrence))
}

/// Why a run that was going when the agent stopped is `unknown`.
const LOST: &str =
    "the agent stopped while it ran; its container was removed when the agent started again";

/// Whether a run's state is an end.
fn ended(state: &str) -> bool {
    !matches!(state, "pending" | "running")
}

impl Scheduler {
    /// A scheduler over `workloads`' jobs, starting them through `runs`, with at most `cap` runs
    /// at once ([`MAX_CONCURRENT_DEFAULT`] when 0).
    #[must_use]
    pub fn new(
        runs: Arc<Runs>,
        workloads: Arc<Workloads>,
        clock: Arc<dyn Clock>,
        reports: Arc<dyn Reports>,
        cap: usize,
    ) -> Self {
        Self {
            runs,
            workloads,
            clock,
            reports,
            cap: if cap == 0 {
                MAX_CONCURRENT_DEFAULT
            } else {
                cap
            },
            saved: None,
            state: Mutex::new(State::default()),
        }
    }

    /// Keeps its state in `dir` ([`saved::FILE`]) and, on its first pass, takes up what was kept
    /// there when the agent stopped.
    #[must_use]
    pub fn with_state_dir(mut self, dir: Option<&Path>) -> Self {
        self.saved = dir.map(saved::path);
        self
    }

    /// One pass: the jobs as applied, the runs that ended, the occurrences due, what may start.
    pub async fn tick(&self) {
        let now = self.clock.now();
        let specs = self.workloads.jobs().await;
        let mut state = self.state.lock().await;
        if state.since.is_none() {
            state.since = Some(now);
            self.restore(&mut state, now);
        }
        Self::take_jobs(&mut state, specs, now);
        self.collect(&mut state, now);
        self.fire(&mut state, now);
        self.start_waiting(&mut state, now).await;
        self.keep(&mut state);
    }

    /// What was kept when the agent stopped: the jobs' last instants, the retries waiting, and
    /// the runs that were going, reported `unknown` (their containers went with the sweep).
    fn restore(&self, state: &mut State, now: OffsetDateTime) {
        let Some(path) = &self.saved else { return };
        let kept = saved::load(path);
        let oldest = now - saved::MAX_CATCH_UP;
        state.restored = kept
            .jobs
            .into_iter()
            .filter(|(_, j)| saved::at(j.last_ms).is_some_and(|t| t >= oldest))
            .collect();
        for run in kept.active.iter().filter_map(saved::Run::active) {
            let mut lost = report(&run, "unknown", None, &RunReport::default());
            lost.error = Some(LOST.into());
            self.reports.report(&lost);
        }
        state
            .waiting
            .extend(kept.waiting.iter().filter_map(saved::SavedAttempt::attempt));
    }

    /// Keeps the state in its file when it changed.
    fn keep(&self, state: &mut State) {
        let Some(path) = &self.saved else { return };
        let mut jobs = state.restored.clone();
        for (key, held) in &state.jobs {
            jobs.insert(
                key.clone(),
                saved::Job {
                    cron: held.spec.cron.clone(),
                    timezone: held.spec.timezone.clone(),
                    last_ms: ms(held.last),
                },
            );
        }
        let now = saved::Saved {
            jobs,
            active: state.active.iter().map(saved::Run::of).collect(),
            waiting: state.waiting.iter().map(saved::SavedAttempt::of).collect(),
        };
        if state.stored.as_ref() != Some(&now) {
            saved::store(path, &now);
            state.stored = Some(now);
        }
    }

    /// How many runs the scheduler holds as going (tests).
    pub async fn active(&self) -> usize {
        self.state.lock().await.active.len()
    }

    fn take_jobs(state: &mut State, specs: Vec<JobSpec>, now: OffsetDateTime) {
        let mut jobs = BTreeMap::new();
        for spec in specs {
            let key = spec.key();
            let held = state.jobs.remove(&key);
            let same_schedule = held
                .as_ref()
                .is_some_and(|h| h.spec.cron == spec.cron && h.spec.timezone == spec.timezone);
            if let Some(mut h) = held.filter(|_| same_schedule) {
                h.spec = spec;
                jobs.insert(key, h);
                continue;
            }
            // The apply checked both; a job that still does not parse fires nothing.
            let Ok(cron) = Cron::parse(&spec.cron) else {
                tracing::warn!(job = %key, "jobs: a schedule the contract refuses");
                continue;
            };
            let zone = match spec.timezone.as_deref().map(Zone::parse) {
                None => Zone::UTC,
                Some(Ok(zone)) => zone,
                Some(Err(_)) => {
                    tracing::warn!(job = %key, "jobs: a zone the contract refuses");
                    continue;
                }
            };
            // Kept from before the agent stopped, on the same schedule: it catches up from there.
            let last = state
                .restored
                .remove(&key)
                .filter(|k| k.cron == spec.cron && k.timezone == spec.timezone)
                .and_then(|k| saved::at(k.last_ms))
                .filter(|t| *t <= now)
                .unwrap_or(now);
            let next = cron.next_after(last, zone);
            jobs.insert(
                key,
                Held {
                    spec,
                    cron,
                    zone,
                    last,
                    next,
                },
            );
        }
        state.jobs = jobs;
        // What waits for a job that is gone does not start.
        let kept = &state.jobs;
        state.waiting.retain(|a| kept.contains_key(&a.job));
    }

    /// The runs that ended: reported, and tried again while their job has retries left.
    fn collect(&self, state: &mut State, now: OffsetDateTime) {
        let mut going = Vec::new();
        for active in std::mem::take(&mut state.active) {
            let status = self.runs.status(&active.run_key);
            if !ended(&status.state) {
                going.push(active);
                continue;
            }
            let (name, reason) = if active.replaced {
                ("replaced", Some("replaced".to_owned()))
            } else {
                (status.state.as_str(), status.reason.clone())
            };
            self.reports.report(&report(&active, name, reason, &status));
            let failed = matches!(name, "failed" | "timed_out");
            if let Some(held) = state.jobs.get(&active.attempt.job)
                && failed
                && active.attempt.number <= held.spec.retries
            {
                let number = active.attempt.number + 1;
                let wait = Duration::from_secs(u64::from(held.spec.backoff_s(number)));
                state.waiting.push(Attempt {
                    job: active.attempt.job.clone(),
                    occurrence: active.attempt.occurrence,
                    number,
                    due: now + wait,
                });
            }
        }
        state.active = going;
    }

    /// The occurrences due: the newest of each job fires (by its concurrency), older ones are
    /// `missed`.
    fn fire(&self, state: &mut State, now: OffsetDateTime) {
        let since = state.since.unwrap_or(now);
        let mut due = Vec::new();
        for (key, held) in &mut state.jobs {
            let Some(mut occurrence) = held.next.filter(|n| *n <= now) else {
                continue;
            };
            let mut missed = Vec::new();
            while let Some(later) = held
                .cron
                .next_after(occurrence, held.zone)
                .filter(|n| *n <= now)
            {
                if missed.len() < MAX_MISSED_PER_PASS {
                    missed.push(occurrence);
                }
                occurrence = later;
            }
            held.next = held.cron.next_after(occurrence, held.zone);
            held.last = occurrence;
            if held.spec.suspended {
                continue;
            }
            for at in missed {
                let why = if at < since {
                    "the agent was not running"
                } else {
                    "the agent was busy"
                };
                self.reports.report(&untried(&held.spec, at, "missed", why));
            }
            due.push((key.clone(), occurrence));
        }
        for (key, occurrence) in due {
            let Some(held) = state.jobs.get(&key) else {
                continue;
            };
            let busy = state.active.iter().any(|a| a.attempt.job == key)
                || state.waiting.iter().any(|a| a.job == key);
            match held.spec.concurrency {
                Concurrency::Forbid if busy => {
                    self.reports.report(&untried(
                        &held.spec,
                        occurrence,
                        "skipped",
                        "the previous run is still going",
                    ));
                    continue;
                }
                Concurrency::Replace if busy => {
                    for a in state.waiting.iter().filter(|a| a.job == key) {
                        self.reports.report(&untried_attempt(
                            &held.spec,
                            a,
                            "replaced",
                            "a newer occurrence replaced it before it started",
                        ));
                    }
                    state.waiting.retain(|a| a.job != key);
                    // The stop takes up to the run's grace: it goes on its own, so the other
                    // jobs do not wait for it. The newer run starts beside it.
                    for a in state.active.iter_mut().filter(|a| a.attempt.job == key) {
                        a.replaced = true;
                        let (runs, run) = (self.runs.clone(), a.run_key.clone());
                        tokio::spawn(async move { runs.cancel(&run).await });
                    }
                }
                _ => {}
            }
            state.waiting.push(Attempt {
                job: key,
                occurrence,
                number: 1,
                due: occurrence,
            });
        }
    }

    /// Starts what waits, oldest first, within the cap; what is past its starting deadline is
    /// `missed`.
    async fn start_waiting(&self, state: &mut State, now: OffsetDateTime) {
        state.waiting.sort_by_key(|a| a.due);
        let mut still = Vec::new();
        for attempt in std::mem::take(&mut state.waiting) {
            let Some(held) = state.jobs.get(&attempt.job) else {
                continue;
            };
            if attempt.due > now {
                still.push(attempt);
                continue;
            }
            // The scheduler looks once a [`TICK`], so an attempt gets one look more: a starting
            // deadline of 0 still starts what fires on time.
            let deadline =
                attempt.due + Duration::from_secs(u64::from(held.spec.starting_deadline_s)) + TICK;
            if now > deadline {
                self.reports.report(&untried_attempt(
                    &held.spec,
                    &attempt,
                    "missed",
                    "it could not start within its starting deadline",
                ));
                continue;
            }
            if state.active.len() >= self.cap {
                still.push(attempt);
                continue;
            }
            let spec = held.spec.clone();
            if let Some(active) = self.start(&spec, attempt).await {
                state.active.push(active);
            }
        }
        state.waiting = still;
    }

    /// Starts one attempt; `None` when the node refused it outright (reported `failed`).
    async fn start(&self, spec: &JobSpec, attempt: Attempt) -> Option<Active> {
        let key = run_key(&attempt.job, attempt.occurrence, attempt.number);
        let mut labels = BTreeMap::new();
        labels.insert(LABEL_JOB.to_owned(), spec.name.clone());
        labels.insert(LABEL_OCCURRENCE.to_owned(), rfc3339(attempt.occurrence));
        let start = RunStart {
            key: key.clone(),
            kind: "user".into(),
            workspace: spec.workspace.clone(),
            project: spec.project.clone(),
            environment: spec.environment.clone(),
            resource: spec.resource.clone(),
            template: RunTemplate::Process(spec.process.clone()),
            command: spec.command.clone(),
            env: spec
                .env
                .iter()
                .map(|(name, value)| RunEnv {
                    name: name.clone(),
                    value: Some(value.clone()),
                    value_from: None,
                })
                .collect(),
            // Inside a replica (spec 040 decision 16) a run has the replica's mounts and limits.
            volumes: (!spec.exec && !spec.volumes).then(Vec::new),
            helper_bin: false,
            scratch_mib: None,
            no_network: false,
            cpu_millis: if spec.exec { 0 } else { spec.cpu_millis },
            memory_mib: if spec.exec { 0 } else { spec.memory_mib },
            deadline_s: spec.active_deadline_s,
            labels,
            stdin: None,
            exec: spec.exec,
        };
        let active = Active {
            attempt,
            run_key: key,
            release: spec.release.clone(),
            workspace: spec.workspace.clone(),
            resource: spec.resource.clone(),
            replaced: false,
        };
        match self.runs.start(start).await {
            Ok(status) => {
                if !ended(&status.state) {
                    self.reports
                        .report(&report(&active, "running", None, &status));
                }
                // An attempt that could not start is collected (and maybe tried again) next pass.
                Some(active)
            }
            Err(why) => {
                let mut r = untried_attempt(spec, &active.attempt, "failed", &why);
                r.reason = Some("start_error".into());
                self.reports.report(&r);
                None
            }
        }
    }
}

/// The report of a run the scheduler started.
fn report(active: &Active, state: &str, reason: Option<String>, status: &RunReport) -> JobReport {
    JobReport {
        job: active.attempt.job.clone(),
        workspace: active.workspace.clone(),
        resource: active.resource.clone(),
        run_key: active.run_key.clone(),
        occurrence_ms: ms(active.attempt.occurrence),
        attempt: active.attempt.number,
        release: active.release.clone(),
        state: state.to_owned(),
        exit_code: status.exit_code,
        reason,
        started_at_ms: status.started_at_ms,
        ended_at_ms: status.ended_at_ms,
        tail: status.tail.clone(),
        error: status.error.clone(),
    }
}

/// The report of an occurrence's first attempt that did not run.
fn untried(spec: &JobSpec, occurrence: OffsetDateTime, state: &str, why: &str) -> JobReport {
    let first = Attempt {
        job: spec.key(),
        occurrence,
        number: 1,
        due: occurrence,
    };
    untried_attempt(spec, &first, state, why)
}

/// The report of an attempt that did not run.
fn untried_attempt(spec: &JobSpec, attempt: &Attempt, state: &str, why: &str) -> JobReport {
    JobReport {
        run_key: run_key(&attempt.job, attempt.occurrence, attempt.number),
        job: attempt.job.clone(),
        workspace: spec.workspace.clone(),
        resource: spec.resource.clone(),
        occurrence_ms: ms(attempt.occurrence),
        attempt: attempt.number,
        release: spec.release.clone(),
        state: state.to_owned(),
        exit_code: None,
        reason: None,
        started_at_ms: None,
        ended_at_ms: None,
        tail: None,
        error: Some(why.to_owned()),
    }
}

/// Runs the scheduler every [`TICK`] until `cancel`.
pub async fn schedule_loop(scheduler: Arc<Scheduler>, cancel: CancellationToken) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = tick.tick() => scheduler.tick().await,
        }
    }
}

#[cfg(test)]
#[path = "jobs_tests.rs"]
mod tests;
