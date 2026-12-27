//! `ever-one-build-api` — builds (spec 032 / H11).
//!
//! A build turns a source (a Git commit, an upload) into signed images in a registry. The
//! `builds` plugin schedules builds and records them; builders run them. This crate is the seam
//! between the two, plus what both need to agree on:
//!
//! - [`BuildJob`]: what a builder is asked to build (validated by [`BuildJob::validate`]);
//! - [`BuildEvent`], [`Outcome`], [`EventPage`]: what it reports, read by cursor;
//! - [`BuildExecutor`] and the [`BuildExecutors`] slot: `builder-node`, `builder-kubernetes`,
//!   `builder-fake` (decision 6);
//! - [`fingerprint`]: when a build can be reused instead of run (decision 18);
//! - [`ImageVerifier`] and the [`ImageVerifiers`] slot: signature checks (decision 33);
//!   [`ImageSigner`] and the [`ImageSigners`] slot: a build's images signed (decision 31);
//! - [`SbomSummary`]: an image's SBOM in brief, as a builder reports it (decision 32);
//! - [`node`]: the node agent's `build.*` commands, which `builder-node` sends;
//! - [`conformance`]: the scenarios every executor passes (A-H11-2).
//!
//! Deployments start builds through H10's `Builds` slot (`ever-one-deploy-api`'s `pipeline`
//! module): that is the build-request seam, so this crate defines no second one.
//!
//! The contract grows additively: new fields have defaults, new strategies are new variants, new
//! executor verbs have default bodies.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod conformance;
pub mod event;
pub mod executor;
pub mod fingerprint;
pub mod job;
pub mod node;
pub mod sbom;
pub mod schedule;
pub mod verify;

use serde::{Deserialize, Serialize};

pub use event::{
    BuildEvent, BuiltImage, EventPage, FailureReason, LogStream, Outcome, Sequenced, StepStatus,
};
pub use executor::{
    Assignment, BuildExecutor, BuildExecutors, BuildHandle, ExecutorError, PruneReport, PruneScope,
};
pub use fingerprint::{FingerprintInputs, SourceIdentity, fingerprint};
pub use job::{
    Attest, BuildJob, BuildpacksSpec, CacheSpec, Checkout, DEFAULT_CNB_BUILDER, DetectSpec,
    GitAuth, ImageOutput, JobError, LOCAL_REGISTRY, Limits, LocalOutput, SecretsMode, Sensitive,
    Trust,
};
pub use sbom::SbomSummary;
pub use schedule::{BuilderInfo, BuilderTier, Choice, Need, Placement, choose};
pub use verify::{
    ImageSigner, ImageSigners, ImageVerifier, ImageVerifiers, Signed, Verification, VerifyPolicy,
};

/// How a resource is built (decisions 7–12; `image` resources are not built at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Strategy {
    /// The repository's Dockerfile.
    Dockerfile,
    /// A Dockerfile the detector writes.
    Detect,
    /// Cloud Native Buildpacks.
    Buildpacks,
    /// A build command whose output directory is served by `ever-one static`.
    Static,
    /// Every service of a Compose file or App manifest with a build context.
    Stack,
}

impl Strategy {
    /// Every strategy, in a fixed order.
    pub const ALL: [Self; 5] = [
        Self::Dockerfile,
        Self::Detect,
        Self::Buildpacks,
        Self::Static,
        Self::Stack,
    ];

    /// `dockerfile`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dockerfile => "dockerfile",
            Self::Detect => "detect",
            Self::Buildpacks => "buildpacks",
            Self::Static => "static",
            Self::Stack => "stack",
        }
    }

    /// The strategy named `s`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::Strategy;

    #[test]
    fn strategies_round_trip() {
        for s in Strategy::ALL {
            assert_eq!(Strategy::parse(s.as_str()), Some(s));
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::json!(s.as_str())
            );
        }
        assert_eq!(
            Strategy::parse("image"),
            None,
            "an image resource is not built"
        );
    }
}
