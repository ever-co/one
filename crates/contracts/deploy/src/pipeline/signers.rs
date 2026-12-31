//! Workspace signer lookup owned by the App document plugin (H68).
use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use std::sync::{Arc, PoisonError};

/// Resolves only current, independently approved publisher keys.
#[async_trait]
pub trait AppSigner: Send + Sync {
    /// Return the public PEM for an approved publisher in this workspace.
    ///
    /// # Errors
    /// The signer is missing, inactive or withdrawn, or the store failed.
    async fn approved(&self, workspace: WorkspaceId, fingerprint: &str)
    -> Result<String, OneError>;
}

/// Check again before staging and promotion. Never cache a previous approval.
#[derive(Clone, Default)]
pub struct AppSigners {
    inner: ever_one_core::BoundSlot<dyn AppSigner>,
}
ever_one_core::single_provider_slot!(AppSigners, inner, dyn AppSigner);
impl std::fmt::Debug for AppSigners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppSigners").finish_non_exhaustive()
    }
}
impl AppSigners {
    /// An empty slot. It permits no signed installations.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Install the workspace registry.
    ///
    /// # Errors
    /// The caller is not the designated provider.
    pub fn install(&self, registry: Arc<dyn AppSigner>) -> Result<(), OneError> {
        self.inner.install(registry)
    }

    /// Check the full digest against this workspace's current policy.
    ///
    /// # Errors
    /// No registry, missing approval or a storage error.
    pub async fn approved(
        &self,
        workspace: WorkspaceId,
        fingerprint: &str,
    ) -> Result<String, OneError> {
        let provider = self
            .inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| OneError::forbidden("workspace App signer registry unavailable"))?;
        provider.approved(workspace, fingerprint).await
    }
}
