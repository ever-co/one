//! `deployments.teardown` (spec 033 / H12): removes a resource's workload from the target it
//! runs on, for the `previews` plugin before it removes a preview's instances.
//!
//! ```text
//! resolve → destroy → done
//! ```
//!
//! - **resolve** finds where the resource runs: the target its last live release went live on,
//!   else the target its placement names. A resource that runs nowhere ends at once.
//! - **destroy** asks that target to remove the subject under the step's idempotency key. An
//!   unreachable target is waited for, a transient refusal retried, any other refusal fails the
//!   program with the target's words.
//!
//! It shares the group `resource-lifecycle` with `deployments.rollout`, so it queues behind a
//! running rollout of the resource and never interrupts one.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::WorkspaceId;
use ever_one_deploy_api::workload_target::{IdempotencyKey, Subject, TargetCx};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::rollout::{Refusal, RolloutPorts, UNREACHABLE_POLL, refusal};

/// What a teardown remembers between steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeardownState {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The resource.
    pub resource: String,
    /// The target it runs on, once resolved.
    #[serde(default)]
    pub target: Option<String>,
    /// Its subject there.
    #[serde(default)]
    pub subject: Option<Subject>,
}

impl TeardownState {
    /// A teardown of `resource` in `workspace`.
    #[must_use]
    pub fn new(workspace: WorkspaceId, resource: &str) -> Self {
        Self {
            workspace,
            resource: resource.to_owned(),
            target: None,
            subject: None,
        }
    }
}

/// The program.
#[derive(Clone)]
pub struct Teardown {
    ports: Arc<dyn RolloutPorts>,
}

impl std::fmt::Debug for Teardown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Teardown").finish_non_exhaustive()
    }
}

impl Teardown {
    /// The program over `ports`.
    #[must_use]
    pub fn new(ports: Arc<dyn RolloutPorts>) -> Self {
        Self { ports }
    }

    async fn resolve(&self, state: &mut TeardownState) -> StepResult {
        let Some(resource) = self
            .ports
            .resource(&state.resource)
            .await?
            .filter(|r| r.workspace == state.workspace)
        else {
            return Ok(Flow::next("done"));
        };
        let live = self
            .ports
            .live(&resource.id)
            .await?
            .map(|(_, target)| target);
        let Some(target) = live.or_else(|| resource.target.clone()) else {
            return Ok(Flow::next("done"));
        };
        state.subject = Some(resource.subject());
        state.target = Some(target);
        Ok(Flow::next("destroy"))
    }

    async fn destroy(&self, cx: &StepCx<'_>, state: &TeardownState) -> StepResult {
        let (Some(target), Some(subject)) = (&state.target, &state.subject) else {
            return Ok(Flow::next("done"));
        };
        // A target that is gone has nothing left to remove.
        let Some((row, adapter)) = self.ports.target(target).await? else {
            return Ok(Flow::next("done"));
        };
        let key = IdempotencyKey::derived(&cx.idempotency_key());
        match adapter
            .destroy(&TargetCx::new(), &row, subject, key)
            .await
            .map_err(refusal)
        {
            Ok(()) => Ok(Flow::next("done")),
            Err(Refusal::Wait) => Ok(Flow::sleep(cx.now(), UNREACHABLE_POLL)),
            Err(Refusal::Retry(why)) => Err(StepError::transient(why)),
            Err(Refusal::Never(why)) => Ok(Flow::fail(why)),
        }
    }
}

#[async_trait]
impl Program for Teardown {
    const KIND: &'static str = "deployments.teardown";
    type State = TeardownState;

    fn spec(&self) -> Spec {
        Spec {
            start: "resolve",
            group: Some("resource-lifecycle"),
            on_conflict: OnConflict::Queue,
            // This bounds a teardown whose target never comes back.
            hard_deadline: Some(Duration::from_hours(24)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut TeardownState) -> StepResult {
        match cx.label() {
            "resolve" => self.resolve(state).await,
            "destroy" => self.destroy(cx, state).await,
            "done" => Flow::done(&json!({
                "resource": state.resource,
                "target": state.target,
            })),
            other => Err(StepError::permanent(format!(
                "deployments.teardown has no step `{other}`"
            ))),
        }
    }
}
