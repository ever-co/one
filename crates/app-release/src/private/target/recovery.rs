//! S6 reconciliation for a first private container. The bound candidate
//! rejects services and migrations, so those two stages are checked no-ops.
//! Publication is confirmed independently by the enrolled gateway.
use super::{AppProbes, AppRoute, Pending, Published, Reviewed, Target, TargetError};
use crate::{
    Authenticated,
    stages::{
        Advance, Continue, Facts, Release, Scope, Stage, StageError, StageHost, Step,
        advance_recorded,
    },
};
use async_trait::async_trait;
use ever_one_deploy_api::{pipeline::stages::StageJournal, workload::sha256};

/// Readback and pre-publication checks on the already bound adapter.
#[async_trait]
pub trait ObservedTarget: Target {
    /// Check the exact release at its private placement. False means the
    /// target can safely reconcile a partial upload under its own key.
    ///
    /// # Errors
    /// Unavailable observation or conflicting ownership, release or manifest.
    async fn uploaded(&self) -> Result<bool, TargetError>;

    /// Confirm the fresh candidate and both authenticated and anonymous
    /// probes. A check at this step cannot publish a route.
    ///
    /// # Errors
    /// Isolation, readiness or gateway checks failed.
    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError>;
}

fn stop(code: &'static str, go_on: Continue) -> StageError {
    StageError {
        code,
        what_exists: None,
        go_on,
    }
}

fn unavailable(error: &TargetError) -> StageError {
    match error {
        TargetError::Invalid(_) | TargetError::Unsupported(_) => {
            stop("private_candidate_refused", Continue::Never)
        }
        TargetError::Capacity(_) => stop("private_capacity", Continue::Person),
        TargetError::Transient(_) | TargetError::Unreachable(_) => {
            stop("private_target_wait", Continue::Retry)
        }
    }
}

fn proof(step: &Step<'_>, version: Option<u64>) -> Facts {
    // Do not hash timestamps, order IDs, response bodies or attempt numbers.
    Facts {
        key: step.key().into(),
        digest: sha256(&format!(
            "one.private-stage.v1/{}/{}",
            step.key(),
            version.unwrap_or_default()
        )),
    }
}

impl<T: ObservedTarget> Pending<T> {
    /// Reconcile one step under the active deployment review. Supply a
    /// freshly verified package and the controller's original reservation.
    #[must_use]
    pub async fn advance(
        &self,
        package: &Authenticated,
        release_id: &str,
        deployment: &str,
        journal: &dyn StageJournal,
    ) -> Advance {
        let app = &self.guard.approval;
        let scope = Scope {
            workspace: app.subject.workspace,
            resource: &app.subject.resource,
            environment: &app.subject.environment,
            target: &app.route.target,
            release: release_id,
            placement: &app.hash(),
        };
        let Ok(release) = Release::new(scope, package) else {
            return Advance::Stopped(Stage::Built, stop("invalid_app_scope", Continue::Never));
        };
        if package.envelope_digest() != app.envelope
            || package.publisher_digest() != app.publisher
            || package.details().digest != app.package
            || package.document_digest() != app.document
            || package.repository() != app.repository
            || package.details().tag != app.tag
            || package.details().image.as_ref() != Some(&app.image)
        {
            return Advance::Stopped(
                Stage::Built,
                stop("private_package_changed", Continue::Never),
            );
        }
        let host = Host(self);
        advance_recorded(&host, &release, deployment, journal).await
    }
}

// Keep this private. No caller can invoke an individual effect out of order.
struct Host<'a, T>(&'a Pending<T>);

#[async_trait]
impl<T: ObservedTarget> StageHost for Host<'_, T> {
    async fn done(&self, step: &Step<'_>) -> Result<Option<Facts>, StageError> {
        let p = self.0;
        let guard = &p.guard;
        guard
            .authority
            .check(&guard.approval)
            .await
            .map_err(|_| stop("private_authority_required", Continue::Person))?;
        let mut version = None;
        match step.stage() {
            Stage::Built | Stage::Checked | Stage::Planned | Stage::Created | Stage::Migrated => {}
            Stage::Approved => {
                guard
                    .probes()
                    .await
                    .map_err(|_| stop("private_gateway_review", Continue::Person))?;
            }
            Stage::Uploaded => {
                if !p.target.uploaded().await.map_err(|e| unavailable(&e))? {
                    // A published release must never be recreated if the
                    // target appears empty after an interrupted switch.
                    if p.confirmed()
                        .await
                        .map_err(|_| stop("private_policy_wait", Continue::Retry))?
                        .is_some()
                    {
                        return Err(stop("private_release_missing", Continue::Never));
                    }
                    return Ok(None);
                }
            }
            Stage::Verified => {
                let probes = guard
                    .probes()
                    .await
                    .map_err(|_| stop("private_gateway_wait", Continue::Retry))?;
                p.target
                    .verify(&guard.approval.route, &probes)
                    .await
                    .map_err(|e| unavailable(&e))?;
            }
            Stage::Live => {
                version = p
                    .confirmed()
                    .await
                    .map_err(|_| stop("private_policy_wait", Continue::Retry))?;
                if version.is_none() {
                    return Ok(None);
                }
            }
        }
        Ok(Some(proof(step, version)))
    }

    async fn run(&self, step: &Step<'_>) -> Result<Facts, StageError> {
        let p = self.0;
        let version = match step.stage() {
            Stage::Uploaded => {
                p.stage().await.map_err(|e| unavailable(&e))?;
                None
            }
            Stage::Live => match Reviewed(p).promote().await.map_err(|e| unavailable(&e))? {
                Published::Accepted { version } if version > 0 => Some(version),
                Published::Proposed { .. } => {
                    return Err(stop("private_gateway_review", Continue::Person));
                }
                _ => return Err(stop("private_publication_refused", Continue::Never)),
            },
            _ => return Err(stop("unexpected_private_stage", Continue::Never)),
        };
        Ok(proof(step, version))
    }
}
