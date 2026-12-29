//! Observe before every effect. The program transaction includes both the
//! database change and the next step. A crash before commit can only repeat
//! an idempotent host action. Waiting never tears down a serving node.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use ever_one_app_gateway_api::{Form, GatewayHost, HostState, HostStep, Waiting};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::{
    ClaimState, Installer, NodeReceipt, Request, keys,
    store::{self, Binding},
};

/// The grouped, durable installation and repair program.
pub const KIND: &str = "app-gateway.install";

/// Public program data. No claim, key material, link or untrusted provider
/// diagnostic can enter the state, even in a failure.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub(super) request: Request,
    /// A fixed, actionable explanation while the program is parked.
    pub waiting: Option<Waiting>,
}

impl State {
    pub(super) const fn new(request: Request) -> Self {
        Self {
            request,
            waiting: None,
        }
    }

    async fn park(&mut self, cx: &mut StepCx<'_>, why: Wait) -> StepResult {
        let (cause, remedy) = why.text();
        self.waiting = Some(Waiting {
            cause: cause.into(),
            remedy: remedy.into(),
        });
        store::record_wait(cx.tx().await?, &self.request, self.waiting.as_ref()).await?;
        Ok(Flow::sleep(cx.now(), Duration::from_secs(30)))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Wait {
    Configuration,
    Access,
    Binding,
    Host,
    Plan,
    Resources,
    Start,
    Health,
    Private,
    Receipt,
    Drift,
    ClaimProof,
    Policy,
    Claim,
    Recovery,
}
impl Wait {
    pub(super) const fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::Configuration => (
                "node_installer_missing",
                "Connect the registered node and its authenticated proof provider.",
            ),
            Self::Access => (
                "install_access_required",
                "Restore workspace install permission and verify the approved plan.",
            ),
            Self::Binding => (
                "installation_binding_changed",
                "Inspect the installation, workspace pin and active target.",
            ),
            Self::Host => (
                "node_host_missing",
                "Register the node gateway host for this workspace.",
            ),
            Self::Plan => (
                "node_plan_refused",
                "Review the node plan and the registered target settings.",
            ),
            Self::Resources => (
                "node_resources_waiting",
                "Check directories, networks and storage on the node.",
            ),
            Self::Start => (
                "node_start_waiting",
                "Check the approved image and the serving generation.",
            ),
            Self::Health => (
                "node_not_healthy",
                "Restore the installed gateway and its health checks.",
            ),
            Self::Private => (
                "node_not_private",
                "Verify that only the gateway reaches private apps.",
            ),
            Self::Receipt => (
                "node_receipt_missing",
                "Restore the authenticated agent connection and its pin readback.",
            ),
            Self::Drift => (
                "node_pin_changed",
                "Verify ownership, the installation pin and the original control key.",
            ),
            Self::ClaimProof => (
                "claim_receipt_missing",
                "Restore the gateway's local administrator status readback.",
            ),
            Self::Policy => (
                "policy_not_confirmed",
                "Check the signed control link and the installed policy version.",
            ),
            Self::Claim => (
                "administrator_claim_required",
                "Open the one-time setup link on the gateway home.",
            ),
            Self::Recovery => (
                "local_recovery_required",
                "Use administrator recovery on the node. Repair cannot reset a claim.",
            ),
        }
    }
}

/// A missing installer can never turn an old queued action into a success.
#[derive(Clone)]
pub struct Install(Option<Installer>);
impl Install {
    /// Use the same dependencies as the interactive start and claim actions.
    #[must_use]
    pub const fn new(installer: Option<Installer>) -> Self {
        Self(installer)
    }
}

#[async_trait]
impl Program for Install {
    const KIND: &'static str = KIND;
    type State = State;
    fn spec(&self) -> Spec {
        Spec {
            start: "plan",
            group: Some(KIND),
            on_conflict: OnConflict::Refuse,
            ..Spec::DEFAULT
        }
    }
    async fn step(&self, cx: &mut StepCx<'_>, state: &mut State) -> StepResult {
        state.waiting = None;
        let request = &state.request;
        if cx.workspace() != Some(request.workspace)
            || cx.subject() != Some(request.gateway.as_str())
            || !request.valid()
        {
            return Err(StepError::permanent("installation scope mismatch"));
        }
        let Some(installer) = &self.0 else {
            return state.park(cx, Wait::Configuration).await;
        };
        if installer.authorize(request).await.is_err() {
            return state.park(cx, Wait::Access).await;
        }
        let Some(binding) = store::binding(cx.pool(), request).await? else {
            return state.park(cx, Wait::Binding).await;
        };
        let Some(host) = installer.host() else {
            return state.park(cx, Wait::Host).await;
        };
        let next = installer.advance(cx, &binding, host.as_ref()).await?;
        match next {
            Ok(flow) => {
                store::record_wait(cx.tx().await?, request, None).await?;
                Ok(flow)
            }
            Err(why) => state.park(cx, why).await,
        }
    }
}

impl Installer {
    pub(super) fn host(&self) -> Option<Arc<dyn GatewayHost>> {
        self.hosts
            .get("node")
            .filter(|h| h.kind() == "node" && h.forms().contains(&Form::Server))
    }

    async fn advance(
        &self,
        cx: &mut StepCx<'_>,
        binding: &Binding,
        host: &dyn GatewayHost,
    ) -> Result<Result<Flow, Wait>, StepError> {
        let wish = &binding.wish;
        let next = match cx.label() {
            "plan" => {
                if host.plan(wish).await.is_err() {
                    return Ok(Err(Wait::Plan));
                }
                Flow::next("resources")
            }
            "resources" | "start" => {
                let resources = cx.label() == "resources";
                let Ok(current) = host.look(wish.workspace, &wish.gateway).await else {
                    return Ok(Err(Wait::Host));
                };
                if current.waiting.is_some() {
                    return Ok(Err(if resources {
                        Wait::Resources
                    } else {
                        Wait::Start
                    }));
                }
                if current.serving.as_ref().is_some_and(|s| s != &wish.digest) {
                    return Ok(Err(Wait::Drift));
                }
                if current.serving.is_none() {
                    let (step, why) = if resources {
                        (HostStep::Resources, Wait::Resources)
                    } else {
                        (HostStep::Start, Wait::Start)
                    };
                    let Ok(after) = host.apply(wish, step).await else {
                        return Ok(Err(why));
                    };
                    if after.waiting.is_some()
                        || (!resources && after.serving.as_ref() != Some(&wish.digest))
                    {
                        return Ok(Err(why));
                    }
                }
                Flow::next(if resources { "start" } else { "pin" })
            }
            "pin" => {
                let receipt = match self.inspect(host, binding).await {
                    Ok(receipt) => receipt,
                    Err(why) => return Ok(Err(why)),
                };
                if binding.control.is_none() {
                    if !matches!(receipt.claim, ClaimState::Unclaimed) {
                        return Ok(Err(Wait::Drift));
                    }
                    if !store::pin(cx.tx().await?, binding, receipt.control).await? {
                        return Ok(Err(Wait::Drift));
                    }
                }
                Flow::next("policy")
            }
            "policy" => {
                if binding.control.is_none() {
                    return Ok(Err(Wait::Receipt));
                }
                if let Err(why) = self.inspect(host, binding).await {
                    return Ok(Err(why));
                }
                if binding.initial.is_none()
                    && let Err(why) = self.initial_policy(cx, binding).await?
                {
                    return Ok(Err(why));
                }
                Flow::next("claim")
            }
            "claim" | "check" => {
                let receipt = match self.inspect(host, binding).await {
                    Ok(receipt) => receipt,
                    Err(why) => return Ok(Err(why)),
                };
                if binding.control.is_none() || !binding.confirmed {
                    return Ok(Err(Wait::Policy));
                }
                if receipt.claim != ClaimState::Claimed {
                    return Ok(Err(if binding.installed {
                        Wait::Recovery
                    } else {
                        Wait::Claim
                    }));
                }
                if cx.label() == "claim" {
                    return Ok(Ok(Flow::next("check")));
                }
                store::finish(cx.tx().await?, binding).await?;
                Flow::done(&serde_json::json!({"gateway":wish.gateway,"installed":true}))?
            }
            _ => return Err(StepError::permanent("unknown installation step")),
        };
        Ok(Ok(next))
    }

    pub(super) async fn inspect(
        &self,
        host: &dyn GatewayHost,
        binding: &Binding,
    ) -> Result<NodeReceipt, Wait> {
        let wish = &binding.wish;
        let HostState {
            serving,
            healthy,
            private_network,
            waiting,
            ..
        } = host
            .look(wish.workspace, &wish.gateway)
            .await
            .map_err(|_| Wait::Host)?;
        if waiting.is_some() || !healthy || serving.as_ref() != Some(&wish.digest) {
            return Err(Wait::Health);
        }
        if !private_network {
            return Err(Wait::Private);
        }
        let receipt = self
            .proofs
            .observe(wish, &binding.owner)
            .await
            .map_err(|_| Wait::Receipt)?
            .ok_or(Wait::Receipt)?;
        if receipt.wish != *wish
            || receipt.owner != binding.owner
            || receipt.generation == 0
            || binding.control.is_some_and(|key| key != receipt.control)
            || wish.policy_key == receipt.control.jwk(&receipt.control.thumbprint())
        {
            return Err(Wait::Drift);
        }
        if receipt.claim == ClaimState::Unavailable {
            return Err(Wait::ClaimProof);
        }
        Ok(receipt)
    }

    async fn initial_policy(
        &self,
        cx: &mut StepCx<'_>,
        binding: &Binding,
    ) -> Result<Result<(), Wait>, StepError> {
        let wish = &binding.wish;
        let backend = keys::backend(&self.backends)
            .map_err(|_| StepError::transient("workspace key backend unavailable"))?;
        let Some(ready) = self
            .read_key(cx.pool(), backend.as_ref(), wish.workspace)
            .await?
        else {
            return Ok(Err(Wait::Binding));
        };
        if ready.signer.public().jwk(&ready.key.kid) != wish.policy_key {
            return Ok(Err(Wait::Binding));
        }
        let now = cx.now();
        let conn = cx.tx().await?;
        if !store::lock_signer(conn, binding, &ready.key.kid).await? {
            return Ok(Err(Wait::Binding));
        }
        let signing = keys::Signing::new(backend.as_ref(), Some(ready));
        let policy = crate::publish::sign_next(conn, &signing, &wish.gateway, &binding.owner, now)
            .await
            .map_err(|_| StepError::transient("initial policy could not be signed"))?;
        if policy.version != 1 {
            return Err(StepError::permanent("unexpected initial policy version"));
        }
        store::note_initial(conn, &wish.gateway).await?;
        Ok(Ok(()))
    }

    async fn read_key(
        &self,
        pool: &PgPool,
        backend: &dyn ever_one_secrets_api::SecretsBackend,
        workspace: ever_one_core::WorkspaceId,
    ) -> Result<Option<keys::Ready>, StepError> {
        self.keys
            .ready(&mut *pool.acquire().await?, backend, workspace)
            .await
            .map_err(|_| StepError::transient("workspace policy key unavailable"))
    }
}
