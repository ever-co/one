//! `ever-one-compute-conformance` — **one** set of scenarios every workload target adapter passes
//! (spec 024 / H03 decisions 14 and 15): the in-memory fake in unit CI, the node adapter against
//! a node sandbox (spec H04), the Kubernetes adapter against a cluster sandbox (spec H07).
//!
//! An adapter joins by implementing [`Harness`] and writing, in a test file of this crate,
//!
//! ```ignore
//! ever_one_compute_conformance::compute_conformance!(MyHarness::new());
//! ```
//!
//! which generates one `#[tokio::test]` per scenario plus the check of the named skips.
//!
//! **What the scenarios assume of a process.** They deploy the conformance image
//! ([`Harness::images`] gives two builds of it) and steer it with the environment variable of
//! [`ever_one_deploy_api::workload_target::conformance`]: healthy, failing its readiness probe, or
//! crashing in a loop. The image answers `GET /ready` on port 8080, writes at least two lines when
//! it starts, and has `echo`, `cat` and `printenv` on its path. The fake follows the same contract
//! in memory.
//!
//! **Skips are named and checked** (decision 15). Three scenarios need a capability (`logs`,
//! `exec`, `metrics`); an adapter whose [`Capabilities`] do not claim one lists that scenario in
//! [`Harness::skips`]. A listed skip the capabilities do claim, or an unclaimed capability that is
//! not listed, fails the build. A skipped scenario is not idle: it checks that the verb answers
//! `Unsupported`, so capabilities and verbs cannot disagree. Every other scenario runs on every
//! adapter.
//!
//! **The driver behaves like the rollout program**: it retries a transient failure with the same
//! key, waits for an unreachable target, and polls [`WorkloadTarget::observe`] until the workload
//! converged. So the suite passes under injected faults exactly when a correct caller would end in
//! the right state.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod run;
mod scenarios;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_deploy_api::volume_target::VolumeTarget;
use ever_one_deploy_api::workload::ImageRef;
use ever_one_deploy_api::workload_target::{Capabilities, Subject, TargetRow, WorkloadTarget};

pub use run::Run;

/// Two builds of the conformance image: an update goes from `v1` to `v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Images {
    /// The first build.
    pub v1: ImageRef,
    /// The second build.
    pub v2: ImageRef,
}

impl Images {
    /// Two digests that exist nowhere: for adapters that never pull (the fake).
    #[must_use]
    pub fn placeholders() -> Self {
        let image = |digit: char| ImageRef {
            registry: "registry.ever.test".to_owned(),
            repository: "conformance".to_owned(),
            digest: format!("sha256:{}", digit.to_string().repeat(64)),
        };
        Self {
            v1: image('1'),
            v2: image('2'),
        }
    }
}

/// How long the suite waits for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patience {
    /// How many times a call is retried, and a state is observed, before the scenario fails.
    pub attempts: u32,
    /// The pause between two attempts.
    pub pause: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            attempts: 400,
            pause: Duration::from_millis(5),
        }
    }
}

/// What an adapter gives the suite.
#[async_trait]
pub trait Harness: Send + Sync {
    /// The adapter under test.
    fn adapter(&self) -> Arc<dyn WorkloadTarget>;

    /// A target for one scenario. Scenarios run side by side, so each gets its own target (or a
    /// target whose state is kept apart per subject).
    ///
    /// # Errors
    /// Why the target could not be prepared.
    async fn target(&self, scenario: &str) -> Result<TargetRow, String>;

    /// The two builds of the conformance image this adapter can pull.
    fn images(&self) -> Images;

    /// Cuts the target off from the platform (stop its agent, drop its network), or connects it
    /// again. What the target runs must keep running.
    ///
    /// # Errors
    /// Why the harness could not do it.
    async fn set_reachable(&self, target: &TargetRow, reachable: bool) -> Result<(), String>;

    /// How long the suite waits.
    fn patience(&self) -> Patience {
        Patience::default()
    }

    /// The scenarios this adapter does not run, by name: exactly those whose capability its
    /// targets do not claim.
    fn skips(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// How many changes the target has made so far, when the adapter can count them: the suite
    /// then also checks that a plan, an observation and a replayed apply change nothing.
    async fn writes(&self, target: &TargetRow) -> Option<u64> {
        let _ = target;
        None
    }

    /// The adapter's volume verbs (spec 034 / H13), when its targets hold volumes.
    fn volumes(&self) -> Option<Arc<dyn VolumeTarget>> {
        None
    }

    /// Writes `content` at `path` inside a running replica of `process` (through `exec` on a
    /// real target): how the volume scenarios put data where a process keeps it.
    ///
    /// # Errors
    /// When it could not; by default this harness writes no files.
    async fn write_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        let _ = (target, subject, process, path, content);
        Err("this harness writes no files (Harness::write_file)".to_owned())
    }

    /// The file at `path` inside a running replica of `process`; `None` when there is none.
    ///
    /// # Errors
    /// When it could not look; by default this harness reads no files.
    async fn read_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let _ = (target, subject, process, path);
        Err("this harness reads no files (Harness::read_file)".to_owned())
    }
}

/// The capability a scenario needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// The `logs` verb.
    Logs,
    /// The `exec` verb.
    Exec,
    /// The `metrics` verb.
    Metrics,
    /// Volumes that outlive their consumers (spec 034 / H13).
    Volumes,
    /// One-off runs (spec 040 / H19: `jobs_one_off`).
    OneOffRuns,
    /// Runs inside a ready replica (spec 040 / H19 decision 16: `jobs_exec_mode`).
    ExecMode,
    /// Host tasks, on the server itself (spec 040 / H19 decision 27: `jobs_host_tasks`).
    HostTasks,
}

impl Need {
    /// Whether `capabilities` claim it.
    #[must_use]
    pub const fn claimed(self, capabilities: &Capabilities) -> bool {
        match self {
            Self::Logs => capabilities.logs,
            Self::Exec => capabilities.exec,
            Self::Metrics => capabilities.metrics,
            Self::Volumes => capabilities.volumes.any(),
            Self::OneOffRuns => capabilities.jobs_one_off,
            Self::ExecMode => capabilities.jobs_one_off && capabilities.jobs_exec_mode,
            Self::HostTasks => capabilities.jobs_one_off && capabilities.jobs_host_tasks,
        }
    }

    /// The capability key.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Exec => "exec",
            Self::Metrics => "metrics",
            Self::Volumes => "volumes",
            Self::OneOffRuns => "jobs_one_off",
            Self::ExecMode => "jobs_exec_mode",
            Self::HostTasks => "jobs_host_tasks",
        }
    }
}

/// One scenario of the suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scenario {
    /// Its name: the generated test's name, and what [`Harness::skips`] lists.
    pub name: &'static str,
    /// The capability it needs; `None` for a scenario no adapter may skip.
    pub needs: Option<Need>,
}

/// The single list of scenarios: [`SCENARIOS`], the dispatch and the generated tests all come
/// from it, so they cannot drift apart.
#[doc(hidden)]
#[macro_export]
macro_rules! __scenarios {
    ($mode:ident $($args:tt)*) => {
        $crate::__scenarios_expand! { $mode ($($args)*)
            deploy_one_process => None,
            deploy_a_whole_workload => None,
            update_the_image => None,
            update_configuration_only => None,
            scale_up_and_down => None,
            failing_health_check_is_not_ready => None,
            crash_loop_is_degraded => None,
            rollback_to_the_previous_release => None,
            logs_stream_is_bounded_and_resumes => Some(Need::Logs),
            exec_round_trip => Some(Need::Exec),
            metrics_are_present => Some(Need::Metrics),
            destroy_leaves_nothing => None,
            export_reimports => None,
            apply_is_idempotent_by_key => None,
            unreachable_is_paused_not_failed => None,
            runs_need_the_jobs_capability => None,
            one_off_runs_end_with_their_exit_code => Some(Need::OneOffRuns),
            runs_inside_a_ready_replica => Some(Need::ExecMode),
            host_tasks_run_on_the_server => Some(Need::HostTasks),
            named_volumes_outlive_their_consumers => Some(Need::Volumes),
        }
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __scenarios_expand {
    (list () $($name:ident => $need:expr,)*) => {
        /// Every scenario, in the order of spec 024 decision 14.
        pub const SCENARIOS: &[Scenario] = &[
            $(Scenario { name: stringify!($name), needs: $need },)*
        ];

        async fn dispatch(run: &Run<'_>, name: &str) -> Option<Result<(), String>> {
            match name {
                $(stringify!($name) => Some(scenarios::$name(run).await),)*
                _ => None,
            }
        }
    };
    (tests ($harness:expr) $($name:ident => $need:expr,)*) => {
        $(
            #[tokio::test]
            async fn $name() {
                $crate::assert_scenario(&$harness, stringify!($name)).await;
            }
        )*

        #[tokio::test]
        async fn named_skips_match_the_capabilities() {
            $crate::assert_skips(&$harness).await;
        }
    };
}

__scenarios!(list);

/// Generates one test per scenario for the adapter behind `$harness` (an expression evaluated in
/// every test, so each test gets its own harness), plus the check of its named skips.
#[macro_export]
macro_rules! compute_conformance {
    ($harness:expr) => {
        $crate::__scenarios!(tests $harness);
    };
}

/// How a scenario ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every assertion held.
    Passed,
    /// The target does not claim the capability, and the verb answered `Unsupported`.
    Skipped(String),
    /// An assertion failed.
    Failed(String),
}

/// One scenario's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseReport {
    /// The scenario.
    pub name: &'static str,
    /// How it ended.
    pub outcome: Outcome,
}

/// The suite's result.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Every scenario, in run order.
    pub cases: Vec<CaseReport>,
}

impl Report {
    /// The failed scenarios.
    #[must_use]
    pub fn failures(&self) -> Vec<&CaseReport> {
        self.cases
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Failed(_)))
            .collect()
    }

    /// The names of the skipped scenarios.
    #[must_use]
    pub fn skipped(&self) -> Vec<&'static str> {
        self.cases
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Skipped(_)))
            .map(|c| c.name)
            .collect()
    }

    /// A multi-line summary for test output.
    #[must_use]
    pub fn summary(&self) -> String {
        self.cases
            .iter()
            .map(|c| match &c.outcome {
                Outcome::Passed => format!("pass {}", c.name),
                Outcome::Skipped(why) => format!("skip {} — {why}", c.name),
                Outcome::Failed(why) => format!("FAIL {} — {why}", c.name),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Checks an adapter's named skips against its capabilities (decision 15).
///
/// # Errors
/// A skip that names no scenario, a skip the capabilities claim, a skip of a scenario that needs
/// no capability, or an unclaimed capability whose scenario is not listed.
pub fn check_skips(capabilities: &Capabilities, skips: &[&str]) -> Result<(), String> {
    for skip in skips {
        let Some(scenario) = SCENARIOS.iter().find(|s| s.name == *skip) else {
            return Err(format!(
                "`{skip}` is listed as a skip but names no scenario"
            ));
        };
        match scenario.needs {
            None => {
                return Err(format!(
                    "`{skip}` is listed as a skip, but every adapter runs it"
                ));
            }
            Some(need) if need.claimed(capabilities) => {
                return Err(format!(
                    "`{skip}` is listed as a skip, but the capabilities claim `{}`",
                    need.key()
                ));
            }
            Some(_) => {}
        }
    }
    for scenario in SCENARIOS {
        if let Some(need) = scenario.needs
            && !need.claimed(capabilities)
            && !skips.contains(&scenario.name)
        {
            return Err(format!(
                "the capabilities do not claim `{}`, so `{}` must be listed as a skip",
                need.key(),
                scenario.name
            ));
        }
    }
    Ok(())
}

/// Runs one scenario against a fresh target of the harness.
pub async fn run_scenario(harness: &dyn Harness, name: &str) -> Outcome {
    let Some(scenario) = SCENARIOS.iter().find(|s| s.name == name) else {
        return Outcome::Failed(format!("no scenario is named `{name}`"));
    };
    let target = match harness.target(name).await {
        Ok(t) => t,
        Err(e) => return Outcome::Failed(format!("the harness gave no target: {e}")),
    };
    let run = Run::new(harness, target);
    if let Some(need) = scenario.needs
        && !need.claimed(run.capabilities())
    {
        return match scenarios::unsupported(&run, need).await {
            Ok(()) => Outcome::Skipped(format!("the target does not claim `{}`", need.key())),
            Err(e) => Outcome::Failed(e),
        };
    }
    match dispatch(&run, name).await {
        Some(Ok(())) => Outcome::Passed,
        Some(Err(e)) => Outcome::Failed(e),
        None => Outcome::Failed(format!("`{name}` has no implementation")),
    }
}

/// Runs every scenario, one after the other.
pub async fn run_suite(harness: &dyn Harness) -> Report {
    let mut report = Report::default();
    for scenario in SCENARIOS {
        report.cases.push(CaseReport {
            name: scenario.name,
            outcome: run_scenario(harness, scenario.name).await,
        });
    }
    report
}

/// Runs one scenario and panics with its reason when it fails: what a generated test calls.
///
/// # Panics
/// When the scenario fails, or is skipped without being listed in [`Harness::skips`].
#[allow(clippy::panic, reason = "a failed scenario is a failed test")]
pub async fn assert_scenario(harness: &dyn Harness, name: &'static str) {
    match run_scenario(harness, name).await {
        Outcome::Passed => {}
        Outcome::Skipped(why) => {
            assert!(
                harness.skips().contains(&name),
                "`{name}` was skipped ({why}) but the adapter does not list it as a skip"
            );
        }
        Outcome::Failed(why) => panic!("{name}: {why}"),
    }
}

/// Checks the harness's named skips against its target's capabilities: what the generated
/// `named_skips_match_the_capabilities` test calls.
///
/// # Panics
/// When they disagree (see [`check_skips`]).
#[allow(clippy::panic, reason = "a wrong skip list is a failed test")]
pub async fn assert_skips(harness: &dyn Harness) {
    let target = match harness.target("named_skips_match_the_capabilities").await {
        Ok(t) => t,
        Err(e) => panic!("the harness gave no target: {e}"),
    };
    let capabilities = harness.adapter().capabilities(&target);
    if let Err(e) = check_skips(&capabilities, &harness.skips()) {
        panic!("{e}");
    }
}
