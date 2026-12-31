//! Staging and promotion of private app releases on an attached cluster.
//!
//! The caller holds the signed release, the subject's deployment lease and its accepted
//! rights. This path has no generic workload fallback. All public routes end at the
//! gateway, including while a candidate starts or a check fails. The only traffic
//! switch is publication of the policy naming the checked, version-specific Service.

mod admission;
mod signed;
pub use signed::SignedCluster;
mod health;
#[cfg(test)]
mod tests;

use crate::adapter::{KubernetesTarget, owner};
use ever_one_app_gateway_api::{
    AppProbes, AppRef, AppRoute, AppUpstream, DefaultAccess, Form, GatewayApps, GatewayMode,
    GatewayWish, HostState, Place, ProbeCall, ProbeMethod, Published, Waiting,
};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{Subject, TargetError, TargetKind, TargetRow};
use ever_one_k8s_apply::Client;
use ever_one_k8s_render::app_gateway::{Candidate, Gateway, Installation};
use ever_one_k8s_render::objects::Object;
use ever_one_k8s_render::standard::Context;

fn invalid(message: &str) -> TargetError {
    TargetError::Invalid(message.to_owned())
}
fn waiting(message: &str) -> TargetError {
    TargetError::Transient(message.to_owned())
}
fn refused(reasons: Vec<String>) -> TargetError {
    invalid(
        &reasons
            .into_iter()
            .next()
            .unwrap_or_else(|| "invalid private release".into()),
    )
}

/// One approved release, joined to its trusted target placement by the control plane.
/// None of these settings are accepted from the app's process environment.
pub struct PrivateRelease<'a> {
    /// The installed gateway and its public policy key.
    pub wish: &'a GatewayWish,
    /// Operator-approved image pins, controller and host settings.
    pub gateway: &'a Gateway,
    /// Placement of this resource.
    pub subject: &'a Subject,
    /// The release's app and logical environment.
    pub app: &'a AppRef,
    /// Release contents lowered to an HTTP process and an authenticated route.
    pub workload: &'a Workload,
    /// Digest of the verified release envelope.
    pub version: &'a str,
}

/// A connected, validated deployment plan. The client and manifests cannot be
/// replaced between review, preparation, direct-reach checks and the policy switch.
pub struct PrivatePlan {
    client: Client,
    installation: Installation,
    candidate: Candidate,
    app: AppRef,
    target: String,
    resource: String,
    gateway_digest: String,
    bindings: [Object; 2],
    quota: bool,
    limits: bool,
}

impl KubernetesTarget {
    /// Connects using the cluster's existing sealed configuration. Writes nothing.
    ///
    /// # Errors
    /// An incompatible target, scope mismatch, shadow/off mode or unsupported feature.
    pub async fn private_app(
        &self,
        target: &TargetRow,
        release: PrivateRelease<'_>,
    ) -> Result<PrivatePlan, TargetError> {
        let PrivateRelease {
            wish,
            gateway,
            subject,
            app,
            workload,
            version,
        } = release;
        if target.kind != TargetKind::Kubernetes
            || target.workspace != Some(wish.workspace)
            || wish.mode != GatewayMode::On
            || wish.form != Form::Server
            || wish.place != Place::Yours
            || wish.target != target.id
            || gateway.target != target.id
            || gateway.id != wish.gateway
            || gateway.workspace != format!("wks_{}", wish.workspace)
            || subject.workspace != wish.workspace
            || app.workspace != wish.workspace
            || app.app.is_empty()
            || app.environment.is_empty()
            || subject.resource.is_empty()
            || subject.environment.is_empty()
            || subject.project.is_empty()
            || gateway.policy_key != wish.policy_key
            || gateway.home != wish.home_host
            || gateway.image.digest != wish.digest
        {
            return Err(invalid(
                "private release, gateway and attached target do not agree",
            ));
        }
        let installation = gateway.render().map_err(refused)?;
        let connected = self.connector.connect(target).await?;
        let settings = connected.settings;
        if !settings.precreated.is_empty()
            || !settings.ingress_namespaces.contains(&gateway.controller)
        {
            return Err(invalid(
                "this gateway needs managed namespaces and a trusted ingress controller",
            ));
        }
        let mut cx = Context::new("", owner(subject));
        cx.owner.workspace.clone_from(&gateway.workspace);
        cx.route_api = settings.route_api;
        cx.tls = settings.tls;
        cx.node_selector = settings.node_selector;
        cx.tolerations = settings.tolerations;
        let candidate = installation
            .candidate(&cx, workload, version)
            .map_err(refused)?;
        let binding = |ns: &str| {
            ever_one_k8s_render::app_gateway::role_binding(
                ns,
                crate::rbac::WORKLOADS_ROLE,
                crate::rbac::SERVICE_ACCOUNT,
                crate::rbac::SYSTEM_NAMESPACE,
            )
            .map_err(refused)
        };
        let bindings = [
            binding(&installation.namespace.name)?,
            binding(&candidate.namespace.name)?,
        ];
        Ok(PrivatePlan {
            client: connected.client,
            installation,
            candidate,
            app: app.clone(),
            target: target.id.clone(),
            resource: subject.resource.clone(),
            gateway_digest: wish.digest.clone(),
            bindings,
            quota: settings.quota,
            limits: settings.limit_range,
        })
    }
}

impl PrivatePlan {
    /// Public manifests and the destination for signed, version-bound test orders.
    #[must_use]
    pub const fn candidate(&self) -> &Candidate {
        &self.candidate
    }

    /// The gateway's namespace, Secret references, policies, Services and server.
    #[must_use]
    pub const fn installation(&self) -> &Installation {
        &self.installation
    }

    /// Applies the two restricted namespaces, account bindings and network rules. A
    /// gateway operator can now provision the referenced PostgreSQL and vault Secret.
    ///
    /// # Errors
    /// Admission changes the required posture or extra ingress policies exist.
    pub async fn prepare(&self) -> Result<(), TargetError> {
        admission::account(&self.client).await?;
        for object in [
            &self.installation.namespace,
            &self.candidate.namespace,
            &self.bindings[0],
            &self.bindings[1],
            &self.installation.isolation,
            &self.candidate.isolation,
        ] {
            admission::ensure(&self.client, object).await?;
        }
        self.isolated().await?;
        admission::limits(&self.client, &self.candidate, self.limits, self.quota).await
    }

    /// Starts the candidate, without changing the gateway's policy. Only quota sizing
    /// can change in place. A retry or a previous release cannot replace serving objects.
    ///
    /// # Errors
    /// Conflicts, rejection by admission, an unavailable API or unsafe live state.
    pub async fn stage(&self) -> Result<(), TargetError> {
        self.prepare().await?;
        for object in &self.installation.resources {
            admission::ensure(&self.client, object).await?;
        }
        for object in self
            .candidate
            .resources
            .iter()
            .chain(self.candidate.grant.iter())
            .chain([&self.candidate.home_route, &self.candidate.route])
        {
            if object.info.kind == "Deployment" {
                if let Some(live) = self
                    .client
                    .get(&object.path())
                    .await
                    .map_err(|e| admission::api(&e))?
                {
                    admission::verify(object, &live)?;
                } else {
                    self.gateway_isolated().await?;
                    admission::fresh(&self.client, object).await?;
                }
            } else {
                admission::ensure(&self.client, object).await?;
            }
        }
        Ok(())
    }

    async fn isolated(&self) -> Result<(), TargetError> {
        for policy in [&self.installation.isolation, &self.candidate.isolation] {
            admission::only_policy(&self.client, policy).await?;
        }
        Ok(())
    }

    /// Runs a new installation check for this candidate. This is a report for the
    /// gateway host, never an authorization token for a later release. The application
    /// probes and publication still have to pass when promoting.
    pub async fn check_host(&self) -> HostState {
        let check = async {
            let before = self.ready().await?;
            self.direct_reach(&before).await?;
            if before != self.ready().await? {
                return Err(waiting(
                    "private deployment changed during the network check",
                ));
            }
            Ok(())
        };
        match check.await{
            Ok(())=>HostState{
                serving:Some(self.gateway_digest.clone()),
                private_network:true,healthy:true,..Default::default()
            },
            Err(error)=>HostState{
                waiting:Some(Waiting{cause:error.to_string(), remedy:"Check the private namespaces, gateway conditions, pod readiness and isolation Job before retrying.".into()}),
                ..Default::default()
            },
        }
    }

    fn accepts(&self, route: &AppRoute) -> bool {
        route.app == self.app
            && route.resource.as_ref() == Some(&self.resource)
            && route.target == self.target
            && route.host == self.candidate.host
            && matches!(&route.upstream,AppUpstream::Service(name) if name==&self.candidate.upstream)
            && route.access.default != DefaultAccess::Public
            && route.access.public_routes.is_empty()
            && route.check_paths.contains(&self.candidate.health)
    }

    /// Rechecks the installed release, performs new direct-reach and gateway probes,
    /// then lets the policy publisher check the approval and switch the upstream.
    /// The probe provider must already have the staged digest and Service registered.
    /// A proposal is never success. Only the publisher can authorize a policy change.
    ///
    /// # Errors
    /// No provider, an invalid binding, a failed health or admission check, or a
    /// publisher error. A caller must treat only `Published::Accepted` as a switch.
    pub async fn promote(
        &self,
        route: &AppRoute,
        approval: &str,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        if approval.trim().is_empty() {
            return Err(invalid("missing private approval identifier"));
        }
        self.promote_reviewed(route, Some(approval), probes, publishers)
            .await
    }

    // Only the release-bound publisher can confirm that no wider rights
    // require a new question. Never synthesize an approval identifier.
    async fn promote_reviewed(
        &self,
        route: &AppRoute,
        approval: Option<&str>,
        probes: &AppProbes,
        publishers: &GatewayApps,
    ) -> Result<Published, TargetError> {
        let publisher = publishers
            .get()
            .map_err(|_| TargetError::unsupported("private gateway policies"))?;
        self.verify_reviewed(route, probes).await?;
        publisher
            .publish(route, approval)
            .await
            .map_err(|_| waiting("private policy publication failed"))
    }

    async fn verify_reviewed(
        &self,
        route: &AppRoute,
        probes: &AppProbes,
    ) -> Result<(), TargetError> {
        if !self.accepts(route) {
            return Err(invalid(
                "private route is unapproved, public or not bound to the staged release",
            ));
        }
        let probe = probes
            .get()
            .map_err(|_| TargetError::unsupported("private app probes"))?;
        let before = self.ready().await?;
        self.direct_reach(&before).await?;
        for signed_in in [true, false] {
            let call = ProbeCall {
                app: self.app.clone(),
                version: self.candidate.release.clone(),
                path: self.candidate.health.clone(),
                method: ProbeMethod::Get,
                signed_in,
            };
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(60), probe.call(&call))
                    .await
                    .map_err(|_| waiting("gateway test order expired"))?
                    .map_err(|_| waiting("gateway test order failed"))?;
            let accepted = if signed_in {
                (200..300).contains(&result.status)
            } else {
                matches!(result.status, 401 | 403)
            };
            if !accepted
                || result.milliseconds > 60_000
                || !ever_one_deploy_api::workload::valid_digest(&format!(
                    "sha256:{}",
                    result.body_sha256
                ))
            {
                return Err(invalid(
                    "gateway failed authenticated or anonymous verification",
                ));
            }
        }
        if self.ready().await? != before {
            return Err(waiting(
                "the gateway or release changed during verification",
            ));
        }
        Ok(())
    }
}
