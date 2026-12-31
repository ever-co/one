//! Keep the adapter, checked release and reviewed private route together.
use super::{
    AppProbes, AppRoute, AppUpstream, Gateway, GatewayApps, KubernetesTarget, PrivatePlan,
    PrivateRelease, Published, TargetError,
};
use async_trait::async_trait;
use ever_one_app_release::private::{Candidate, Deployment, Target, digest};
use serde_json::json;

use ever_one_app_target_api::{Bound, PrivateAppHost, Request, Settings};
use ever_one_deploy_api::workload_target::TargetKind;

#[async_trait]
impl PrivateAppHost for KubernetesTarget {
    fn kind(&self) -> TargetKind {
        TargetKind::Kubernetes
    }
    async fn plan(&self, request: Request<'_>) -> Result<Bound, TargetError> {
        let installation = request.installation;
        let wish = &installation.wish;
        let Settings::Kubernetes {
            bridge,
            control_host,
            secret,
            controller,
            controller_labels,
            entry_ranges,
            listener,
        } = &installation.settings
        else {
            return Err(super::invalid(
                "expected an attached cluster gateway installation",
            ));
        };
        let gateway = Gateway {
            id: wish.gateway.clone(),
            workspace: format!("wks_{}", wish.workspace),
            target: wish.target.clone(),
            home: wish.home_host.clone(),
            owner: installation.owner.clone(),
            policy_key: wish.policy_key.clone(),
            image: installation.image.clone(),
            bridge: bridge.clone(),
            control_host: control_host.clone(),
            secret: secret.clone(),
            controller: controller.clone(),
            controller_labels: controller_labels.clone(),
            entry_ranges: entry_ranges.clone(),
            listener: listener.clone(),
        };
        let plan = self
            .private_app(
                request.target,
                PrivateRelease {
                    wish,
                    gateway: &gateway,

                    subject: request.subject,
                    app: request.app,
                    workload: request.workload,
                    version: request.version,
                },
            )
            .await?;
        Ok(Box::new(SignedCluster(plan)))
    }
}

/// A private cluster plan reachable only through its signed deployment.
pub struct SignedCluster(PrivatePlan);

impl KubernetesTarget {
    /// Validate the installed gateway and render one authenticated private release.
    /// No target write, host change or permission grant occurs here.
    ///
    /// # Errors
    /// The release is incompatible with the trusted installation or placement.
    pub async fn signed_app(
        &self,
        candidate: Candidate<'_>,
        gateway: &Gateway,
    ) -> Result<Deployment<SignedCluster>, TargetError> {
        let d = candidate.destination();
        let plan = self
            .private_app(
                d.target,
                PrivateRelease {
                    wish: d.wish,
                    gateway,
                    subject: d.subject,
                    app: d.app,
                    workload: candidate.workload(),
                    version: candidate.version(),
                },
            )
            .await?;
        candidate
            .bind(SignedCluster(plan))
            .map_err(|_| super::invalid("private adapter did not bind to the signed release"))
    }
}

#[async_trait]
impl ever_one_app_release::private::ObservedTarget for SignedCluster {
    async fn uploaded(&self) -> Result<bool, TargetError> {
        let plan = &self.0;
        // A missing object can be reconciled by stage's guarded ensure.
        // Never patch an incompatible object as if it were absent.
        for object in [
            &plan.installation.namespace,
            &plan.candidate.namespace,
            &plan.installation.isolation,
            &plan.candidate.isolation,
        ]
        .into_iter()
        .chain(&plan.bindings)
        .chain(&plan.installation.resources)
        .chain(&plan.candidate.resources)
        .chain(&plan.candidate.grant)
        .chain([&plan.candidate.home_route, &plan.candidate.route])
        {
            let Some(live) = plan
                .client
                .get(&object.path())
                .await
                .map_err(|e| super::admission::api(&e))?
            else {
                return Ok(false);
            };
            super::admission::verify(object, &live)?;
        }
        plan.ready().await?;
        Ok(true)
    }
    async fn verify(&self, route: &AppRoute, probes: &AppProbes) -> Result<(), TargetError> {
        self.0.verify_reviewed(route, probes).await
    }
}

#[async_trait]
impl Target for SignedCluster {
    fn upstream(&self) -> AppUpstream {
        AppUpstream::Service(self.0.candidate.upstream.clone())
    }

    fn fingerprint(&self) -> String {
        let plan = &self.0;
        let installed = &plan.installation;
        let candidate = &plan.candidate;
        let objects: Vec<_> = [
            &installed.namespace,
            &installed.isolation,
            &candidate.namespace,
            &candidate.isolation,
        ]
        .into_iter()
        .chain(&plan.bindings)
        .chain(&installed.resources)
        .chain(&candidate.resources)
        .chain(&candidate.grant)
        .chain([&candidate.home_route, &candidate.route])
        .map(|o| (o.path(), &o.body))
        .collect();
        digest(&json!([objects, plan.quota, plan.limits]))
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
