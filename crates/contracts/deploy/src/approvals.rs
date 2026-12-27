//! Action approvals (spec 044 / H23 decision 20): the second approvals slot, for what is not a
//! deployment (H20 rollout waves and bulk deletes, H15 restores into a protected environment,
//! environment and resource deletes). Deployments keep [`crate::pipeline::DeployApprovals`].
//!
//! A caller asks [`ActionApprovals::require`] before it acts. The answer is [`ActionDecision`]:
//! go ahead, refused (a freeze, a rejection), or wait for request `apr_…`, which people decide
//! through the `approvals` plugin. A caller that cannot wait (a REST delete) answers the
//! request's id and the person asks again once it is approved; the same subject, action and plan
//! then finds the approved request and goes ahead, once. A durable program passes its id
//! ([`ActionQuery::program`]) and is woken (`wake`) when the request is decided or expires, then
//! asks again with the request's id ([`ActionQuery::request`]).
//!
//! Empty (no `approvals` plugin), everything is allowed: today's behaviour.

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::Serialize;

/// The signal a durable program waiting on a request receives when it is decided or expires.
pub const WAKE: &str = "wake";

/// What an action approval is asked about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionQuery {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// The environment the action changes (`env_<ULID>`): its rule decides.
    pub environment: String,
    /// The action, one a rule may apply to: `delete`, `rollout-wave`, `bulk-delete`, `restore`
    /// (also `deploy`, `promote`, `rollback` for a caller outside the deployment pipeline).
    pub action: String,
    /// What it acts on, as `<kind>:<id>` (`resource:res_…`, `environment:env_…`).
    pub subject: String,
    /// A hash of exactly what will be done. A request for another plan of the same subject and
    /// action is void, so an approval never covers something nobody saw.
    pub plan_hash: Option<String>,
    /// Who asks (never one of the approvers of their own request). `None`: the platform.
    pub actor: Option<AccountId>,
    /// Why, shown to the approvers.
    pub reason: Option<String>,
    /// The durable program to wake when the request is decided or expires.
    pub program: Option<String>,
    /// The request a woken program asks about again: its outcome, not a new request.
    pub request: Option<String>,
}

impl ActionQuery {
    /// A query for `action` on `subject` in `environment`, with nothing else set.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        environment: impl Into<String>,
        action: impl Into<String>,
        subject: impl Into<String>,
    ) -> Self {
        Self {
            workspace,
            environment: environment.into(),
            action: action.into(),
            subject: subject.into(),
            plan_hash: None,
            actor: None,
            reason: None,
            program: None,
            request: None,
        }
    }
}

/// The answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ActionDecision {
    /// Go ahead.
    Allow,
    /// Refused: a freeze, a rejection, an expired request. Shown to whoever asked.
    Deny {
        /// Why.
        reason: String,
    },
    /// Waiting for people: ask again once it is decided.
    Pending {
        /// `apr_<ULID>`.
        request_id: String,
    },
}

/// What H23 provides behind [`ActionApprovals`].
#[async_trait]
pub trait ActionPolicy: Send + Sync {
    /// Whether `query`'s action may go ahead now.
    ///
    /// # Errors
    /// Storage failures.
    async fn require(&self, query: &ActionQuery) -> Result<ActionDecision, OneError>;
}

/// The action approvals slot. Empty, everything is allowed.
#[derive(Clone, Default)]
pub struct ActionApprovals {
    inner: ever_one_core::BoundSlot<dyn ActionPolicy>,
}

ever_one_core::single_provider_slot!(ActionApprovals, inner, dyn ActionPolicy);

impl std::fmt::Debug for ActionApprovals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionApprovals").finish_non_exhaustive()
    }
}

impl ActionApprovals {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs the policy.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, policy: Arc<dyn ActionPolicy>) -> Result<(), ever_one_core::OneError> {
        self.inner.install(policy)
    }

    /// See [`ActionPolicy::require`]; [`ActionDecision::Allow`] without a policy.
    ///
    /// # Errors
    /// The policy's.
    pub async fn require(&self, query: &ActionQuery) -> Result<ActionDecision, OneError> {
        let policy = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match policy {
            Some(p) => p.require(query).await,
            None => Ok(ActionDecision::Allow),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ActionApprovals, ActionDecision, ActionQuery};

    #[tokio::test]
    async fn an_empty_slot_allows() {
        let q = ActionQuery::new(
            ever_one_core::WorkspaceId::new(),
            "env_x",
            "delete",
            "resource:res_x",
        );
        assert_eq!(
            ActionApprovals::new().require(&q).await.unwrap(),
            ActionDecision::Allow
        );
    }
}
