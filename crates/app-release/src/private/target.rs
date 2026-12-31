//! Installation authority and gateway rights are independent decisions.
mod recovery;
use super::digest;
use async_trait::async_trait;
use ever_one_app_gateway_api::{
    AppProbes, AppPublisher, AppRef, AppRoute, AppState, AppUpstream, GatewayApps, GatewayWish,
    Published,
    apps::{ReleaseReview, ReviewedApp},
};
use ever_one_core::OneError;
use ever_one_deploy_api::workload_target::{Subject, TargetError, TargetKind};
pub use recovery::ObservedTarget;
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;

/// Everything the control plane commits to when it approves a placement.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    /// Canonical repository URL.
    pub repository: String,
    /// Full hash of the independently trusted publisher public key.
    pub publisher: String,
    /// Original signed document.
    pub document: String,
    /// Manifest digest.
    pub package: String,
    /// Exact release attachment.
    pub envelope: String,
    /// Version tag.
    pub tag: String,
    /// Name of the reserved App.
    pub name: String,
    /// Release program holding the placement leases.
    pub program: String,
    /// Installed gateway and pinned public policy key.
    pub gateway: GatewayWish,
    /// Effective rights, host and backend derived from the signed inputs.
    pub route: AppRoute,
    /// Owning workspace, project, resource, instance and environment.
    pub subject: Subject,
    /// Fully qualified immutable container reference.
    pub image: String,
    /// Only a node or attached cluster.
    pub target_kind: TargetKind,
    /// Digest of the operator's placement settings.
    pub placement: String,
    /// Digest of adapter rendering and installation settings.
    pub rendered: String,
    /// Digest of the compiled workload.
    pub workload: String,
}

impl Approval {
    /// Compare to the approved digest from durable program storage.
    #[must_use]
    pub fn hash(&self) -> String {
        digest(&json!(["one.private-container.v1", self]))
    }
}

/// Supplied by the trusted deployment controller, never by the release.
#[async_trait]
pub trait Authority: Send + Sync {
    /// Check the current principal, publisher trust, live placement and exclusive
    /// host and resource leases against the approved program and its exact hash.
    /// A digest from the caller alone conveys no authority.
    ///
    /// # Errors
    /// Any failed, expired, changed or unconfirmed decision.
    async fn check(&self, approval: &Approval) -> Result<(), OneError>;
}

/// Adapter bound to a single authenticated private candidate.
#[async_trait]
pub trait Target: Send + Sync {
    /// Target-generated private endpoint.
    fn upstream(&self) -> AppUpstream;
    /// Hash the rendered configuration, including isolation and gateway inputs.
    fn fingerprint(&self) -> String;
    /// Stage without publishing.
    ///
    /// # Errors
    /// The target cannot prove admission or apply the private workload.
    async fn stage(&self) -> Result<(), TargetError>;
    /// Check both private probes, revalidate the candidate and call the supplied publisher.
    ///
    /// # Errors
    /// Unsafe reachability, drift, failed probes or failed publication.
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError>;
}

/// The original signature retained when binding a verified package to its
/// final placement. Never serialized or constructed from operator input.
#[derive(Clone)]
pub struct PublisherProof {
    plan: String,
    signature: bytes::Bytes,
}

impl PublisherProof {
    /// Verify the signed package identity again with the current workspace
    /// key. The deployment hash binds the original checked bytes and rendering
    /// to this attempt. A resumed program must reopen the signed attachment.
    ///
    /// # Errors
    /// The approval, package identity, public key or signature differs.
    pub fn recheck(&self, app: &Approval, key: &str) -> Result<(), OneError> {
        let refuse = || OneError::forbidden("private App signature no longer matches");
        if self.plan != app.hash()
            || crate::publisher_digest(key).map_err(|_| refuse())? != app.publisher
        {
            return Err(refuse());
        }
        let message =
            crate::signed_message(1, &app.repository, &app.tag, &app.package, Some(&app.image))
                .map_err(|_| refuse())?;
        if !ever_one_crypto::ecdsa::verify_p256(key, &message, &self.signature) {
            return Err(refuse());
        }
        Ok(())
    }
}

/// Immutable, read-only proposal with no exposed mutation handle.
pub struct Deployment<T> {
    approval: Arc<Approval>,
    release: ReleaseReview,
    proof: PublisherProof,
    target: T,
}

impl<T: Target> Deployment<T> {
    pub(super) fn new(
        approval: Approval,
        release: ReleaseReview,
        target: T,
        signature: bytes::Bytes,
    ) -> Self {
        Self {
            proof: PublisherProof {
                plan: approval.hash(),
                signature,
            },
            approval: Arc::new(approval),
            release,
            target,
        }
    }

    /// Original signature bound to this exact private proposal.
    #[must_use]
    pub fn publisher_proof(&self) -> &PublisherProof {
        &self.proof
    }

    /// The exact proposal shown to the operator.
    #[must_use]
    pub fn proposal(&self) -> &Approval {
        &self.approval
    }

    /// Bind the gateway policy to this program. This may open a human rights
    /// review. It does not stage or publish the workload.
    ///
    /// # Errors
    /// Unavailable gateway, invalid lease or unauthorized release.
    pub async fn review(
        self,
        authority: Arc<dyn Authority>,
        apps: &GatewayApps,
    ) -> Result<Pending<T>, OneError> {
        authority.check(&self.approval).await?;
        let review = apps
            .get()?
            .review(&self.approval.route, self.release)
            .await?;
        if review
            .request
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(OneError::invalid("missing private approval identifier"));
        }
        let guard = Guard {
            approval: self.approval,
            authority,
            review,
        };
        Ok(Pending {
            guard: Arc::new(guard),
            target: self.target,
        })
    }
}

struct Guard {
    approval: Arc<Approval>,
    authority: Arc<dyn Authority>,
    review: ReviewedApp,
}

impl Guard {
    async fn probes(&self) -> Result<AppProbes, TargetError> {
        self.authority
            .check(&self.approval)
            .await
            .map_err(|_| denied())?;
        // Never consume a human decision for staging or checking health.
        let probes = self
            .review
            .publishers
            .get()
            .map_err(|_| denied())?
            .private_probes(&self.approval.gateway)
            .await
            .map_err(|_| denied())?;
        probes.get().map_err(|_| denied())?;
        self.authority
            .check(&self.approval)
            .await
            .map_err(|_| denied())?;
        Ok(probes)
    }
}

fn denied() -> TargetError {
    TargetError::Invalid("current private release authority and gateway approval required".into())
}

#[async_trait]
impl AppPublisher for Guard {
    async fn publish(&self, route: &AppRoute, answer: Option<&str>) -> Result<Published, OneError> {
        if route != &self.approval.route || answer != self.review.request.as_deref() {
            return Err(OneError::forbidden("private release scope changed"));
        }
        // Health checks can take a minute. Check the program and leases again
        // inside the publisher, after both probes, immediately before switching.
        self.authority.check(&self.approval).await?;
        self.review.publishers.get()?.publish(route, answer).await
    }
    async fn withdraw(&self, _: &AppRef, _: u16) -> Result<(), OneError> {
        Err(OneError::forbidden("private release cannot withdraw apps"))
    }
    async fn told(&self, _: &AppRef, _: AppState) -> Result<(), OneError> {
        Err(OneError::forbidden(
            "private release cannot change availability",
        ))
    }
}

/// A scoped review that may still need a signed-in person's decision.
pub struct Pending<T> {
    guard: Arc<Guard>,
    target: T,
}

impl<T: Target> Pending<T> {
    /// Only this question can authorize additional App rights.
    #[must_use]
    pub fn question(&self) -> Option<&str> {
        self.guard.review.request.as_deref()
    }

    /// Return the original published policy version only once the enrolled
    /// gateway has confirmed a current policy with this exact reviewed route.
    /// No publication yet returns `None`. A failed read must never trigger
    /// another publication.
    ///
    /// # Errors
    /// Stale authority, changed route, unconfirmed policy or missing enrollment.
    pub async fn confirmed(&self) -> Result<Option<u64>, OneError> {
        let guard = &self.guard;
        guard.authority.check(&guard.approval).await?;
        let version = guard
            .review
            .publishers
            .get()?
            .private_confirmation(&guard.approval.gateway)
            .await?;
        guard.authority.check(&guard.approval).await?;
        Ok(version)
    }

    /// Recheck authority and the non-consuming gateway decision before any apply.
    ///
    /// # Errors
    /// Approval or gateway unavailable, failed admission or target write.
    pub async fn stage(&self) -> Result<Reviewed<'_, T>, TargetError> {
        self.guard.probes().await?;
        self.target.stage().await?;
        Ok(Reviewed(self))
    }
}

/// A staged candidate. No action outside this private route is allowed.
pub struct Reviewed<'a, T>(&'a Pending<T>);

impl<T: Target> Reviewed<'_, T> {
    /// Require new probes on every attempt. Only an accepted result proves a
    /// policy switch. The caller must still check gateway acknowledgement.
    ///
    /// # Errors
    /// Drift, loss of authority or a refused health check.
    pub async fn promote(&self) -> Result<Published, TargetError> {
        let guard = &self.0.guard;
        let probes = guard.probes().await?;
        let publishers = GatewayApps::new();
        publishers.install(guard.clone()).map_err(|_| denied())?;
        self.0
            .target
            .promote(
                &guard.approval.route,
                self.0.question(),
                &probes,
                &publishers,
            )
            .await
    }
}
