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

pub use ever_one_deploy_api::pipeline::stages::{Continue, Facts, Stage, StageError};
use ever_one_deploy_api::pipeline::stages::{Operation, StageJournal};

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

fn stop(code: &'static str, go_on: Continue) -> StageError {
    StageError {
        code,
        what_exists: None,
        go_on,
    }
}

async fn reconcile(
    host: &dyn StageHost,
    step: &Step<'_>,
    previous: Option<&str>,
) -> Result<(Facts, bool), StageError> {
    let found = host.done(step).await?;
    if let Some(expected) = previous
        && found.as_ref().map(|f| f.digest.as_str()) != Some(expected)
    {
        // A confirmed effect disappeared or changed. Never recreate it on
        // the authority of a stale receipt.
        return Err(stop("stage_observation_changed", Continue::Never));
    }
    if let Some(done) = found {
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
    run(host, release, None).await
}

/// Reconcile through the App document journal in the deployment program.
/// Recover a written effect by observation, including when a previous
/// attempt failed to record it. A journal row never permits skipping a check.
#[must_use]
pub async fn advance_recorded(
    host: &dyn StageHost,
    release: &Release<'_>,
    deployment: &str,
    journal: &dyn StageJournal,
) -> Advance {
    run(host, release, Some((journal, deployment))).await
}

async fn record(
    host: &dyn StageHost,
    step: &Step<'_>,
    journal: &dyn StageJournal,
    deployment: &str,
) -> Result<(Facts, bool), StageError> {
    let scope = step.release.scope;
    let op = Operation {
        workspace: scope.workspace,
        resource: scope.resource,
        environment: scope.environment,
        release: scope.release,
        identity: &step.release.id,
        deployment,
        stage: step.stage,
        key: step.key(),
    };
    let failed = |error| match error {
        ever_one_core::OneError::Conflict(_) => stop("stage_journal_conflict", Continue::Never),
        _ => stop("stage_journal_failed", Continue::Retry),
    };
    let attempt = journal.begin(&op).await.map_err(failed)?;
    let result = reconcile(host, step, attempt.observed.as_deref()).await;
    journal
        .finish(&op, &attempt, result.as_ref().map(|(facts, _)| facts))
        .await
        .map_err(failed)?;
    result
}

async fn run(
    host: &dyn StageHost,
    release: &Release<'_>,
    store: Option<(&dyn StageJournal, &str)>,
) -> Advance {
    for stage in Stage::ALL {
        let step = release.step(stage);
        let result = match store {
            Some((journal, deployment)) => record(host, &step, journal, deployment).await,
            None => reconcile(host, &step, None).await,
        };
        match result {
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
