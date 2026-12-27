//! The suite on the in-memory fake, under every fault profile (spec 024, A-H03-5): each profile
//! ends every scenario in the right state, after retries where the profile injects failures.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point; a failed expect IS the test failing"
)]

mod common;

/// No faults.
mod normal {
    use ever_one_plugin_deploy_fake::workload::Profile;

    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::with(Profile::Normal));
}

/// Every call takes time and readiness takes more observations.
mod slow {
    use ever_one_plugin_deploy_fake::workload::Profile;

    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::with(Profile::Slow));
}

/// Three calls in ten fail, half of the failing writes after they took effect.
mod flaky {
    use ever_one_plugin_deploy_fake::workload::Profile;

    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::with(Profile::Flaky(0.3)));
}

/// The first attempt of every apply stops halfway.
mod crash_mid_apply {
    use ever_one_plugin_deploy_fake::workload::Profile;

    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::with(Profile::CrashMidApply));
}

/// The target is unreachable when the scenario starts.
mod partition {
    use std::time::Duration;

    use ever_one_plugin_deploy_fake::workload::Profile;

    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::with(Profile::Partition(
        Duration::from_millis(60)
    )));
}

/// A target that claims neither `logs`, `exec`, `metrics`, volumes nor one-off runs: those scenarios are
/// skipped by name and check that the verbs answer `Unsupported`; everything else still runs.
mod without_optional_verbs {
    use crate::common::FakeHarness;

    ever_one_compute_conformance::compute_conformance!(FakeHarness::without_optional_verbs());
}

#[tokio::test]
async fn the_whole_suite_reports_every_scenario() {
    use ever_one_compute_conformance::{Outcome, SCENARIOS, run_suite};
    use ever_one_plugin_deploy_fake::workload::Profile;

    let report = run_suite(&common::FakeHarness::with(Profile::Normal)).await;
    assert_eq!(report.cases.len(), SCENARIOS.len());
    assert!(report.failures().is_empty(), "{}", report.summary());
    assert!(report.skipped().is_empty(), "{}", report.summary());

    let limited = run_suite(&common::FakeHarness::without_optional_verbs()).await;
    assert!(limited.failures().is_empty(), "{}", limited.summary());
    assert_eq!(
        limited.skipped(),
        [
            "logs_stream_is_bounded_and_resumes",
            "exec_round_trip",
            "metrics_are_present",
            "one_off_runs_end_with_their_exit_code",
            "runs_inside_a_ready_replica",
            "host_tasks_run_on_the_server",
            "named_volumes_outlive_their_consumers"
        ]
    );
    let passed = limited
        .cases
        .iter()
        .filter(|c| c.outcome == Outcome::Passed)
        .count();
    assert_eq!(passed, SCENARIOS.len() - 7);
}
