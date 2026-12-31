//! Keep the adapter, checked release and reviewed private route together.
use super::{
    AppProbes, AppRoute, AppUpstream, GatewayApply, GatewayApps, NodeTarget, PrivatePlan,
    PrivateRelease, Published, Subject, TargetError,
};
use async_trait::async_trait;
use ever_one_app_release::private::{Candidate, Deployment, Target, digest};
use serde_json::json;

/// A private node plan reachable only through its signed deployment.
pub struct SignedNode(PrivatePlan);

impl NodeTarget {
    /// Validate the installed gateway and render one authenticated private release.
    /// No target write, host change or permission grant occurs here.
    ///
    /// # Errors
    /// The release is incompatible with the trusted installation or placement.
    pub async fn signed_app(
        &self,
        candidate: Candidate<'_>,
        gateway: &GatewayApply,
        home: &Subject,
    ) -> Result<Deployment<SignedNode>, TargetError> {
        let d = candidate.destination();
        let plan = self
            .private_app(
                d.target,
                PrivateRelease {
                    wish: d.wish,
                    gateway,
                    home,
                    subject: d.subject,
                    app: d.app,
                    workload: candidate.workload(),
                    version: candidate.version(),
                },
            )
            .await?;
        candidate
            .bind(SignedNode(plan))
            .map_err(|_| super::invalid("private adapter did not bind to the signed release"))
    }
}

#[async_trait]
impl ever_one_app_release::private::ObservedTarget for SignedNode {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        let plan = &self.0;
        if plan.existing().await?.desired.is_empty() {
            return Ok(false);
        }
        // Once the agent has this release, a readiness delay is a wait,
        // never a request to reinstall an occupied scope.
        plan.ready().await?;
        Ok(true)
    }
    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError> {
        self.0.verify_reviewed(route, probes).await
    }
}

#[async_trait]
impl Target for SignedNode {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Port(self.0.port)
    }

    fn fingerprint(&self) -> String {
        let plan = &self.0;
        digest(&json!([
            plan.operation,
            plan.scopes[0].subject,
            plan.scopes[1].subject,
            plan.check,
            plan.path,
            plan.port
        ]))
    }

    async fn stage(&self) -> Result<(), TargetError> {
        self.0.stage().await
    }
    async fn promote(
        &self,
        route: &AppRoute,
        request: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        self.0
            .promote_reviewed(route, request, probes, publishers)
            .await
    }
}
