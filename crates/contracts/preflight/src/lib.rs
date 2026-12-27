//! `ever-one-preflight-api` — pre-flight checks and failure explanations (spec 083 / H62).
//!
//! Before a deploy flow creates anything it asks every registered check whether the plan can work:
//! the repository is readable, the branch exists, the target can run this kind, the port is free,
//! the required variables are set, the names are free. Each answer is a list of [`Finding`]s; a
//! finding at [`Level::Blocker`] stops the create. When a deploy fails anyway, the
//! [`Explainers`] turn what is known about the failure into a cause, a fix and a next step.
//!
//! Everything here is a seam (constitution I): the plugin that owns the data owns its check
//! (`sources` checks the repository, `compute` the target, `resources` the names), and registers
//! it into the [`PreflightChecks`] slot at `init`. A new target kind brings its own checks.
//!
//! - [`finding`]: [`Finding`], [`Level`], [`Next`];
//! - [`input`]: [`PreflightInput`], what every check reads;
//! - [`checks`]: [`PreflightCheck`] and the [`PreflightChecks`] slot (parallel, 3 s per check,
//!   8 s in all; a check that fails or runs out of time is one [`CHECK_UNAVAILABLE`] warning);
//! - [`explain`]: [`Explainer`], [`FailureFacts`], [`Explanation`], [`NextStep`] and the
//!   [`Explainers`] slot (the first match wins, in registration order);
//! - `testing` (feature `testing`): scripted checks and explainers for other crates' tests.
//!
//! The contract grows additively: a new field has a default, a new code is a string.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod checks;
pub mod explain;
pub mod finding;
pub mod input;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use checks::{CHECK_TIMEOUT, PreflightCheck, PreflightChecks, RUN_TIMEOUT};
pub use explain::{Explainer, Explainers, Explanation, FailureFacts, NextStep};
pub use finding::{CHECK_UNAVAILABLE, Finding, Level, Next, has_blocker};
pub use input::{
    DatabaseWant, DomainWant, Names, PortWant, PreflightInput, SourceFacts, VariableWant,
};
