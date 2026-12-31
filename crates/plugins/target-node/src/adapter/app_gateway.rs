//! Deployment of one private app on its workspace's node.
//!
//! The caller holds the signed release, exclusive target/host and workload leases,
//! rights approval, and a reservation for an unpublished app. The node has one
//! inner upstream per host. Never roll a different release over that upstream.
//!
//! The controller supplies an attached Linux agent with the edge account and
//! group, its gateway image and public pin. Install the domains provider and
//! scope store on [`NodeTarget`]. Reserve the home and app as separate subjects
//! with verified TLS hosts and dedicate the app network to gated processes.
//! A previously published policy must be withdrawn before reusing a vacant host.
//!
//! Use [`NodeTarget::private_app`] on this target, [`PrivatePlan::stage`] under
//! the lease, and [`PrivatePlan::check_host`] while the agent reconciles. Bind the
//! probe provider to this signed release and its readiness path. Only an accepted
//! [`PrivatePlan::promote`] publishes the app. A failed stage may leave the closed
//! route and containers in place for the same operation to retry. Do not retry
//! through the ordinary workload path. Pool placement and rolling replacement
//! need a separate version-specific upstream and are unsupported here.

mod admission;
mod signed;
pub use signed::SignedNode;
#[cfg(test)]
mod tests;

use super::{
    AgentLink, IdempotencyKey, NodeObserved, NodeState, NodeTarget, Subject, TargetError,
    TargetKind, TargetRow, Workload, WorkloadTarget, read_key,
};
use crate::{compile, edge};
use ever_one_app_gateway_api::{
    AppProbes, AppRef, AppRoute, AppUpstream, DefaultAccess, GatewayApps, GatewayWish, HostState,
    ProbeCall, ProbeMethod, Published, Waiting,
};
use ever_one_deploy_api::workload::{canonical_json, sha256, valid_digest};
use ever_one_edge_api::{EdgeNames, EdgeState};
use ever_one_node_proto::command::EDGE_APPLY;
use ever_one_node_proto::gateway::{
    APP_GATEWAY_APPLY, APP_GATEWAY_LOOK, GatewayApplied, GatewayApply, GatewayCheck,
    GatewayInspection, GatewayPlacement,
};
use serde_json::json;
use std::time::Duration;

fn invalid(message: &str) -> TargetError {
    TargetError::Invalid(message.to_owned())
}
fn waiting(message: &str) -> TargetError {
    TargetError::Transient(message.to_owned())
}

/// One verified, approved installation joined to the control plane's placements.
/// These fields come from the trusted release controller, never app variables.
pub struct PrivateRelease<'a> {
    /// Operator-approved, enabled gateway on a customer node.
    pub wish: &'a GatewayWish,
    /// The full image, identity and public pin for this gateway.
    pub gateway: &'a GatewayApply,
    /// The dedicated resource that owns the gateway's verified `home` domain.
    pub home: &'a Subject,
    /// The workload resource owning the other verified domain.
    pub subject: &'a Subject,
    /// App and logical environment in its policy.
    pub app: &'a AppRef,
    /// One pinned HTTP process, one app route and a readiness path.
    pub workload: &'a Workload,
    /// SHA-256 digest of the signed release envelope.
    pub version: &'a str,
}

/// A checked request bound to this agent link, image and pair of edge scopes.
pub struct PrivatePlan {
    adapter: NodeTarget,
    target: TargetRow,
    link: AgentLink,
    app: AppRef,
    names: EdgeNames,
    scopes: [admission::Scope; 2],
    check: GatewayCheck,
    state: NodeState,
    version: String,
    path: String,
    port: u16,
    operation: String,
}

impl NodeTarget {
    /// Checks the domain and agent readbacks without sending a mutation.
    ///
    /// # Errors
    /// Unavailable providers, an unsupported node, conflicting scope or a request
    /// which cannot be expressed as a gateway-only route.
    pub async fn private_app(
        &self,
        target: &TargetRow,
        release: PrivateRelease<'_>,
    ) -> Result<PrivatePlan, TargetError> {
        admission::placement(target, &release)?;
        let (scopes, path, port) = admission::routes(&release)?;
        let holds = compile::NodeVolumes::of(&WorkloadTarget::capabilities(self, target), false);
        let mut state = Self::scoped(release.subject, release.workload, None, holds)?;
        // The envelope is the release identity. This path does not resolve secrets
        // using an app-supplied id or start an unversioned process.
        release.version.clone_into(&mut state.processes[0].release);
        let names = self
            .names
            .clone()
            .ok_or_else(|| TargetError::unsupported("verified private domains"))?;
        let link = self.link(target).await?;
        let check = GatewayCheck {
            gateway: release.gateway.clone(),
            network: state.processes[0].network.clone(),
            routes: [
                scopes[0].state(&names).await?.0,
                scopes[1].state(&names).await?.0,
            ],
        };
        let operation = sha256(&canonical_json(&json!([
            target.id,
            release.app,
            check,
            state.processes
        ])));
        let plan = PrivatePlan {
            adapter: self.clone(),
            target: target.clone(),
            link,
            app: release.app.clone(),
            names,
            scopes,
            check,
            state,
            version: release.version.to_owned(),
            path,
            port,
            operation,
        };
        plan.inspect().await?;
        plan.existing().await?;
        Ok(plan)
    }
}

impl PrivatePlan {
    fn key(&self, task: &str) -> IdempotencyKey {
        IdempotencyKey::derived(&format!("private-node:{}:{task}", self.operation))
    }

    async fn routes(&self) -> Result<[EdgeState; 2], TargetError> {
        let (home, front) = self.scopes[0].state(&self.names).await?;
        let (app, back) = self.scopes[1].state(&self.names).await?;
        if [home, app] != self.check.routes {
            return Err(invalid("the approved gateway routes changed"));
        }
        Ok([front, back])
    }

    async fn inspect(&self) -> Result<GatewayInspection, TargetError> {
        let response = self
            .link
            .call(
                APP_GATEWAY_LOOK,
                json!({"check":self.check}),
                read_key("gateway"),
            )
            .await?;
        let answer: GatewayInspection = serde_json::from_value(response).map_err(|_| {
            TargetError::unsupported("agent cannot verify the private gateway scopes")
        })?;
        if !answer.status.private_network
            || answer.gateway == GatewayPlacement::Conflict
            || answer.routes.contains(&GatewayPlacement::Conflict)
            || answer.status.serving.as_ref().is_some_and(|s| {
                s.generation == 0
                    || s.digest != self.check.gateway.digest
                    || answer.gateway != GatewayPlacement::Bound
            })
        {
            return Err(invalid(
                "private gateway conflict, unverified route or network bypass",
            ));
        }
        Ok(answer)
    }

    async fn existing(&self) -> Result<NodeObserved, TargetError> {
        let home = self
            .adapter
            .node_observed(&self.link, &self.scopes[0].subject)
            .await?;
        let node = self
            .adapter
            .node_observed(&self.link, &self.scopes[1].subject)
            .await?;
        if !home.desired.is_empty()
            || !home.containers.is_empty()
            || !home.volumes.is_empty()
            || !home.inline_volumes.is_empty()
            || !node.volumes.is_empty()
            || !node.inline_volumes.is_empty()
            || (node.desired != self.state.processes
                && (!node.desired.is_empty() || !node.containers.is_empty()))
        {
            return Err(invalid(
                "occupied scope or different release on a private node",
            ));
        }
        Ok(node)
    }

    async fn install_gateway(&self, before: &GatewayInspection) -> Result<u64, TargetError> {
        if let Some(serving) = &before.status.serving {
            return Ok(serving.generation);
        }
        let (value, _) = self
            .adapter
            .send_command(
                &self.link,
                APP_GATEWAY_APPLY,
                json!(self.check.gateway),
                &self.key("gateway"),
            )
            .await?;
        let applied: GatewayApplied = serde_json::from_value(value)
            .map_err(|_| waiting("missing gateway installation receipt"))?;
        if applied.generation == 0
            || applied.serving != self.check.gateway.digest
            || applied.warning.is_some()
            || !applied.private_network
        {
            return Err(waiting(
                "the gateway did not confirm a private installation",
            ));
        }
        Ok(applied.generation)
    }

    async fn install_route(
        &self,
        index: usize,
        state: &EdgeState,
        placement: GatewayPlacement,
    ) -> Result<(), TargetError> {
        let scope = &self.check.routes[index].scope;
        let route = &self.scopes[index];
        let owner = &route.subject;
        // A bound scope can still be missing from the control plane after a
        // lost receipt. Only record an actual generation acknowledged by the
        // node. Re-send the same route when recovering that receipt.
        let record = if let Some(scopes) = &self.adapter.scopes {
            let stored = scopes
                .sent(&self.target.id, scope)
                .await
                .map_err(|_| waiting("cannot read the private edge scope"))?;
            stored.is_none_or(|sent| {
                let mut expected = crate::scopes::kept(state);
                expected.generation = sent.state.generation;
                sent.subject != *owner || sent.state != expected
            })
        } else {
            false
        };
        if placement == GatewayPlacement::Vacant || record {
            let key = self.key(&format!("edge:{index}:{}", state.generation));
            let payload = json!({"scope":scope,"state":state});
            let (answer, _) = self
                .adapter
                .send_command(&self.link, EDGE_APPLY, payload, &key)
                .await?;
            if answer["generation"].as_u64() != Some(state.generation) {
                return Err(waiting("the edge did not acknowledge the private route"));
            }
            if let Some(scopes) = &self.adapter.scopes {
                let spec = &route.workload.routes[0];
                let declared = [(spec.name.clone(), spec.hosts.clone())]
                    .into_iter()
                    .collect();
                if !scopes
                    .record(&self.target.id, scope, owner, &declared, state)
                    .await
                    .map_err(|_| waiting("cannot record the private edge scope"))?
                {
                    return Err(waiting("the private edge changed during installation"));
                }
            }
        }
        let serving = edge::serving(
            owner,
            &route.workload,
            state,
            &self.target,
            self.adapter.relay_name.as_deref(),
        );
        self.names
            .serving(&serving)
            .await
            .map_err(|_| waiting("cannot record private DNS ownership"))
    }

    /// Establishes the gateway and both TLS routes before starting the process.
    /// A retry only fills missing pieces. It cannot replace another release.
    ///
    /// # Errors
    /// An incompatible or missing agent, conflict or incomplete installation.
    pub async fn stage(&self) -> Result<(), TargetError> {
        let states = self.routes().await?;
        self.existing().await?;
        let before = self.inspect().await?;
        // A fresh node starts its proxy with its first nonempty edge scope.
        // Bootstrap with the gateway-only home, which has no app upstream and
        // answers 503 until the first generation takes the front socket.
        self.install_route(0, &states[0], before.routes[0]).await?;
        let front = self.inspect().await?;
        if front.routes[0] != GatewayPlacement::Bound {
            return Err(waiting("the gateway home is not bound to the edge"));
        }
        let generation = self.install_gateway(&front).await?;
        let installed = self.inspect().await?;
        if installed.status.serving.as_ref().map(|s| s.generation) != Some(generation) {
            return Err(waiting("the approved gateway is not serving"));
        }
        self.install_route(1, &states[1], installed.routes[1])
            .await?;
        let bound = self.inspect().await?;
        if bound.status.serving != installed.status.serving
            || bound.routes != [GatewayPlacement::Bound; 2]
        {
            return Err(waiting("the gateway has not taken both private routes"));
        }
        if self.existing().await?.desired.is_empty() {
            let mut state = self.state.clone();
            state.keep_images = self
                .adapter
                .keep_images(&self.scopes[1].subject, &state)
                .await;
            self.adapter
                .send(&self.link, &state, &self.key("workload"))
                .await?;
        }
        if self.existing().await?.desired != self.state.processes {
            return Err(waiting(
                "the agent has not installed the exact private release",
            ));
        }
        Ok(())
    }

    async fn ready(&self) -> Result<(GatewayInspection, NodeObserved), TargetError> {
        self.routes().await?;
        let node = self.existing().await?;
        let p = &self.state.processes[0];
        let answer = self.inspect().await?;
        if !answer.ready
            || answer.status.serving.is_none()
            || answer.routes != [GatewayPlacement::Bound; 2]
            || !answer.status.networks.contains(&p.network)
            || node.containers.len() != p.replicas as usize
            || !(0..p.replicas).all(|replica| {
                node.containers.iter().any(|c| {
                    c.replica == replica
                        && c.key == p.key()
                        && c.environment == p.environment
                        && c.state == "running"
                        && c.ready == Some(true)
                        && !c.draining
                        && c.image == p.image
                        && c.release == p.release
                        && c.spec_hash == p.spec_hash
                        && c.template == p.template
                })
            })
        {
            return Err(waiting(
                "the exact private routes, networks and replicas must be ready",
            ));
        }
        Ok((answer, node))
    }

    /// Fresh host and upstream evidence. Does not authorize policy publication.
    pub async fn check_host(&self) -> HostState {
        match self.ready().await {
            Ok(_)=>HostState {serving:self.check.gateway.image_digest().map(str::to_owned),healthy:true,private_network:true,..HostState::default()},
            Err(error)=>HostState {waiting:Some(Waiting {
                cause:error.to_string(), remedy:"Check the linked agent, verified domains, gateway and private process readiness.".into()
            }),..HostState::default()},
        }
    }

    /// Recheck live state around the signed and anonymous gateway tests. The
    /// publisher still checks the rights approval. Only `Accepted` means live.
    ///
    /// # Errors
    /// Missing providers or approval, an invalid binding, failed probes or drift.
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
        if route.app != self.app
            || route.target != self.target.id
            || route.resource.as_ref() != Some(&self.scopes[1].subject.resource)
            || route.upstream != AppUpstream::Port(self.port)
            || route.host != self.scopes[1].host()
            || route.access.default == DefaultAccess::Public
            || !route.access.public_routes.is_empty()
            || !route.check_paths.contains(&self.path)
        {
            return Err(invalid(
                "the private policy is not bound to the approved release",
            ));
        }
        let probe = probes
            .get()
            .map_err(|_| TargetError::unsupported("private app probes"))?;
        let before = self.ready().await?;
        for signed_in in [true, false] {
            let call = ProbeCall {
                app: self.app.clone(),
                version: self.version.clone(),
                path: self.path.clone(),
                method: ProbeMethod::Get,
                signed_in,
            };
            let result = tokio::time::timeout(Duration::from_secs(60), probe.call(&call))
                .await
                .map_err(|_| waiting("the gateway test order expired"))?
                .map_err(|_| waiting("the gateway test order failed"))?;
            let accepted = if signed_in {
                (200..300).contains(&result.status)
            } else {
                matches!(result.status, 401 | 403)
            };
            if !accepted
                || result.milliseconds > 60_000
                || !valid_digest(&format!("sha256:{}", result.body_sha256))
            {
                return Err(invalid(
                    "the gateway failed authenticated or anonymous verification",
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
