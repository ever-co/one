//! The suite's known-bad controls (constitution VII): an adapter with one flaw fails the scenario
//! that exists for it, and passes the others it does not touch. Without these a suite that
//! asserted nothing would look green.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use common::FakeHarness;
use ever_one_compute_conformance::{Harness, Images, Outcome, check_skips, run_scenario};
use ever_one_deploy_api::volume_target::{VolumeRef, VolumeTarget};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    Applied, Capabilities, ExecRequest, ExecSession, ExportArtifacts, IdempotencyKey, LogQuery,
    LogStream, MetricSeries, MetricsQuery, Observed, Plan, ProcessState, Subject, TargetCx,
    TargetError, TargetKind, TargetRow, WorkloadTarget,
};
use ever_one_plugin_deploy_fake::workload::{Profile, WorkloadFake};

/// What is wrong with the adapter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flaw {
    /// Applies every call, whatever its key.
    IgnoresKeys,
    /// Reports every process as running and ready.
    AlwaysReady,
    /// `destroy` answers success and removes nothing.
    LeavesOrphans,
    /// Answers `Invalid` when the target cannot be reached.
    FailsWhenUnreachable,
    /// Claims `exec` in its capabilities and answers `Unsupported`.
    ClaimsExecWithoutIt,
    /// Says "applied" without applying.
    AppliesNothing,
    /// Writes to the target while planning.
    PlanWrites,
    /// Exports the workload of an earlier release.
    ExportsStale,
    /// Remembers only the last key it applied.
    ForgetsOldKeys,
    /// Does not report the definition a replace is replacing.
    HidesPrevious,
    /// Deletes the data of the volumes a destroyed workload mounted (spec 034 decision 9 says
    /// never).
    DestroysVolumeData,
}

struct Flawed {
    inner: WorkloadFake,
    flaw: Flaw,
    fresh: AtomicU64,
    last_key: std::sync::Mutex<Option<String>>,
}

impl Flawed {
    fn fresh_key(&self) -> IdempotencyKey {
        IdempotencyKey::derived(&format!(
            "flawed:{}",
            self.fresh.fetch_add(1, Ordering::Relaxed)
        ))
    }
}

#[async_trait]
impl WorkloadTarget for Flawed {
    fn kind(&self) -> TargetKind {
        TargetKind::Fake
    }

    fn capabilities(&self, target: &TargetRow) -> Capabilities {
        WorkloadTarget::capabilities(&self.inner, target)
    }

    async fn plan(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        desired: &Workload,
        observed: &Observed,
    ) -> Result<Plan, TargetError> {
        let plan = self.inner.plan(cx, target, desired, observed).await?;
        if self.flaw == Flaw::PlanWrites {
            self.inner
                .apply(cx, target, &plan, self.fresh_key())
                .await?;
        }
        Ok(plan)
    }

    async fn apply(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        plan: &Plan,
        key: IdempotencyKey,
    ) -> Result<Applied, TargetError> {
        match self.flaw {
            Flaw::AppliesNothing => Ok(Applied::default()),
            Flaw::ForgetsOldKeys => {
                let last = self
                    .last_key
                    .lock()
                    .unwrap()
                    .replace(key.as_str().to_owned());
                if last.as_deref() == Some(key.as_str()) {
                    return Ok(Applied {
                        replayed: true,
                        ..Applied::default()
                    });
                }
                self.inner.apply(cx, target, plan, self.fresh_key()).await
            }
            Flaw::IgnoresKeys => {
                let applied = self.inner.apply(cx, target, plan, self.fresh_key()).await?;
                // It even claims the replay it did not honour.
                Ok(Applied {
                    replayed: true,
                    ..applied
                })
            }
            Flaw::FailsWhenUnreachable => {
                self.inner
                    .apply(cx, target, plan, key)
                    .await
                    .map_err(|e| match e {
                        TargetError::Unreachable(m) => TargetError::Invalid(m),
                        other => other,
                    })
            }
            _ => self.inner.apply(cx, target, plan, key).await,
        }
    }

    async fn observe(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<Observed, TargetError> {
        let mut observed = self.inner.observe(cx, target, subject).await?;
        if self.flaw == Flaw::AlwaysReady {
            for p in &mut observed.processes {
                p.state = ProcessState::Running;
                p.ready_replicas = p.desired_replicas;
            }
        }
        if self.flaw == Flaw::HidesPrevious {
            for p in &mut observed.processes {
                p.previous = None;
            }
        }
        Ok(observed)
    }

    async fn logs(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: LogQuery,
    ) -> Result<LogStream, TargetError> {
        self.inner.logs(cx, target, subject, query).await
    }

    async fn exec(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        request: ExecRequest,
    ) -> Result<ExecSession, TargetError> {
        if self.flaw == Flaw::ClaimsExecWithoutIt {
            return Err(TargetError::unsupported("exec"));
        }
        self.inner.exec(cx, target, subject, request).await
    }

    async fn metrics(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        query: MetricsQuery,
    ) -> Result<MetricSeries, TargetError> {
        self.inner.metrics(cx, target, subject, query).await
    }

    async fn destroy(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
        key: IdempotencyKey,
    ) -> Result<(), TargetError> {
        if self.flaw == Flaw::LeavesOrphans {
            return Ok(());
        }
        self.inner.destroy(cx, target, subject, key).await?;
        if self.flaw == Flaw::DestroysVolumeData {
            for name in self.inner.volume_names(&target.id) {
                let volume: VolumeRef = serde_json::from_value(serde_json::json!({
                    "id": name, "external_name": name, "driver": "fake", "size_gib": 1
                }))
                .unwrap();
                // A volume another workload still mounts refuses; the rest go.
                let _ = self
                    .inner
                    .delete(cx, target, &volume, self.fresh_key())
                    .await;
            }
        }
        Ok(())
    }

    async fn export(
        &self,
        cx: &TargetCx,
        target: &TargetRow,
        subject: &Subject,
    ) -> Result<ExportArtifacts, TargetError> {
        let export = self.inner.export(cx, target, subject).await?;
        if self.flaw == Flaw::ExportsStale {
            let mut stale = export.workload().unwrap_or_else(Workload::empty);
            for p in &mut stale.processes {
                p.replicas += 1;
            }
            return Ok(ExportArtifacts {
                artifacts: vec![ExportArtifacts::workload_artifact(&stale)],
            });
        }
        Ok(export)
    }
}

struct FlawedHarness {
    base: FakeHarness,
    flaw: Flaw,
}

impl FlawedHarness {
    fn new(flaw: Flaw) -> Self {
        Self {
            base: FakeHarness::with(Profile::Normal),
            flaw,
        }
    }
}

#[async_trait]
impl Harness for FlawedHarness {
    fn adapter(&self) -> Arc<dyn WorkloadTarget> {
        Arc::new(Flawed {
            inner: self.base.fake.clone(),
            flaw: self.flaw,
            fresh: AtomicU64::new(0),
            last_key: std::sync::Mutex::new(None),
        })
    }

    async fn target(&self, scenario: &str) -> Result<TargetRow, String> {
        self.base.target(scenario).await
    }

    fn images(&self) -> Images {
        self.base.images()
    }

    async fn set_reachable(&self, target: &TargetRow, reachable: bool) -> Result<(), String> {
        self.base.set_reachable(target, reachable).await
    }

    async fn writes(&self, target: &TargetRow) -> Option<u64> {
        self.base.writes(target).await
    }

    fn volumes(&self) -> Option<Arc<dyn VolumeTarget>> {
        self.base.volumes()
    }

    async fn write_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
        content: &[u8],
    ) -> Result<(), String> {
        self.base
            .write_file(target, subject, process, path, content)
            .await
    }

    async fn read_file(
        &self,
        target: &TargetRow,
        subject: &Subject,
        process: &str,
        path: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        self.base.read_file(target, subject, process, path).await
    }
}

/// Runs `scenario` against an adapter with `flaw`; the failure's reason, or `None` if it passed.
async fn failure(flaw: Flaw, scenario: &str) -> Option<String> {
    match run_scenario(&FlawedHarness::new(flaw), scenario).await {
        Outcome::Failed(why) => Some(why),
        Outcome::Passed | Outcome::Skipped(_) => None,
    }
}

#[tokio::test(start_paused = true)]
async fn each_flaw_fails_the_scenario_that_exists_for_it() {
    for (flaw, scenario, says) in [
        (Flaw::IgnoresKeys, "apply_is_idempotent_by_key", "replayed"),
        (
            Flaw::AlwaysReady,
            "failing_health_check_is_not_ready",
            "reported ready",
        ),
        (Flaw::AlwaysReady, "crash_loop_is_degraded", "degraded"),
        (Flaw::LeavesOrphans, "destroy_leaves_nothing", "left"),
        (
            Flaw::FailsWhenUnreachable,
            "unreachable_is_paused_not_failed",
            "Unreachable",
        ),
        (Flaw::ClaimsExecWithoutIt, "exec_round_trip", "unsupported"),
        (Flaw::AppliesNothing, "deploy_one_process", "becomes ready"),
        (Flaw::PlanWrites, "deploy_one_process", "changed the target"),
        (
            Flaw::ExportsStale,
            "export_reimports",
            "not the one applied",
        ),
        (
            Flaw::ForgetsOldKeys,
            "apply_is_idempotent_by_key",
            "old key",
        ),
        (
            Flaw::HidesPrevious,
            "rollback_to_the_previous_release",
            "does not report the definition it replaces",
        ),
        (Flaw::LeavesOrphans, "deploy_a_whole_workload", "left"),
        (
            Flaw::DestroysVolumeData,
            "named_volumes_outlive_their_consumers",
            "gone after its consumer was destroyed",
        ),
    ] {
        let why = failure(flaw, scenario)
            .await
            .unwrap_or_else(|| panic!("`{scenario}` passed on an adapter built to fail it"));
        assert!(
            why.contains(says),
            "`{scenario}` failed for another reason: {why}"
        );
    }
}

#[tokio::test]
async fn a_flaw_fails_only_what_it_touches() {
    // The control of the controls: the flawed adapters are otherwise the fake, which passes.
    assert_eq!(
        failure(Flaw::LeavesOrphans, "deploy_one_process").await,
        None
    );
    assert_eq!(failure(Flaw::IgnoresKeys, "update_the_image").await, None);
    assert_eq!(
        failure(Flaw::ExportsStale, "rollback_to_the_previous_release").await,
        None
    );
    assert_eq!(
        failure(Flaw::ExportsStale, "named_volumes_outlive_their_consumers").await,
        None
    );
}

#[test]
fn named_skips_must_match_the_capabilities() {
    let full: Capabilities = serde_json::from_value(serde_json::json!({
        "logs": true, "exec": true, "metrics": true, "volumes": "local", "jobs_one_off": true,
        "jobs_exec_mode": true, "jobs_host_tasks": true,
    }))
    .unwrap();
    let no_exec: Capabilities = serde_json::from_value(serde_json::json!({
        "logs": true, "metrics": true, "volumes": "local", "jobs_one_off": true,
        "jobs_exec_mode": true, "jobs_host_tasks": true,
    }))
    .unwrap();

    // The controls: no skip with everything claimed, the one skip with `exec` unclaimed.
    assert_eq!(check_skips(&full, &[]), Ok(()));
    assert_eq!(check_skips(&no_exec, &["exec_round_trip"]), Ok(()));

    // An unclaimed capability whose scenario is not listed.
    assert!(
        check_skips(&no_exec, &[])
            .unwrap_err()
            .contains("must be listed")
    );
    // A listed skip the capabilities claim.
    assert!(
        check_skips(&full, &["exec_round_trip"])
            .unwrap_err()
            .contains("claim `exec`")
    );
    // A scenario no adapter may skip.
    assert!(
        check_skips(&full, &["destroy_leaves_nothing"])
            .unwrap_err()
            .contains("every adapter runs it")
    );
    // A name that is no scenario.
    assert!(
        check_skips(&full, &["teleport"])
            .unwrap_err()
            .contains("names no scenario")
    );
}

#[tokio::test]
async fn a_listed_skip_passes_its_test() {
    ever_one_compute_conformance::assert_scenario(
        &FakeHarness::without_optional_verbs(),
        "exec_round_trip",
    )
    .await;
}

#[tokio::test]
#[should_panic(expected = "does not list it as a skip")]
async fn a_skip_the_adapter_does_not_list_fails_its_test() {
    let unlisted = FakeHarness::without_optional_verbs().skipping(Vec::new());
    ever_one_compute_conformance::assert_scenario(&unlisted, "exec_round_trip").await;
}
