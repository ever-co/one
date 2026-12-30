//! A release-scoped bridge to the authenticated gateway control link.
//! Construct from the host's confirmed enrollment and approved route only.
use async_trait::async_trait;
use ever_one_app_gateway_api::{AppRoute, AppUpstream, GatewayWish, ProbeCall, ProbeMethod};
use ever_one_app_gateway_core::probe::EdgeTarget;
use ever_one_app_gateway_link::probe::{ApprovedStage, BindingProbe, ProbeHub};
use ever_one_crypto::es256::Es256Signer;
use ever_one_edge_cloud_api::{
    Deployment, Invocation, Operation, ProviderError as Error, UploadPlan,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::{PrivateProbe, ProbeEvidence};

/// Confirmed host data. A release supplies neither a signing key nor a link.
/// Recreate the observer on enrollment changes and obtain new approval.
pub struct GatewayObserver {
    /// Hub attached to the authenticated One link endpoint.
    pub hub: ProbeHub,
    /// Workspace policy signer held by the gateway controller.
    pub signer: Arc<Es256Signer>,
    /// Current enforcement mode, gateway and installed program.
    pub wish: GatewayWish,
    /// Original control plane issuing this policy.
    pub owner: String,
    /// Thumbprint of the gateway control key on this enrollment.
    pub key: String,
    /// Confirmed policy revision.
    pub policy: u64,
    /// The reviewed, currently private application.
    pub route: AppRoute,
    /// Health path selected from the document's checks.
    pub health: String,
    /// Physical worker hosting this gateway.
    pub gateway: String,
    /// Current provider version of that gateway.
    pub gateway_version: String,
}

impl GatewayObserver {
    /// Include this digest in the private rollout before showing its plan.
    ///
    /// # Errors
    /// Invalid enrollment, unapproved check path or unsupported route.
    pub fn pin(&self) -> Result<String, Error> {
        if self.policy == 0
            || self.key.is_empty()
            || self.owner.is_empty()
            || self.gateway.is_empty()
            || !self.route.check_paths.contains(&self.health)
            || !matches!(self.route.upstream, AppUpstream::Binding(_))
        {
            return Err(Error::Conflict("unconfirmed binding enrollment"));
        }
        let bytes = serde_json::to_vec(&(
            "edge-cloud.gateway.v1",
            &self.wish,
            &self.owner,
            &self.key,
            self.policy,
            &self.route,
            &self.health,
            &self.gateway,
            &self.gateway_version,
        ))
        .map_err(|_| Error::Refused("invalid binding enrollment"))?;
        Ok(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
    }

    fn bind(
        &self,
        p: &UploadPlan,
        staged: bool,
        expected: &Deployment,
    ) -> Result<BindingProbe, Error> {
        let rollout = p.rollout.as_ref().ok_or(Error::Unauthorized)?;
        let route = &self.route;
        if rollout.gateway_pin != self.pin()?
            || rollout.route != route.app.app
            || route.app.workspace != p.workspace
            || route.app.environment != p.environment
            || route.target != p.target
            || route.resource.as_ref() != Some(&p.resource)
            || !matches!(&route.upstream,AppUpstream::Binding(name) if *name==p.binding)
            || self.gateway != p.gateway
            || self.gateway_version != p.gateway_version
        {
            return Err(Error::Conflict("gateway scope changed"));
        }
        let approved = ApprovedStage {
            wish: &self.wish,
            owner: &self.owner,
            version: &p.release,
            route,
        };
        let edge = EdgeTarget {
            plan: p.hash()?,
            script: p.script.clone(),
            deployment: expected.id.clone(),
            version: expected.version.clone(),
            gateway_version: p.gateway_version.clone(),
            staged,
        };
        self.hub
            .bind_edge_at(
                approved,
                self.signer.clone(),
                self.key.clone(),
                self.policy,
                edge,
            )
            .map_err(|_| Error::Conflict("binding not approved"))
    }
}

#[async_trait]
impl PrivateProbe for GatewayObserver {
    fn validate(&self, owner: &str, p: &UploadPlan) -> Result<(), Error> {
        if self.owner != owner {
            return Err(Error::Unauthorized);
        }
        // Check the existing binding's shape and signer before any upload.
        // No order is signed or dispatched until observe.
        self.bind(
            p,
            false,
            &Deployment {
                id: p.deployment.clone(),
                version: p.version.clone(),
            },
        )
        .map(|_| ())
    }

    async fn observe(
        &self,
        p: &UploadPlan,
        op: Operation,
        expected: &Deployment,
    ) -> Result<ProbeEvidence, Error> {
        if !matches!(op, Operation::Stage | Operation::Activate)
            || expected.id == p.deployment
            || expected.version == p.version
        {
            return Err(Error::Refused("invalid worker operation"));
        }
        let staged = op == Operation::Stage;
        let probe = self.bind(p, staged, expected)?;
        let mut call = ProbeCall {
            app: self.route.app.clone(),
            version: p.release.clone(),
            method: ProbeMethod::Get,
            path: self.health.clone(),
            signed_in: false,
        };
        // A public route must stop here before the service identity is used.
        let denied = probe.call(&call).await.map_err(|_| Error::Unavailable)?;
        if !matches!(denied.result.status, 401 | 403) {
            return Err(Error::Conflict("gateway permitted anonymous request"));
        }
        call.signed_in = true;
        let checked = probe.call(&call).await.map_err(|_| Error::Unavailable)?;
        if checked.id == denied.id || !(200..300).contains(&checked.result.status) {
            return Err(Error::Conflict("gateway failed the service check"));
        }
        Ok(ProbeEvidence {
            route: self.route.app.app.clone(),
            anonymous_denied: true,
            invocation: Invocation {
                deployment: expected.id.clone(),
                staged,
                id: checked.id,
                issued_at: i64::try_from(checked.issued_at).map_err(|_| Error::Unavailable)?,
                host: self.route.host.clone(),
                path: call.path,
                status: checked.result.status,
            },
        })
    }
}
