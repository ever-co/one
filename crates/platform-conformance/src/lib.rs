//! `ever-one-platform-conformance` — **one** conformance suite for the Ever One platform API (spec 014
//! decision 20), run through the client crate against `platform-fake` and against the real
//! service, so the fake cannot drift from the service and consumers can trust the fake.
//!
//! - **Core tier** — must pass everywhere: authentication, caller registration, caller-scoped
//!   tenants, quotas, target policy and its validation and versioning, targets, capacity and the
//!   policy denials, quota before policy before backend, idempotency, the problem shape, **a second
//!   consumer isolated by tenant and quota**, the inference policy layers and their isolation.
//! - **Lifecycle tier** — machines, identity issuance, exports and the destroy rules, batches,
//!   events, costs, tenant-owned targets, inference registrations and kill switches. An
//!   implementation may answer a lifecycle case with `501 not_implemented` (spec 014 decision 9):
//!   the case is then **skipped**, never passed.
//!
//! Both implementations are configured with [`fixture`] first. `platform-fake` must pass every
//! case; the real service must pass the core tier and may skip only the cases its test names, each
//! with the epic that removes the skip.

#![allow(
    clippy::result_large_err,
    reason = "Problem is the platform API's one error body"
)]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

mod cases;
pub mod fixture;

use ever_one_platform_client::PlatformClient;

/// The clients the suite drives.
#[derive(Debug, Clone)]
pub struct Subjects {
    /// [`fixture::CALLER_A`].
    pub a: PlatformClient,
    /// [`fixture::CALLER_B`]: the second consumer.
    pub b: PlatformClient,
    /// [`fixture::STRANGER`]: authenticated, registered nowhere.
    pub stranger: PlatformClient,
    /// No identity at all.
    pub anonymous: PlatformClient,
}

/// Which tier a case belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Must pass on every implementation.
    Core,
    /// May be skipped with `501 not_implemented`.
    Lifecycle,
}

/// How a case ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every assertion held.
    Passed,
    /// The implementation answered `501 not_implemented` (lifecycle tier only).
    Skipped(String),
    /// An assertion failed.
    Failed(String),
}

/// One case's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseReport {
    /// The case.
    pub name: &'static str,
    /// Its tier.
    pub tier: Tier,
    /// How it ended.
    pub outcome: Outcome,
}

/// The suite's result.
#[derive(Debug, Clone, Default)]
pub struct Report {
    /// Every case, in run order.
    pub cases: Vec<CaseReport>,
}

impl Report {
    /// The failed cases.
    #[must_use]
    pub fn failures(&self) -> Vec<&CaseReport> {
        self.cases
            .iter()
            .filter(|c| matches!(c.outcome, Outcome::Failed(_)))
            .collect()
    }

    /// The names of the skipped cases.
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
            .map(|c| {
                let (mark, detail) = match &c.outcome {
                    Outcome::Passed => ("pass", String::new()),
                    Outcome::Skipped(why) => ("skip", format!(" — {why}")),
                    Outcome::Failed(why) => ("FAIL", format!(" — {why}")),
                };
                format!("{mark} [{:?}] {}{detail}", c.tier, c.name)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Whether every case passed with no skip (what `platform-fake` must show).
    #[must_use]
    pub fn all_passed(&self) -> bool {
        self.cases.iter().all(|c| c.outcome == Outcome::Passed)
    }

    /// Whether every core case passed and every skip is in `allowed` (what the real service must
    /// show while its backends are scaffolds).
    #[must_use]
    pub fn core_passed_and_skips_within(&self, allowed: &[&str]) -> bool {
        self.failures().is_empty()
            && self.cases.iter().all(|c| match &c.outcome {
                Outcome::Skipped(_) => c.tier == Tier::Lifecycle && allowed.contains(&c.name),
                _ => true,
            })
    }
}

/// Runs every case. `run_id` makes tenant ids unique per run (implementations may keep state
/// between runs, the real service in Postgres).
pub async fn run(subjects: &Subjects, run_id: &str) -> Report {
    cases::run(subjects, run_id).await
}
