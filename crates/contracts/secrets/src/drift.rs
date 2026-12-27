//! Which running resources read a value (spec 035 / H14).
//!
//! A value that changes in place (a database role's rotated password, its URL) reaches the
//! resources that read it only when their replicas start again: a reference without a version
//! (a database's outputs) is read just in time, so the replicas that run hold the
//! value they started with. [`ConfigDrift::changed_by`] answers which resources those are, by
//! their releases' references, and which read the value pinned to a version, which no restart
//! moves, and which run on a `GitOps` target, whose store delivers it on its own refresh. The
//! `secrets` plugin fills the slot; its caller (the `databases` plugin's rotation) replaces the
//! first's replicas and stops at the others, naming them.

use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload::SecretAddress;

/// The resources a stored value reaches, by id (`res_…`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriftedBy {
    /// Running resources whose release reads the value through a reference without a version:
    /// their replicas hold the value they started with, and replacing them gives them the stored
    /// one.
    pub changed: Vec<String>,
    /// Resources whose reference to the value is pinned to a version: no deploy gives them
    /// another, and they lose theirs when its version goes.
    pub pinned: Vec<String>,
    /// Running resources on a `GitOps` target that read the value: they take it through their
    /// cluster's store on its own refresh, which no restart from here hastens, so a person
    /// confirms they have it.
    pub manual: Vec<String>,
}

/// What fills [`ConfigDrift`].
#[async_trait]
pub trait DriftCheck: Send + Sync {
    /// The resources of `workspace` that read the value at `address` ([`DriftedBy`]).
    ///
    /// # Errors
    /// Storage failures.
    async fn changed_by(
        &self,
        workspace: WorkspaceId,
        address: &SecretAddress,
    ) -> Result<DriftedBy, OneError>;
}

/// The configuration-drift slot (one provider, the `secrets` plugin); empty, it answers that
/// nothing reads anything.
#[derive(Clone, Default)]
pub struct ConfigDrift {
    inner: ever_one_core::BoundSlot<dyn DriftCheck>,
}

ever_one_core::single_provider_slot!(ConfigDrift, inner, dyn DriftCheck);

impl std::fmt::Debug for ConfigDrift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigDrift").finish_non_exhaustive()
    }
}

impl ConfigDrift {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Fills the slot.
    ///
    /// # Errors
    /// `not-the-provider` (forbidden) through a copy the server bound to a plugin that does not
    /// provide the slot; the provider is unchanged.
    pub fn install(&self, provider: Arc<dyn DriftCheck>) -> Result<(), OneError> {
        self.inner.install(provider)
    }

    /// Whether a provider filled the slot.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// See [`DriftCheck::changed_by`]; nothing while nobody filled the slot.
    ///
    /// # Errors
    /// The provider's.
    pub async fn changed_by(
        &self,
        workspace: WorkspaceId,
        address: &SecretAddress,
    ) -> Result<DriftedBy, OneError> {
        let provider = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match provider {
            Some(provider) => provider.changed_by(workspace, address).await,
            None => Ok(DriftedBy::default()),
        }
    }
}
