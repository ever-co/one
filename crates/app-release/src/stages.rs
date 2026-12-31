//! S6 §3. One release order for the deployment program and local hosts.
//! A host owns the lease, external operations and authoritative observations.
//! A journal entry alone cannot authorize an effect or establish readiness.
use crate::Authenticated;
use anyhow::{Result, ensure};
use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload::valid_digest;
use serde::Serialize;

#[cfg(test)]
mod tests;

/// The nine stages of an App release, independent of the target adapter.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// Build and retain the signed artifact.
    Built,
    /// Check the package and target capabilities.
    Checked,
    /// Determine resources, costs, rights and exposure.
    Planned,
    /// Confirm the exact plan and rights.
    Approved,
    /// Recheck authority and create or recover needs in the ledger.
    Created,
    /// Confirm the applied migration prefix and migrate under a lease.
    Migrated,
    /// Stage the new version without traffic.
    Uploaded,
    /// Prove health, authorized access and the required anonymous denial.
    Verified,
    /// Switch traffic and confirm the exact release is serving.
    Live,
}

impl Stage {
    /// Stable spelling used in stage keys and the release history.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Built => "built",
            Self::Checked => "checked",
            Self::Planned => "planned",
            Self::Approved => "approved",
            Self::Created => "created",
            Self::Migrated => "migrated",
            Self::Uploaded => "uploaded",
            Self::Verified => "verified",
            Self::Live => "live",
        }
    }

    /// The order is shared by all hosts. A no-op needs evidence too.
    pub const ALL: [Self; 9] = [
        Self::Built,
        Self::Checked,
        Self::Planned,
        Self::Approved,
        Self::Created,
        Self::Migrated,
        Self::Uploaded,
        Self::Verified,
        Self::Live,
    ];
}

/// Durable identities from the host, never from a publisher's document.
#[derive(Clone, Copy, Serialize)]
pub struct Scope<'a> {
    /// Owning workspace.
    pub workspace: WorkspaceId,
    /// Stable App resource ID.
    pub resource: &'a str,
    /// Environment ID, independent of its display name.
    pub environment: &'a str,
    /// Target or local installation ID.
    pub target: &'a str,
    /// The release being resumed, stable across attempts and worker restarts.
    pub release: &'a str,
    /// Pinned placement and settings digest.
    pub placement: &'a str,
}

/// A freshly authenticated distribution tied to the host's immutable scope.
pub struct Release<'a> {
    scope: Scope<'a>,
    package: &'a Authenticated,
    id: String,
}

impl<'a> Release<'a> {
    /// Recreate the same identity after opening the exact signed attachment.
    ///
    /// # Errors
    /// Missing deployment identifiers or an invalid placement digest.
    pub fn new(scope: Scope<'a>, package: &'a Authenticated) -> Result<Self> {
        ensure!(
            [
                scope.resource,
                scope.environment,
                scope.target,
                scope.release
            ]
            .iter()
            .all(|id| !id.is_empty() && id.trim() == *id && !id.chars().any(char::is_control))
                && valid_digest(scope.placement),
            "invalid App release scope"
        );
        let id = crate::hash(&serde_json::to_vec(&(
            "one.app-release.v1",
            scope,
            package.envelope_digest(),
            package.publisher_digest(),
            package.document_digest(),
            &package.details().digest,
        ))?);
        Ok(Self { scope, package, id })
    }

    /// The host's placement pins.
    #[must_use]
    pub const fn scope(&self) -> Scope<'a> {
        self.scope
    }

    /// Signed content. Authority to use it still comes from the current host.
    #[must_use]
    pub const fn package(&self) -> &'a Authenticated {
        self.package
    }

    fn step(&self, stage: Stage) -> Step<'_> {
        let key = crate::hash(format!("one.app-stage.v1/{}/{}", self.id, stage.name()).as_bytes());
        Step {
            release: self,
            stage,
            key,
        }
    }
}

/// A host operation and the stable key shared by its checks and retries.
pub struct Step<'a> {
    release: &'a Release<'a>,
    stage: Stage,
    key: String,
}

impl Step<'_> {
    /// Identity of the signed package and its intended destination.
    #[must_use]
    pub const fn release(&self) -> &Release<'_> {
        self.release
    }
    /// The operation to reconcile.
    #[must_use]
    pub const fn stage(&self) -> Stage {
        self.stage
    }
    /// Include in the target claim before writing. Retain across restarts.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Target-observed evidence, without customer data or provider credentials.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Facts {
    /// The key observed at the target, independent of this request.
    pub key: String,
    /// Hash of the stable evidence, excluding poll times and attempt IDs.
    pub digest: String,
}

/// What is needed before another attempt.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Continue {
    /// Check again after backoff. Never assume a write failed.
    Retry,
    /// An owner must supply missing settings.
    Settings,
    /// A human decision is required.
    Person,
    /// This release cannot proceed unchanged.
    Never,
}

/// A failure or an explicit waiting state. Omit sensitive provider messages.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StageError {
    /// Stable diagnostic code.
    pub code: &'static str,
    /// Known remaining effect, if the host can identify it.
    pub what_exists: Option<Facts>,
    /// What should happen next.
    pub go_on: Continue,
}

/// An adapter for the existing deployment controller or another S6 host.
/// The host enforces the resource lease, permission and current signer at
/// mutation boundaries. A key alone never authorizes a write.
#[async_trait]
pub trait StageHost: Send + Sync {
    /// Read the target or current authority. Only definitive absence permits
    /// an attempt. A timeout, drift or uncertain earlier write is an error.
    ///
    /// # Errors
    /// The target cannot prove the current state or the release must wait.
    async fn done(&self, step: &Step<'_>) -> Result<Option<Facts>, StageError>;
    /// Perform one fenced, idempotent action with this step's key.
    ///
    /// # Errors
    /// The action failed, cannot be authorized or needs an external decision.
    async fn run(&self, step: &Step<'_>) -> Result<Facts, StageError>;
}

/// Result of one attempt. Callers record the outcome, then resume on their
/// usual scheduler. Never spin on a waiting or ambiguous result.
#[derive(Debug, Eq, PartialEq)]
pub enum Advance {
    /// One external operation completed and was observed independently.
    Applied(Stage, Facts),
    /// The exact version is already serving, or has just been confirmed.
    Live(Facts),
    /// No later stage was attempted.
    Stopped(Stage, StageError),
}

fn checked(step: &Step<'_>, facts: Facts) -> Result<Facts, StageError> {
    if facts.key != step.key() || !valid_digest(&facts.digest) {
        return Err(StageError {
            code: "stage_evidence_mismatch",
            what_exists: None,
            go_on: Continue::Never,
        });
    }
    Ok(facts)
}

async fn reconcile(host: &dyn StageHost, step: &Step<'_>) -> Result<(Facts, bool), StageError> {
    if let Some(done) = host.done(step).await? {
        return Ok((checked(step, done)?, false));
    }
    let written = checked(step, host.run(step).await?)?;
    let Some(observed) = host.done(step).await? else {
        return Err(StageError {
            code: "stage_unconfirmed",
            what_exists: Some(written),
            go_on: Continue::Retry,
        });
    };
    let observed = checked(step, observed)?;
    if observed != written {
        return Err(StageError {
            code: "stage_changed",
            what_exists: Some(observed),
            go_on: Continue::Never,
        });
    }
    Ok((observed, true))
}

/// Recheck the prefix and attempt at most the first outstanding stage.
/// An acknowledgment from a write without matching readback never advances.
#[must_use]
pub async fn advance(host: &dyn StageHost, release: &Release<'_>) -> Advance {
    for stage in Stage::ALL {
        match reconcile(host, &release.step(stage)).await {
            Err(error) => return Advance::Stopped(stage, error),
            Ok((facts, _)) if stage == Stage::Live => return Advance::Live(facts),
            Ok((facts, true)) => return Advance::Applied(stage, facts),
            Ok((_, false)) => {}
        }
    }
    Advance::Stopped(
        Stage::Live,
        StageError {
            code: "stage_missing",
            what_exists: None,
            go_on: Continue::Never,
        },
    )
}
